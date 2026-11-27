use crate::platform::Rect;
use crate::protocol::{EncodedTile, TileCodec};
use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
use zune_jpeg::JpegDecoder;

pub const TILE_SIZE: usize = 64;
// Keep dense ClearType/anti-aliased text & UI tiles 100% lossless over LAN;
// only fall back to JPEG for genuinely high-entropy photo/video tiles.
const LZ4_MAX_BYTES: usize = 6400;
const JPEG_QUALITY: u8 = 90;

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

pub struct TileEncoder {
    width: u16,
    height: u16,
    cols: usize,
    rows: usize,
    prev_hashes: Vec<u64>,
    rgb_buf: Vec<u8>,
    lz4_buf: Vec<u8>,
    jpeg_buf: Vec<u8>,
}

impl TileEncoder {
    pub fn new() -> Self {
        Self {
            width: 0,
            height: 0,
            cols: 0,
            rows: 0,
            prev_hashes: Vec::new(),
            rgb_buf: Vec::with_capacity(TILE_SIZE * TILE_SIZE * 3),
            lz4_buf: Vec::with_capacity(TILE_SIZE * TILE_SIZE * 4),
            jpeg_buf: Vec::with_capacity(TILE_SIZE * TILE_SIZE * 2),
        }
    }

    pub fn encode_dirty_rects(
        &mut self,
        bgra: &[u8],
        stride_bytes: usize,
        width: u16,
        height: u16,
        dirty_rects: &[Rect],
        force_keyframe: bool,
    ) -> Vec<EncodedTile> {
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
            full_rescan = true;
        }

        let mut out = Vec::new();
        if width == 0 || height == 0 {
            return out;
        }

        // Track which tiles have already been inspected this frame when dirty rects overlap.
        let mut visited = vec![false; total];

        if full_rescan || dirty_rects.is_empty() {
            for ty in 0..rows {
                for tx in 0..cols {
                    if let Some(tile) = self.encode_tile(bgra, stride_bytes, width, height, tx, ty, full_rescan) {
                        out.push(tile);
                    }
                }
            }
            return out;
        }

        for r in dirty_rects {
            let x0 = (r.left.max(0) as usize).min(width as usize);
            let y0 = (r.top.max(0) as usize).min(height as usize);
            let x1 = (r.right.max(0) as usize).min(width as usize);
            let y1 = (r.bottom.max(0) as usize).min(height as usize);
            if x0 >= x1 || y0 >= y1 {
                continue;
            }
            let tx0 = x0 / TILE_SIZE;
            let ty0 = y0 / TILE_SIZE;
            let tx1 = (x1 - 1) / TILE_SIZE;
            let ty1 = (y1 - 1) / TILE_SIZE;

            for ty in ty0..=ty1 {
                for tx in tx0..=tx1 {
                    let idx = ty * cols + tx;
                    if visited[idx] {
                        continue;
                    }
                    visited[idx] = true;
                    if let Some(tile) = self.encode_tile(bgra, stride_bytes, width, height, tx, ty, false) {
                        out.push(tile);
                    }
                }
            }
        }

        out
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_tile(
        &mut self,
        bgra: &[u8],
        stride_bytes: usize,
        width: u16,
        height: u16,
        tx: usize,
        ty: usize,
        force: bool,
    ) -> Option<EncodedTile> {
        let px0 = tx * TILE_SIZE;
        let py0 = ty * TILE_SIZE;
        let tw = (width as usize - px0).min(TILE_SIZE);
        let th = (height as usize - py0).min(TILE_SIZE);

        let hash = hash_tile_bgra(bgra, stride_bytes, px0, py0, tw, th);
        let idx = ty * self.cols + tx;
        if !force && self.prev_hashes[idx] == hash {
            return None;
        }
        self.prev_hashes[idx] = hash;

        // Pack BGRA -> RGB24 into reusable scratch buffer.
        self.rgb_buf.clear();
        self.rgb_buf.resize(tw * th * 3, 0);
        for row in 0..th {
            let src_off = (py0 + row) * stride_bytes + px0 * 4;
            let src_row = &bgra[src_off..src_off + tw * 4];
            let dst_row = &mut self.rgb_buf[row * tw * 3..(row + 1) * tw * 3];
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

        // Try ultra-fast lossless LZ4 first (sharp text & solid UI regions).
        let max_lz4 = lz4_flex::block::get_maximum_output_size(self.rgb_buf.len());
        self.lz4_buf.resize(max_lz4, 0);
        let lz4_len = lz4_flex::block::compress_into(&self.rgb_buf, &mut self.lz4_buf).ok()?;

        if lz4_len <= LZ4_MAX_BYTES || tw < 8 || th < 8 {
            return Some(EncodedTile {
                tx: tx as u16,
                ty: ty as u16,
                codec: TileCodec::Lz4Rgb24,
                data: self.lz4_buf[..lz4_len].to_vec(),
            });
        }

        // High-entropy tile (video/photo): fall back to 4:4:4 JPEG (no chroma subsampling
        // so colored UI/text edges stay sharp even when a tile exceeds the LZ4 cutoff).
        self.jpeg_buf.clear();
        let mut encoder = Encoder::new(&mut self.jpeg_buf, JPEG_QUALITY);
        encoder.set_sampling_factor(SamplingFactor::F_1_1);
        if encoder
            .encode(&self.rgb_buf, tw as u16, th as u16, ColorType::Rgb)
            .is_ok()
            && self.jpeg_buf.len() < lz4_len
        {
            return Some(EncodedTile {
                tx: tx as u16,
                ty: ty as u16,
                codec: TileCodec::Jpeg,
                data: self.jpeg_buf.clone(),
            });
        }

        Some(EncodedTile {
            tx: tx as u16,
            ty: ty as u16,
            codec: TileCodec::Lz4Rgb24,
            data: self.lz4_buf[..lz4_len].to_vec(),
        })
    }
}

pub struct TileDecoder {
    rgb_buf: Vec<u8>,
}

impl TileDecoder {
    pub fn new() -> Self {
        Self {
            rgb_buf: vec![0u8; TILE_SIZE * TILE_SIZE * 3],
        }
    }

    pub fn decode_tiles(
        &mut self,
        tiles: &[EncodedTile],
        dst_xrgb: &mut [u32],
        width: u16,
        height: u16,
    ) -> Option<DirtyBounds> {
        let w = width as usize;
        let h = height as usize;
        if dst_xrgb.len() < w * h {
            return None;
        }

        let mut bounds: Option<DirtyBounds> = None;
        for tile in tiles {
            let px0 = tile.tx as usize * TILE_SIZE;
            let py0 = tile.ty as usize * TILE_SIZE;
            if px0 >= w || py0 >= h {
                continue;
            }
            let tw = (w - px0).min(TILE_SIZE);
            let th = (h - py0).min(TILE_SIZE);

            match tile.codec {
                TileCodec::RawXrgb => {
                    let expected = tw * th * 4;
                    if tile.data.len() < expected {
                        continue;
                    }
                    for row in 0..th {
                        let dst_row = &mut dst_xrgb[(py0 + row) * w + px0..(py0 + row) * w + px0 + tw];
                        let src_row = &tile.data[row * tw * 4..(row + 1) * tw * 4];
                        for (d, s) in dst_row.iter_mut().zip(src_row.as_chunks::<4>().0.iter()) {
                            *d = ((s[2] as u32) << 16) | ((s[1] as u32) << 8) | (s[0] as u32);
                        }
                    }
                }
                TileCodec::Lz4Rgb24 => {
                    let expected = tw * th * 3;
                    self.rgb_buf.resize(expected, 0);
                    if lz4_flex::block::decompress_into(&tile.data, &mut self.rgb_buf).is_err() {
                        continue;
                    }
                    blit_rgb24_to_xrgb(&self.rgb_buf[..expected], dst_xrgb, w, px0, py0, tw, th);
                }
                TileCodec::Jpeg => {
                    let mut dec = JpegDecoder::new(&tile.data);
                    if let Ok(pixels) = dec.decode() {
                        let expected = tw * th * 3;
                        if pixels.len() >= expected {
                            blit_rgb24_to_xrgb(&pixels[..expected], dst_xrgb, w, px0, py0, tw, th);
                        }
                    }
                }
            }

            let tb = DirtyBounds {
                min_x: px0 as u16,
                min_y: py0 as u16,
                max_x: (px0 + tw) as u16,
                max_y: (py0 + th) as u16,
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
        let dst_row = &mut dst_xrgb[(py0 + row) * stride_px + px0..(py0 + row) * stride_px + px0 + tw];
        for (d, s) in dst_row.iter_mut().zip(src_row.as_chunks::<3>().0.iter()) {
            *d = ((s[0] as u32) << 16) | ((s[1] as u32) << 8) | (s[2] as u32);
        }
    }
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
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for row in 0..th {
        let off = (py0 + row) * stride_bytes + px0 * 4;
        let row_bytes = &bgra[off..off + tw * 4];
        let (chunks, remainder) = row_bytes.as_chunks::<8>();
        for c in chunks {
            let v = u64::from_le_bytes(*c);
            h = (h ^ v).wrapping_mul(0x1000_0000_01b3);
        }
        for &b in remainder {
            h = (h ^ (b as u64)).wrapping_mul(0x1000_0000_01b3);
        }
    }
    h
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
        let tiles = enc.encode_dirty_rects(&bgra, stride, w, h, &[], true);
        assert_eq!(tiles.len(), 2);
        assert_eq!(tiles[0].codec, TileCodec::Lz4Rgb24);
        assert_eq!(tiles[1].codec, TileCodec::Jpeg);

        // Second identical frame should produce 0 tiles!
        let tiles2 = enc.encode_dirty_rects(&bgra, stride, w, h, &[], false);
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
}
