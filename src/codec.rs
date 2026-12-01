use crate::platform::Rect;
use crate::protocol::{EncodedTile, MoveRect, TileCodec, TileRef};
use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
use rayon::prelude::*;
use std::time::{Duration, Instant};
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

pub const TILE_SIZE: usize = 64;

// Crisp desktop mode keeps ClearType text & sharp UI 100% lossless via LZ4;
// heavy motion bursts (>96 dirty tiles) switch to compact 4:2:0 JPEG Q82 and
// automatically settle back to lossless LZ4 once motion stops.
const LZ4_MAX_BYTES_CRISP: usize = 6400;
const LZ4_MAX_BYTES_BURST: usize = 2200;
const BURST_TILE_THRESHOLD: usize = 96;
const JPEG_QUALITY_CRISP: u8 = 90;
const JPEG_QUALITY_BURST: u8 = 82;
const PARALLEL_HASH_THRESHOLD: usize = 32;
const PARALLEL_ENCODE_THRESHOLD: usize = 16;
const PARALLEL_DECODE_THRESHOLD: usize = 16;
const SETTLE_DELAY: Duration = Duration::from_millis(120);
const SETTLE_BATCH_TILES: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirtyBounds {
    pub min_x: u16,
    pub min_y: u16,
    pub max_x: u16,
    pub max_y: u16,
}

impl DirtyBounds {
    pub fn merge(&mut self, other: Self) {
        self.min_x = self.min_x.min(other.min_x);
        self.min_y = self.min_y.min(other.min_y);
        self.max_x = self.max_x.max(other.max_x);
        self.max_y = self.max_y.max(other.max_y);
    }
}

#[derive(Debug, Clone, Copy)]
struct TileTask {
    tx: usize,
    ty: usize,
    idx: usize,
    force_lossless: bool,
}

#[derive(Debug, Clone, Copy)]
struct EncodeParams {
    lz4_max_bytes: usize,
    jpeg_quality: u8,
    jpeg_420: bool,
}

struct WorkerScratch {
    rgb: Vec<u8>,
    lz4: Vec<u8>,
    jpeg: Vec<u8>,
}

impl WorkerScratch {
    fn new() -> Self {
        Self {
            rgb: Vec::with_capacity(TILE_SIZE * TILE_SIZE * 3),
            lz4: Vec::with_capacity(TILE_SIZE * TILE_SIZE * 4),
            jpeg: Vec::with_capacity(TILE_SIZE * TILE_SIZE * 2),
        }
    }
}

pub struct TileEncoder {
    width: u16,
    height: u16,
    cols: usize,
    rows: usize,
    prev_hashes: Vec<u64>,
    visit_marks: Vec<u32>,
    visit_gen: u32,
    dirty_marks: Vec<u32>,
    dirty_gen: u32,
    lossy_tiles: Vec<bool>,
    lossy_count: usize,
    last_burst: Instant,
    candidates: Vec<(usize, usize, bool)>,
    tasks: Vec<TileTask>,
    scratch: WorkerScratch,
}

impl TileEncoder {
    pub fn new() -> Self {
        Self {
            width: 0,
            height: 0,
            cols: 0,
            rows: 0,
            prev_hashes: Vec::new(),
            visit_marks: Vec::new(),
            visit_gen: 1,
            dirty_marks: Vec::new(),
            dirty_gen: 1,
            lossy_tiles: Vec::new(),
            lossy_count: 0,
            last_burst: Instant::now() - SETTLE_DELAY,
            candidates: Vec::new(),
            tasks: Vec::new(),
            scratch: WorkerScratch::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn encode_frame(
        &mut self,
        bgra: &[u8],
        stride_bytes: usize,
        width: u16,
        height: u16,
        move_rects: &[MoveRect],
        dirty_rects: &[Rect],
        force_keyframe: bool,
    ) -> Vec<EncodedTile> {
        if width == 0 || height == 0 {
            return Vec::new();
        }
        let cols = (width as usize).div_ceil(TILE_SIZE);
        let rows = (height as usize).div_ceil(TILE_SIZE);
        let total = cols * rows;

        let mut full_rescan = force_keyframe;
        if self.width != width || self.height != height || self.prev_hashes.len() != total {
            self.width = width;
            self.height = height;
            self.cols = cols;
            self.rows = rows;
            self.prev_hashes.clear();
            self.prev_hashes.resize(total, 0);
            self.visit_marks.clear();
            self.visit_marks.resize(total, 0);
            self.dirty_marks.clear();
            self.dirty_marks.resize(total, 0);
            self.lossy_tiles.clear();
            self.lossy_tiles.resize(total, false);
            self.lossy_count = 0;
            self.visit_gen = 1;
            self.dirty_gen = 1;
            full_rescan = true;
        }

        self.tasks.clear();

        if full_rescan {
            for ty in 0..rows {
                for tx in 0..cols {
                    self.tasks.push(TileTask {
                        tx,
                        ty,
                        idx: ty * cols + tx,
                        force_lossless: false,
                    });
                }
            }
            if self.tasks.len() >= PARALLEL_HASH_THRESHOLD {
                let hashes: Vec<u64> = self
                    .tasks
                    .par_iter()
                    .map(|t| tile_hash(bgra, stride_bytes, width, height, t.tx, t.ty))
                    .collect();
                for (t, h) in self.tasks.iter().zip(hashes) {
                    self.prev_hashes[t.idx] = h;
                }
            } else {
                for t in &self.tasks {
                    self.prev_hashes[t.idx] =
                        tile_hash(bgra, stride_bytes, width, height, t.tx, t.ty);
                }
            }
        } else {
            if self.dirty_gen >= u32::MAX - 2 {
                self.dirty_marks.fill(0);
                self.dirty_gen = 1;
            } else {
                self.dirty_gen += 2;
            }
            let dgen = self.dirty_gen;
            let dgen_forced = self.dirty_gen + 1;

            for r in dirty_rects {
                if let Some((tx0, ty0, tx1, ty1)) =
                    rect_to_tile_range(r.left, r.top, r.right, r.bottom, width, height)
                {
                    for ty in ty0..=ty1 {
                        let row_base = ty * cols;
                        for tx in tx0..=tx1 {
                            self.dirty_marks[row_base + tx] = dgen;
                        }
                    }
                }
            }

            // Sync hashes for tiles touched by MoveRects so unaligned moves never desync
            // host vs viewer framebuffers. Tiles touched by BOTH MoveRect and DirtyRect are
            // upgraded to `dgen_forced` so they are always re-encoded cleanly.
            if !move_rects.is_empty() {
                self.visit_gen = next_gen(&mut self.visit_marks, self.visit_gen);
                let mgen = self.visit_gen;
                for mr in move_rects {
                    let x0 = mr.dst_x as i32;
                    let y0 = mr.dst_y as i32;
                    let x1 = x0 + mr.width as i32;
                    let y1 = y0 + mr.height as i32;
                    if let Some((tx0, ty0, tx1, ty1)) =
                        rect_to_tile_range(x0, y0, x1, y1, width, height)
                    {
                        for ty in ty0..=ty1 {
                            let row_base = ty * cols;
                            for tx in tx0..=tx1 {
                                let idx = row_base + tx;
                                if self.dirty_marks[idx] == dgen {
                                    self.dirty_marks[idx] = dgen_forced;
                                } else if self.dirty_marks[idx] != dgen_forced
                                    && self.visit_marks[idx] != mgen
                                {
                                    self.visit_marks[idx] = mgen;
                                    self.prev_hashes[idx] =
                                        tile_hash(bgra, stride_bytes, width, height, tx, ty);
                                }
                            }
                        }
                    }
                }
            }

            // Deduplicate dirty candidates.
            self.candidates.clear();
            self.visit_gen = next_gen(&mut self.visit_marks, self.visit_gen);
            let cgen = self.visit_gen;

            for r in dirty_rects {
                if let Some((tx0, ty0, tx1, ty1)) =
                    rect_to_tile_range(r.left, r.top, r.right, r.bottom, width, height)
                {
                    for ty in ty0..=ty1 {
                        let row_base = ty * cols;
                        for tx in tx0..=tx1 {
                            let idx = row_base + tx;
                            if self.visit_marks[idx] == cgen {
                                continue;
                            }
                            self.visit_marks[idx] = cgen;
                            let force = self.dirty_marks[idx] == dgen_forced;
                            self.candidates.push((tx, ty, force));
                        }
                    }
                }
            }

            if self.candidates.len() >= PARALLEL_HASH_THRESHOLD {
                let hashed: Vec<(usize, usize, usize, u64, bool)> = self
                    .candidates
                    .par_iter()
                    .map(|&(tx, ty, force)| {
                        let idx = ty * cols + tx;
                        let h = tile_hash(bgra, stride_bytes, width, height, tx, ty);
                        (tx, ty, idx, h, force)
                    })
                    .collect();
                for (tx, ty, idx, h, force) in hashed {
                    if force || self.prev_hashes[idx] != h {
                        self.prev_hashes[idx] = h;
                        self.tasks.push(TileTask {
                            tx,
                            ty,
                            idx,
                            force_lossless: false,
                        });
                    }
                }
            } else {
                for &(tx, ty, force) in &self.candidates {
                    let idx = ty * cols + tx;
                    let h = tile_hash(bgra, stride_bytes, width, height, tx, ty);
                    if force || self.prev_hashes[idx] != h {
                        self.prev_hashes[idx] = h;
                        self.tasks.push(TileTask {
                            tx,
                            ty,
                            idx,
                            force_lossless: false,
                        });
                    }
                }
            }
        }

        let burst_mode = !full_rescan && self.tasks.len() > BURST_TILE_THRESHOLD;
        if burst_mode {
            self.last_burst = Instant::now();
        }

        // Lossless settlement: once motion calms, progressively upgrade lossy JPEG tiles back to crisp LZ4.
        if !full_rescan
            && !burst_mode
            && self.tasks.len() <= 16
            && self.lossy_count > 0
            && self.last_burst.elapsed() >= SETTLE_DELAY
        {
            self.visit_gen = next_gen(&mut self.visit_marks, self.visit_gen);
            let sgen = self.visit_gen;
            for t in &self.tasks {
                self.visit_marks[t.idx] = sgen;
            }
            let mut added = 0usize;
            for (idx, &is_lossy) in self.lossy_tiles.iter().enumerate() {
                if is_lossy && self.visit_marks[idx] != sgen {
                    self.tasks.push(TileTask {
                        tx: idx % cols,
                        ty: idx / cols,
                        idx,
                        force_lossless: true,
                    });
                    added += 1;
                    if added >= SETTLE_BATCH_TILES {
                        break;
                    }
                }
            }
        }

        if self.tasks.is_empty() {
            return Vec::new();
        }

        self.run_encode_tasks(bgra, stride_bytes, width, height, cols, burst_mode)
    }

    /// Encodes only tiles whose pixel hash changed since the last tile-mode frame
    /// (plus any previously lossy tiles) using crisp/lossless settings.
    /// Used when settling out of H.264 back onto the lossless tile framebuffer.
    pub fn encode_settle_frame(
        &mut self,
        bgra: &[u8],
        stride_bytes: usize,
        width: u16,
        height: u16,
    ) -> Vec<EncodedTile> {
        if width == 0 || height == 0 {
            return Vec::new();
        }
        let cols = (width as usize).div_ceil(TILE_SIZE);
        let rows = (height as usize).div_ceil(TILE_SIZE);
        let total = cols * rows;

        if self.width != width || self.height != height || self.prev_hashes.len() != total {
            return self.encode_frame(bgra, stride_bytes, width, height, &[], &[], true);
        }

        let hashes: Vec<u64> = if total >= PARALLEL_HASH_THRESHOLD {
            (0..total)
                .into_par_iter()
                .map(|idx| tile_hash(bgra, stride_bytes, width, height, idx % cols, idx / cols))
                .collect()
        } else {
            (0..total)
                .map(|idx| tile_hash(bgra, stride_bytes, width, height, idx % cols, idx / cols))
                .collect()
        };

        self.tasks.clear();
        for (idx, new_hash) in hashes.into_iter().enumerate() {
            if new_hash != self.prev_hashes[idx] || self.lossy_tiles[idx] {
                self.prev_hashes[idx] = new_hash;
                self.tasks.push(TileTask {
                    tx: idx % cols,
                    ty: idx / cols,
                    idx,
                    force_lossless: self.lossy_tiles[idx],
                });
            }
        }

        if self.tasks.is_empty() {
            return Vec::new();
        }

        self.run_encode_tasks(bgra, stride_bytes, width, height, cols, false)
    }

    fn run_encode_tasks(
        &mut self,
        bgra: &[u8],
        stride_bytes: usize,
        width: u16,
        height: u16,
        cols: usize,
        burst_mode: bool,
    ) -> Vec<EncodedTile> {
        let params = if burst_mode {
            EncodeParams {
                lz4_max_bytes: LZ4_MAX_BYTES_BURST,
                jpeg_quality: JPEG_QUALITY_BURST,
                jpeg_420: true,
            }
        } else {
            EncodeParams {
                lz4_max_bytes: LZ4_MAX_BYTES_CRISP,
                jpeg_quality: JPEG_QUALITY_CRISP,
                jpeg_420: false,
            }
        };

        let out: Vec<EncodedTile> = if self.tasks.len() >= PARALLEL_ENCODE_THRESHOLD {
            self.tasks
                .par_iter()
                .map_init(WorkerScratch::new, |scratch, task| {
                    encode_tile_task(bgra, stride_bytes, width, height, *task, params, scratch)
                })
                .flatten()
                .collect()
        } else {
            let scratch = &mut self.scratch;
            self.tasks
                .iter()
                .filter_map(|task| {
                    encode_tile_task(bgra, stride_bytes, width, height, *task, params, scratch)
                })
                .collect()
        };

        for tile in &out {
            let idx = tile.ty as usize * cols + tile.tx as usize;
            let now_lossy = burst_mode && tile.codec == TileCodec::Jpeg;
            if self.lossy_tiles[idx] != now_lossy {
                self.lossy_tiles[idx] = now_lossy;
                if now_lossy {
                    self.lossy_count += 1;
                } else {
                    self.lossy_count = self.lossy_count.saturating_sub(1);
                }
            }
        }

        out
    }
}

fn next_gen(marks: &mut [u32], cur: u32) -> u32 {
    if cur == u32::MAX {
        marks.fill(0);
        1
    } else {
        cur + 1
    }
}

#[inline]
fn rect_to_tile_range(
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    width: u16,
    height: u16,
) -> Option<(usize, usize, usize, usize)> {
    let x0 = (left.max(0) as usize).min(width as usize);
    let y0 = (top.max(0) as usize).min(height as usize);
    let x1 = (right.max(0) as usize).min(width as usize);
    let y1 = (bottom.max(0) as usize).min(height as usize);
    if x0 >= x1 || y0 >= y1 {
        return None;
    }
    Some((
        x0 / TILE_SIZE,
        y0 / TILE_SIZE,
        (x1 - 1) / TILE_SIZE,
        (y1 - 1) / TILE_SIZE,
    ))
}

#[inline]
fn tile_hash(
    bgra: &[u8],
    stride_bytes: usize,
    width: u16,
    height: u16,
    tx: usize,
    ty: usize,
) -> u64 {
    let px0 = tx * TILE_SIZE;
    let py0 = ty * TILE_SIZE;
    let tw = (width as usize - px0).min(TILE_SIZE);
    let th = (height as usize - py0).min(TILE_SIZE);
    hash_tile_bgra(bgra, stride_bytes, px0, py0, tw, th)
}

fn encode_tile_task(
    bgra: &[u8],
    stride_bytes: usize,
    width: u16,
    height: u16,
    task: TileTask,
    params: EncodeParams,
    scratch: &mut WorkerScratch,
) -> Option<EncodedTile> {
    let px0 = task.tx * TILE_SIZE;
    let py0 = task.ty * TILE_SIZE;
    let tw = (width as usize - px0).min(TILE_SIZE);
    let th = (height as usize - py0).min(TILE_SIZE);

    // Pack BGRA -> RGB24 into reusable scratch buffer.
    scratch.rgb.clear();
    scratch.rgb.resize(tw * th * 3, 0);
    for row in 0..th {
        let src_off = (py0 + row) * stride_bytes + px0 * 4;
        let src_row = &bgra[src_off..src_off + tw * 4];
        let dst_row = &mut scratch.rgb[row * tw * 3..(row + 1) * tw * 3];
        for (s, d) in src_row
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst_row.as_chunks_mut::<3>().0.iter_mut())
        {
            d[0] = s[2]; // R
            d[1] = s[1]; // G
            d[2] = s[0]; // B
        }
    }

    // Try ultra-fast lossless LZ4 first.
    let max_lz4 = lz4_flex::block::get_maximum_output_size(scratch.rgb.len());
    scratch.lz4.resize(max_lz4, 0);
    let lz4_len = lz4_flex::block::compress_into(&scratch.rgb, &mut scratch.lz4).ok()?;

    if task.force_lossless || lz4_len <= params.lz4_max_bytes || tw < 8 || th < 8 {
        return Some(EncodedTile {
            tx: task.tx as u16,
            ty: task.ty as u16,
            codec: TileCodec::Lz4Rgb24,
            data: scratch.lz4[..lz4_len].to_vec(),
        });
    }

    // High-entropy tile: fall back to JPEG (4:4:4 in crisp mode, 4:2:0 in motion burst mode).
    scratch.jpeg.clear();
    let mut encoder = Encoder::new(&mut scratch.jpeg, params.jpeg_quality);
    encoder.set_sampling_factor(if params.jpeg_420 {
        SamplingFactor::F_2_2
    } else {
        SamplingFactor::F_1_1
    });
    if encoder
        .encode(&scratch.rgb, tw as u16, th as u16, ColorType::Rgb)
        .is_ok()
        && scratch.jpeg.len() < lz4_len
    {
        return Some(EncodedTile {
            tx: task.tx as u16,
            ty: task.ty as u16,
            codec: TileCodec::Jpeg,
            data: scratch.jpeg.clone(),
        });
    }

    Some(EncodedTile {
        tx: task.tx as u16,
        ty: task.ty as u16,
        codec: TileCodec::Lz4Rgb24,
        data: scratch.lz4[..lz4_len].to_vec(),
    })
}

/// Apply overlap-safe DXGI MoveRects in-place on a packed top-down `u32` framebuffer.
pub fn apply_move_rects_u32(
    pixels: &mut [u32],
    width: u16,
    height: u16,
    move_rects: &[MoveRect],
) -> Option<DirtyBounds> {
    let w = width as usize;
    let h = height as usize;
    if move_rects.is_empty() || pixels.len() < w * h {
        return None;
    }

    let mut bounds: Option<DirtyBounds> = None;
    for mr in move_rects {
        let rw = mr.width as usize;
        let rh = mr.height as usize;
        let sx = mr.src_x as usize;
        let sy = mr.src_y as usize;
        let dx = mr.dst_x as usize;
        let dy = mr.dst_y as usize;
        if rw == 0 || rh == 0 || sx + rw > w || sy + rh > h || dx + rw > w || dy + rh > h {
            continue;
        }
        if dy < sy {
            for row in 0..rh {
                let src_off = (sy + row) * w + sx;
                let dst_off = (dy + row) * w + dx;
                pixels.copy_within(src_off..src_off + rw, dst_off);
            }
        } else {
            for row in (0..rh).rev() {
                let src_off = (sy + row) * w + sx;
                let dst_off = (dy + row) * w + dx;
                pixels.copy_within(src_off..src_off + rw, dst_off);
            }
        }
        let tb = DirtyBounds {
            min_x: mr.dst_x,
            min_y: mr.dst_y,
            max_x: mr.dst_x + mr.width,
            max_y: mr.dst_y + mr.height,
        };
        bounds = Some(match bounds {
            Some(mut cur) => {
                cur.merge(tb);
                cur
            }
            None => tb,
        });
    }
    bounds
}

/// Apply overlap-safe DXGI MoveRects in-place on a BGRA host capture buffer.
#[allow(dead_code)]
pub fn apply_move_rects_bgra(
    bgra: &mut [u8],
    stride_bytes: usize,
    width: u16,
    height: u16,
    move_rects: &[MoveRect],
) {
    let w = width as usize;
    let h = height as usize;
    if move_rects.is_empty() || bgra.len() < stride_bytes * h {
        return;
    }

    for mr in move_rects {
        let rw = mr.width as usize;
        let rh = mr.height as usize;
        let sx = mr.src_x as usize;
        let sy = mr.src_y as usize;
        let dx = mr.dst_x as usize;
        let dy = mr.dst_y as usize;
        if rw == 0 || rh == 0 || sx + rw > w || sy + rh > h || dx + rw > w || dy + rh > h {
            continue;
        }
        let byte_w = rw * 4;
        if dy < sy {
            for row in 0..rh {
                let src_off = (sy + row) * stride_bytes + sx * 4;
                let dst_off = (dy + row) * stride_bytes + dx * 4;
                bgra.copy_within(src_off..src_off + byte_w, dst_off);
            }
        } else {
            for row in (0..rh).rev() {
                let src_off = (sy + row) * stride_bytes + sx * 4;
                let dst_off = (dy + row) * stride_bytes + dx * 4;
                bgra.copy_within(src_off..src_off + byte_w, dst_off);
            }
        }
    }
}

pub struct TileDecoder {
    scratch_buf: Vec<u8>,
    decode_pool: Option<rayon::ThreadPool>,
}

impl TileDecoder {
    pub fn new() -> Self {
        let decode_pool = rayon::ThreadPoolBuilder::new()
            .num_threads(3)
            .thread_name(|i| format!("tile-dec-{i}"))
            .build()
            .ok();
        Self {
            scratch_buf: vec![0u8; TILE_SIZE * TILE_SIZE * 4],
            decode_pool,
        }
    }

    pub fn decode_tiles_borrowed(
        &mut self,
        tiles: &[TileRef<'_>],
        dst_xrgb: &mut [u32],
        width: u16,
        height: u16,
    ) -> Option<DirtyBounds> {
        let w = width as usize;
        let h = height as usize;
        if w == 0 || h == 0 || dst_xrgb.len() < w * h || tiles.is_empty() {
            return None;
        }

        if tiles.len() < PARALLEL_DECODE_THRESHOLD {
            let mut bounds: Option<DirtyBounds> = None;
            for tile in tiles {
                if let Some(tb) = decode_single_tile(
                    tile,
                    dst_xrgb,
                    w,
                    0,
                    h,
                    &mut self.scratch_buf,
                ) {
                    bounds = Some(match bounds {
                        Some(mut cur) => {
                            cur.merge(tb);
                            cur
                        }
                        None => tb,
                    });
                }
            }
            return bounds;
        }

        // Parallel decode: partition framebuffer into disjoint 64-row bands (1 per tile row `ty`).
        let tile_rows = h.div_ceil(TILE_SIZE);
        let mut buckets: Vec<Vec<usize>> = vec![Vec::new(); tile_rows];
        for (i, tile) in tiles.iter().enumerate() {
            let ty = tile.ty as usize;
            let px0 = tile.tx as usize * TILE_SIZE;
            if ty < tile_rows && px0 < w {
                buckets[ty].push(i);
            }
        }

        let band_stride = w * TILE_SIZE;
        let mut work = || {
            dst_xrgb[..w * h]
                .par_chunks_mut(band_stride)
                .enumerate()
                .map_init(
                    || vec![0u8; TILE_SIZE * TILE_SIZE * 4],
                    |scratch_buf, (ty, band)| {
                        let row_y0 = ty * TILE_SIZE;
                        let band_h = band.len() / w;
                        let mut local_bounds: Option<DirtyBounds> = None;
                        for &tile_idx in &buckets[ty] {
                            let tile = &tiles[tile_idx];
                            if let Some(tb) =
                                decode_single_tile(tile, band, w, row_y0, band_h, scratch_buf)
                            {
                                local_bounds = Some(match local_bounds {
                                    Some(mut cur) => {
                                        cur.merge(tb);
                                        cur
                                    }
                                    None => tb,
                                });
                            }
                        }
                        local_bounds
                    },
                )
                .reduce(
                    || None,
                    |a, b| match (a, b) {
                        (Some(mut x), Some(y)) => {
                            x.merge(y);
                            Some(x)
                        }
                        (Some(x), None) | (None, Some(x)) => Some(x),
                        (None, None) => None,
                    },
                )
        };
        if let Some(pool) = &self.decode_pool {
            pool.install(work)
        } else {
            work()
        }
    }

    #[allow(dead_code)]
    pub fn decode_tiles(
        &mut self,
        tiles: &[EncodedTile],
        dst_xrgb: &mut [u32],
        width: u16,
        height: u16,
    ) -> Option<DirtyBounds> {
        let refs: Vec<TileRef<'_>> = tiles
            .iter()
            .map(|t| TileRef {
                tx: t.tx,
                ty: t.ty,
                codec: t.codec,
                data: &t.data,
            })
            .collect();
        self.decode_tiles_borrowed(&refs, dst_xrgb, width, height)
    }
}

fn decode_single_tile(
    tile: &TileRef<'_>,
    dst_band: &mut [u32],
    stride_px: usize,
    band_y0: usize,
    band_h: usize,
    rgb_buf: &mut Vec<u8>,
) -> Option<DirtyBounds> {
    let px0 = tile.tx as usize * TILE_SIZE;
    let py0 = tile.ty as usize * TILE_SIZE;
    if px0 >= stride_px || py0 < band_y0 || py0 >= band_y0 + band_h {
        return None;
    }
    let tw = (stride_px - px0).min(TILE_SIZE);
    let local_y0 = py0 - band_y0;
    let th = (band_h - local_y0).min(TILE_SIZE);

    match tile.codec {
        TileCodec::RawXrgb => {
            let expected = tw * th * 4;
            if tile.data.len() < expected {
                return None;
            }
            for row in 0..th {
                let dst_row =
                    &mut dst_band[(local_y0 + row) * stride_px + px0..(local_y0 + row) * stride_px + px0 + tw];
                let src_row = &tile.data[row * tw * 4..(row + 1) * tw * 4];
                for (d, s) in dst_row.iter_mut().zip(src_row.as_chunks::<4>().0.iter()) {
                    *d = ((s[2] as u32) << 16) | ((s[1] as u32) << 8) | (s[0] as u32);
                }
            }
        }
        TileCodec::Lz4Rgb24 => {
            let expected = tw * th * 3;
            rgb_buf.resize(expected, 0);
            if lz4_flex::block::decompress_into(tile.data, rgb_buf).is_err() {
                return None;
            }
            blit_rgb24_to_xrgb(&rgb_buf[..expected], dst_band, stride_px, px0, local_y0, tw, th);
        }
        TileCodec::Jpeg => {
            let opts = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::BGRA);
            let mut dec = JpegDecoder::new_with_options(tile.data, opts);
            let expected = tw * th * 4;
            rgb_buf.resize(expected, 0);
            if dec.decode_into(&mut rgb_buf[..expected]).is_ok() {
                blit_bgra_to_xrgb(&rgb_buf[..expected], dst_band, stride_px, px0, local_y0, tw, th);
            } else {
                return None;
            }
        }
    }

    Some(DirtyBounds {
        min_x: px0 as u16,
        min_y: py0 as u16,
        max_x: (px0 + tw) as u16,
        max_y: (py0 + th) as u16,
    })
}

#[inline]
fn blit_rgb24_to_xrgb(
    rgb: &[u8],
    dst_xrgb: &mut [u32],
    stride_px: usize,
    px0: usize,
    py0: usize,
    tw: usize,
    th: usize,
) {
    for row in 0..th {
        let src_row = &rgb[row * tw * 3..(row + 1) * tw * 3];
        let dst_row =
            &mut dst_xrgb[(py0 + row) * stride_px + px0..(py0 + row) * stride_px + px0 + tw];
        for (d, s) in dst_row.iter_mut().zip(src_row.as_chunks::<3>().0.iter()) {
            *d = ((s[0] as u32) << 16) | ((s[1] as u32) << 8) | (s[2] as u32);
        }
    }
}

#[inline]
fn blit_bgra_to_xrgb(
    bgra: &[u8],
    dst_xrgb: &mut [u32],
    stride_px: usize,
    px0: usize,
    py0: usize,
    tw: usize,
    th: usize,
) {
    for row in 0..th {
        let src_row = &bgra[row * tw * 4..(row + 1) * tw * 4];
        let dst_row =
            &mut dst_xrgb[(py0 + row) * stride_px + px0..(py0 + row) * stride_px + px0 + tw];
        for (d, s) in dst_row.iter_mut().zip(src_row.as_chunks::<4>().0.iter()) {
            *d = ((s[2] as u32) << 16) | ((s[1] as u32) << 8) | (s[0] as u32);
        }
    }
}

#[allow(dead_code)]
pub fn estimate_dirty_tiles(dirty_rects: &[Rect], width: u16, height: u16) -> usize {
    if width == 0 || height == 0 {
        return 0;
    }
    let cols = (width as usize).div_ceil(TILE_SIZE);
    let rows = (height as usize).div_ceil(TILE_SIZE);
    let mut seen = vec![false; cols * rows];
    let mut count = 0usize;
    for r in dirty_rects {
        if let Some((tx0, ty0, tx1, ty1)) =
            rect_to_tile_range(r.left, r.top, r.right, r.bottom, width, height)
        {
            for ty in ty0..=ty1 {
                for tx in tx0..=tx1 {
                    let idx = ty * cols + tx;
                    if !seen[idx] {
                        seen[idx] = true;
                        count += 1;
                    }
                }
            }
        }
    }
    count
}

/// Convert packed top-down BGRA (`width x height`) to BT.709 video-range NV12 (even dimensions).
#[allow(dead_code)]
pub fn bgra_to_nv12(
    bgra: &[u8],
    stride_bytes: usize,
    width: usize,
    height: usize,
    nv12_out: &mut Vec<u8>,
) {
    let w = width & !1;
    let h = height & !1;
    if w == 0 || h == 0 || bgra.len() < (h - 1) * stride_bytes + w * 4 {
        nv12_out.clear();
        return;
    }
    let y_size = w * h;
    let uv_size = w * (h / 2);
    nv12_out.resize(y_size + uv_size, 0);
    let (y_plane, uv_plane) = nv12_out.split_at_mut(y_size);

    y_plane
        .par_chunks_mut(w * 2)
        .zip(uv_plane.par_chunks_mut(w))
        .enumerate()
        .for_each(|(pair_idx, (y_rows, uv_row))| {
            let row_top = pair_idx * 2;
            let src0 = &bgra[row_top * stride_bytes..row_top * stride_bytes + w * 4];
            let src1 = &bgra[(row_top + 1) * stride_bytes..(row_top + 1) * stride_bytes + w * 4];
            let (y0_row, y1_row) = y_rows.split_at_mut(w);

            for x2 in 0..(w / 2) {
                let s0 = &src0[x2 * 8..x2 * 8 + 8];
                let s1 = &src1[x2 * 8..x2 * 8 + 8];

                let (b00, g00, r00) = (s0[0] as i32, s0[1] as i32, s0[2] as i32);
                let (b01, g01, r01) = (s0[4] as i32, s0[5] as i32, s0[6] as i32);
                let (b10, g10, r10) = (s1[0] as i32, s1[1] as i32, s1[2] as i32);
                let (b11, g11, r11) = (s1[4] as i32, s1[5] as i32, s1[6] as i32);

                y0_row[x2 * 2] = (((47 * r00 + 157 * g00 + 16 * b00 + 128) >> 8) + 16) as u8;
                y0_row[x2 * 2 + 1] = (((47 * r01 + 157 * g01 + 16 * b01 + 128) >> 8) + 16) as u8;
                y1_row[x2 * 2] = (((47 * r10 + 157 * g10 + 16 * b10 + 128) >> 8) + 16) as u8;
                y1_row[x2 * 2 + 1] = (((47 * r11 + 157 * g11 + 16 * b11 + 128) >> 8) + 16) as u8;

                let r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
                let g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
                let b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;

                uv_row[x2 * 2] = (((-26 * r_avg - 86 * g_avg + 112 * b_avg + 128) >> 8) + 128) as u8;
                uv_row[x2 * 2 + 1] =
                    (((112 * r_avg - 102 * g_avg - 10 * b_avg + 128) >> 8) + 128) as u8;
            }
        });
}

#[inline]
fn hash_tile_bgra(
    bgra: &[u8],
    stride_bytes: usize,
    px0: usize,
    py0: usize,
    tw: usize,
    th: usize,
) -> u64 {
    // 4-lane unrolled FNV-inspired hash for high throughput on wide SIMD/superscalar CPUs.
    const P0: u64 = 0x9E37_79B9_7F4A_7C15;
    const P1: u64 = 0xBF58_476D_1CE4_E5B9;
    const P2: u64 = 0x94D0_49BB_1331_11EB;
    const P3: u64 = 0x1000_0000_01B3_0001;

    let mut h0: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h1: u64 = 0x8422_2325_cbf2_9ce4;
    let mut h2: u64 = 0x517c_c1b7_2722_0a95;
    let mut h3: u64 = 0x243f_6a88_85a3_08d3;

    for row in 0..th {
        let off = (py0 + row) * stride_bytes + px0 * 4;
        let row_bytes = &bgra[off..off + tw * 4];
        let (quads, tail) = row_bytes.as_chunks::<32>();
        for q in quads {
            let v0 = u64::from_le_bytes([q[0], q[1], q[2], q[3], q[4], q[5], q[6], q[7]]);
            let v1 = u64::from_le_bytes([q[8], q[9], q[10], q[11], q[12], q[13], q[14], q[15]]);
            let v2 = u64::from_le_bytes([q[16], q[17], q[18], q[19], q[20], q[21], q[22], q[23]]);
            let v3 = u64::from_le_bytes([q[24], q[25], q[26], q[27], q[28], q[29], q[30], q[31]]);
            h0 = (h0 ^ v0).wrapping_mul(P0);
            h1 = (h1 ^ v1).wrapping_mul(P1);
            h2 = (h2 ^ v2).wrapping_mul(P2);
            h3 = (h3 ^ v3).wrapping_mul(P3);
        }
        let (chunks8, rem) = tail.as_chunks::<8>();
        for c in chunks8 {
            h0 = (h0 ^ u64::from_le_bytes(*c)).wrapping_mul(P0);
        }
        for &b in rem {
            h1 = (h1 ^ (b as u64)).wrapping_mul(P1);
        }
    }

    let mut h = h0 ^ h1.rotate_left(17) ^ h2.rotate_left(33) ^ h3.rotate_left(49);
    h ^= h >> 30;
    h = h.wrapping_mul(P1);
    h ^= h >> 27;
    h = h.wrapping_mul(P2);
    h ^ (h >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_skips_unchanged_and_decodes_both_codecs() {
        let w: u16 = 128;
        let h: u16 = 64;
        let stride = w as usize * 4;
        let mut bgra = vec![0u8; stride * h as usize];

        // Left tile (0,0): solid flat UI color -> compresses via LZ4 losslessly.
        for y in 0..64 {
            for x in 0..64 {
                let off = y * stride + x * 4;
                bgra[off] = 40;     // B
                bgra[off + 1] = 80; // G
                bgra[off + 2] = 200; // R
                bgra[off + 3] = 255;
            }
        }
        // Right tile (1,0): pseudo-random high-entropy pattern -> triggers JPEG fallback.
        let mut seed: u32 = 0xdead_beef;
        for y in 0..64 {
            for x in 64..128 {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let off = y * stride + x * 4;
                bgra[off] = (seed & 0xff) as u8;
                bgra[off + 1] = ((seed >> 8) & 0xff) as u8;
                bgra[off + 2] = ((seed >> 16) & 0xff) as u8;
                bgra[off + 3] = 255;
            }
        }

        let mut enc = TileEncoder::new();
        let tiles = enc.encode_frame(&bgra, stride, w, h, &[], &[], true);
        assert_eq!(tiles.len(), 2);
        assert_eq!(tiles[0].codec, TileCodec::Lz4Rgb24);
        assert_eq!(tiles[1].codec, TileCodec::Jpeg);

        // Second identical frame should produce 0 tiles!
        let full = [Rect {
            left: 0,
            top: 0,
            right: w as i32,
            bottom: h as i32,
        }];
        let tiles2 = enc.encode_frame(&bgra, stride, w, h, &[], &full, false);
        assert!(tiles2.is_empty());

        // Decode into XRGB framebuffer and verify exact match on lossless tile.
        let mut dec = TileDecoder::new();
        let mut fb = vec![0u32; w as usize * h as usize];
        let bounds = dec.decode_tiles(&tiles, &mut fb, w, h).unwrap();
        assert_eq!(
            bounds,
            DirtyBounds {
                min_x: 0,
                min_y: 0,
                max_x: 128,
                max_y: 64
            }
        );
        assert_eq!(fb[0], (200 << 16) | (80 << 8) | 40);
    }

    #[test]
    fn move_rect_unaligned_and_overlapping_dirty_stay_bit_exact() {
        let w: u16 = 256;
        let h: u16 = 192;
        let stride = w as usize * 4;
        let mut bgra = vec![0u8; stride * h as usize];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let off = y * stride + x * 4;
                // Stepwise gradient/grid pattern that compresses losslessly via LZ4 while remaining
                // spatially unique so any 1px alignment error is immediately caught.
                bgra[off] = ((x / 4) * 3) as u8;
                bgra[off + 1] = ((y / 4) * 5) as u8;
                bgra[off + 2] = (((x / 4) ^ (y / 4)) * 7) as u8;
                bgra[off + 3] = 255;
            }
        }

        let mut enc = TileEncoder::new();
        let mut dec = TileDecoder::new();
        let mut viewer_fb = vec![0u32; w as usize * h as usize];

        let t0 = enc.encode_frame(&bgra, stride, w, h, &[], &[], true);
        dec.decode_tiles(&t0, &mut viewer_fb, w, h);

        // Unaligned scroll up by 17 pixels + exposed dirty strip overlapping tile boundary (y=150..192)
        let mr = MoveRect {
            src_x: 13,
            src_y: 37,
            dst_x: 13,
            dst_y: 20,
            width: 220,
            height: 130,
        };
        let dirty = [Rect {
            left: 13,
            top: 150,
            right: 233,
            bottom: 192,
        }];
        apply_move_rects_bgra(&mut bgra, stride, w, h, &[mr]);
        for y in 150..192 {
            for x in 13..233 {
                let off = y * stride + x * 4;
                bgra[off] = 0xAA;
                bgra[off + 1] = 0x55;
                bgra[off + 2] = 0x11;
            }
        }

        let t1 = enc.encode_frame(&bgra, stride, w, h, &[mr], &dirty, false);
        // Should NOT re-send tiles covered solely by MoveRect
        assert!(t1.len() < 8, "expected minimal dirty tiles, got {}", t1.len());

        apply_move_rects_u32(&mut viewer_fb, w, h, &[mr]);
        dec.decode_tiles(&t1, &mut viewer_fb, w, h);

        for y in 0..h as usize {
            for x in 0..w as usize {
                let off = y * stride + x * 4;
                let expected = ((bgra[off + 2] as u32) << 16)
                    | ((bgra[off + 1] as u32) << 8)
                    | (bgra[off] as u32);
                assert_eq!(viewer_fb[y * w as usize + x], expected, "mismatch at ({x}, {y})");
            }
        }
    }

    #[test]
    fn burst_mode_and_lossless_settlement_and_parallel_decode() {
        // 16x8 = 128 tiles (>96 burst threshold & >=16 parallel decode threshold)
        let w: u16 = 1024;
        let h: u16 = 512;
        let stride = w as usize * 4;
        let mut bgra = vec![0u8; stride * h as usize];

        let mut enc = TileEncoder::new();
        let mut dec = TileDecoder::new();
        let mut fb = vec![0u32; w as usize * h as usize];

        // Frame 1: solid keyframe
        let t0 = enc.encode_frame(&bgra, stride, w, h, &[], &[], true);
        dec.decode_tiles(&t0, &mut fb, w, h);

        // Frame 2: fill all 128 tiles with high-entropy noise -> triggers burst JPEG + parallel encode/decode
        let mut seed: u32 = 0x1234_5678;
        for px in bgra.as_chunks_mut::<4>().0.iter_mut() {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            px[0] = (seed & 0xff) as u8;
            px[1] = ((seed >> 8) & 0xff) as u8;
            px[2] = ((seed >> 16) & 0xff) as u8;
            px[3] = 255;
        }
        let full = [Rect {
            left: 0,
            top: 0,
            right: w as i32,
            bottom: h as i32,
        }];
        let t_burst = enc.encode_frame(&bgra, stride, w, h, &[], &full, false);
        assert_eq!(t_burst.len(), 128);
        assert!(
            t_burst.iter().any(|t| t.codec == TileCodec::Jpeg),
            "expected JPEG tiles in heavy motion burst"
        );
        dec.decode_tiles(&t_burst, &mut fb, w, h);

        // Wait past SETTLE_DELAY and encode calm frames -> upgrades all lossy tiles to Lz4Rgb24
        std::thread::sleep(SETTLE_DELAY + Duration::from_millis(15));
        for _ in 0..4 {
            let t_settle = enc.encode_frame(&bgra, stride, w, h, &[], &[], false);
            assert!(!t_settle.is_empty());
            assert!(t_settle.iter().all(|t| t.codec == TileCodec::Lz4Rgb24));
            dec.decode_tiles(&t_settle, &mut fb, w, h);
        }
        assert_eq!(enc.lossy_count, 0);

        // Verify bit-exact pixel match after settlement!
        for (i, &got) in fb.iter().enumerate().take(w as usize * h as usize) {
            let off = i * 4;
            let expected =
                ((bgra[off + 2] as u32) << 16) | ((bgra[off + 1] as u32) << 8) | (bgra[off] as u32);
            assert_eq!(got, expected, "pixel {i} should be 100% lossless after settlement");
        }
    }

    #[test]
    fn bt709_bgra_to_nv12_colors_and_dimensions() {
        let w = 4usize;
        let h = 4usize;
        let stride = w * 4;
        // Top-left 2x2: pure white (B=255,G=255,R=255) -> Y=235, U=128, V=128
        // Top-right 2x2: pure black (0,0,0) -> Y=16, U=128, V=128
        // Bottom-left 2x2: pure red (B=0,G=0,R=255) -> Y=63, U=102, V=240
        // Bottom-right 2x2: pure blue (B=255,G=0,R=0) -> Y=32, U=240, V=118
        let mut bgra = vec![0u8; stride * h];
        for y in 0..h {
            for x in 0..w {
                let off = y * stride + x * 4;
                let (b, g, r) = match (x < 2, y < 2) {
                    (true, true) => (255, 255, 255),
                    (false, true) => (0, 0, 0),
                    (true, false) => (0, 0, 255),
                    (false, false) => (255, 0, 0),
                };
                bgra[off] = b;
                bgra[off + 1] = g;
                bgra[off + 2] = r;
                bgra[off + 3] = 255;
            }
        }
        let mut nv12 = Vec::new();
        bgra_to_nv12(&bgra, stride, w, h, &mut nv12);
        assert_eq!(nv12.len(), w * h + w * (h / 2));
        // Top-left white Y, UV
        assert_eq!(nv12[0], 235);
        assert!((nv12[16] as i32 - 128).abs() <= 1);
        assert!((nv12[17] as i32 - 128).abs() <= 1);
        // Top-right black Y, UV
        assert_eq!(nv12[2], 16);
        assert_eq!(nv12[18], 128);
        assert_eq!(nv12[19], 128);
        // Bottom-left red UV
        assert!(nv12[21] > 230, "expected high Cr for pure red, got {}", nv12[21]);
        // Bottom-right blue UV
        assert!(nv12[22] > 230, "expected high Cb for pure blue, got {}", nv12[22]);
    }

    #[test]
    fn settle_frame_only_encodes_changed_tiles() {
        let w = 256u16;
        let h = 256u16;
        let stride = w as usize * 4;
        let mut bgra = vec![0u8; stride * h as usize];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let off = y * stride + x * 4;
                bgra[off] = ((x / 16) * 32) as u8;
                bgra[off + 1] = ((y / 16) * 32) as u8;
                bgra[off + 2] = (((x / 32) ^ (y / 32)) * 32) as u8;
                bgra[off + 3] = 255;
            }
        }

        let mut enc = TileEncoder::new();
        let mut dec = TileDecoder::new();
        let mut fb = vec![0u32; w as usize * h as usize];

        let key = enc.encode_frame(&bgra, stride, w, h, &[], &[], true);
        assert_eq!(key.len(), 16);
        dec.decode_tiles(&key, &mut fb, w, h);

        // Simulate changes happening during H.264 without calling encode_frame:
        // modify only a small 16x16 patch inside tile (1, 1).
        for y in 70..86 {
            for x in 70..86 {
                let off = y * stride + x * 4;
                bgra[off] = 10;
                bgra[off + 1] = 240;
                bgra[off + 2] = 200;
            }
        }

        let settled = enc.encode_settle_frame(&bgra, stride, w, h);
        assert_eq!(settled.len(), 1, "only the modified tile should be encoded");
        assert_eq!((settled[0].tx, settled[0].ty), (1, 1));
        dec.decode_tiles(&settled, &mut fb, w, h);

        for (i, &got) in fb.iter().enumerate() {
            let off = i * 4;
            let expected =
                ((bgra[off + 2] as u32) << 16) | ((bgra[off + 1] as u32) << 8) | (bgra[off] as u32);
            assert_eq!(got, expected, "pixel {i} mismatch after settle_frame");
        }
    }
}
