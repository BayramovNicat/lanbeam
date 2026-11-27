use crate::codec::DirtyBounds;

#[derive(Debug, Clone, Copy)]
pub struct UiRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl UiRect {
    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && py >= self.y && px < self.x + self.w && py < self.y + self.h
    }
}

pub fn fill_rect(buf: &mut [u32], bw: usize, bh: usize, rect: UiRect, color: u32) {
    let x0 = rect.x.max(0) as usize;
    let y0 = rect.y.max(0) as usize;
    let x1 = (rect.x + rect.w).min(bw as i32).max(0) as usize;
    let y1 = (rect.y + rect.h).min(bh as i32).max(0) as usize;
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    for y in y0..y1 {
        buf[y * bw + x0..y * bw + x1].fill(color);
    }
}

pub fn fill_rounded_rect(
    buf: &mut [u32],
    bw: usize,
    bh: usize,
    rect: UiRect,
    radius: i32,
    color: u32,
) {
    let r = radius.min(rect.w / 2).min(rect.h / 2).max(0);
    if r == 0 {
        fill_rect(buf, bw, bh, rect, color);
        return;
    }
    let x0 = rect.x.max(0);
    let y0 = rect.y.max(0);
    let x1 = (rect.x + rect.w).min(bw as i32);
    let y1 = (rect.y + rect.h).min(bh as i32);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let r2 = r * r;
    for y in y0..y1 {
        let dy = if y < rect.y + r {
            (rect.y + r) - y - 1
        } else if y >= rect.y + rect.h - r {
            y - (rect.y + rect.h - r)
        } else {
            0
        };
        let inset = if dy > 0 {
            let dx = ((r2 - dy * dy).max(0) as f32).sqrt().floor() as i32;
            (r - dx).max(0)
        } else {
            0
        };
        let rx0 = (rect.x + inset).max(0) as usize;
        let rx1 = (rect.x + rect.w - inset).min(bw as i32).max(0) as usize;
        if rx0 < rx1 {
            buf[y as usize * bw + rx0..y as usize * bw + rx1].fill(color);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn draw_rounded_border(
    buf: &mut [u32],
    bw: usize,
    bh: usize,
    rect: UiRect,
    radius: i32,
    thickness: i32,
    border_color: u32,
    fill_color: u32,
) {
    fill_rounded_rect(buf, bw, bh, rect, radius, border_color);
    let t = thickness.max(1);
    let inner = UiRect {
        x: rect.x + t,
        y: rect.y + t,
        w: (rect.w - t * 2).max(0),
        h: (rect.h - t * 2).max(0),
    };
    fill_rounded_rect(buf, bw, bh, inner, (radius - t).max(0), fill_color);
}

pub fn fill_circle(buf: &mut [u32], bw: usize, bh: usize, cx: i32, cy: i32, radius: i32, color: u32) {
    let r2 = radius * radius;
    for dy in -radius..=radius {
        let py = cy + dy;
        if py < 0 || py >= bh as i32 {
            continue;
        }
        let max_dx = ((r2 - dy * dy).max(0) as f32).sqrt().floor() as i32;
        let x0 = (cx - max_dx).max(0) as usize;
        let x1 = (cx + max_dx + 1).min(bw as i32).max(0) as usize;
        if x0 < x1 {
            buf[py as usize * bw + x0..py as usize * bw + x1].fill(color);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn draw_text(
    buf: &mut [u32],
    bw: usize,
    bh: usize,
    mut x: i32,
    y: i32,
    text: &str,
    color: u32,
    scale: i32,
) {
    let s = scale.max(1);
    for ch in text.chars() {
        let glyph = glyph_8x8(ch);
        for (row_idx, &bits) in glyph.iter().enumerate() {
            for col_idx in 0..8 {
                if (bits & (1 << col_idx)) != 0 {
                    fill_rect(
                        buf,
                        bw,
                        bh,
                        UiRect {
                            x: x + col_idx * s,
                            y: y + (row_idx as i32) * s,
                            w: s,
                            h: s,
                        },
                        color,
                    );
                }
            }
        }
        x += 8 * s;
    }
}

pub fn text_width(text: &str, scale: i32) -> i32 {
    text.chars().count() as i32 * 8 * scale.max(1)
}

pub fn compute_viewport(
    win_w: usize,
    win_h: usize,
    src_w: usize,
    src_h: usize,
    fit_to_window: bool,
) -> UiRect {
    if src_w == 0 || src_h == 0 || win_w == 0 || win_h == 0 {
        return UiRect {
            x: 0,
            y: 0,
            w: win_w as i32,
            h: win_h as i32,
        };
    }
    if !fit_to_window {
        let x = ((win_w as i32) - (src_w as i32)) / 2;
        let y = ((win_h as i32) - (src_h as i32)) / 2;
        return UiRect {
            x,
            y,
            w: src_w as i32,
            h: src_h as i32,
        };
    }
    let scale_x = win_w as f64 / src_w as f64;
    let scale_y = win_h as f64 / src_h as f64;
    let scale = scale_x.min(scale_y);
    let draw_w = ((src_w as f64 * scale).round() as i32).max(1);
    let draw_h = ((src_h as f64 * scale).round() as i32).max(1);
    UiRect {
        x: (win_w as i32 - draw_w) / 2,
        y: (win_h as i32 - draw_h) / 2,
        w: draw_w,
        h: draw_h,
    }
}

pub fn fill_letterbox(buf: &mut [u32], bw: usize, bh: usize, vp: UiRect, color: u32) {
    let w = bw as i32;
    let h = bh as i32;
    // Top bar
    if vp.y > 0 {
        fill_rect(buf, bw, bh, UiRect { x: 0, y: 0, w, h: vp.y }, color);
    }
    // Bottom bar
    let vp_bottom = vp.y + vp.h;
    if vp_bottom < h {
        fill_rect(buf, bw, bh, UiRect { x: 0, y: vp_bottom, w, h: h - vp_bottom }, color);
    }
    let mid_y = vp.y.max(0);
    let mid_h = (vp_bottom.min(h) - mid_y).max(0);
    if mid_h > 0 {
        // Left bar
        if vp.x > 0 {
            fill_rect(buf, bw, bh, UiRect { x: 0, y: mid_y, w: vp.x, h: mid_h }, color);
        }
        // Right bar
        let vp_right = vp.x + vp.w;
        if vp_right < w {
            fill_rect(buf, bw, bh, UiRect { x: vp_right, y: mid_y, w: w - vp_right, h: mid_h }, color);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn blit_scaled_xrgb(
    dst: &mut [u32],
    win_w: usize,
    win_h: usize,
    src: &[u32],
    src_w: usize,
    src_h: usize,
    vp: UiRect,
    dirty: Option<DirtyBounds>,
) {
    if src_w == 0 || src_h == 0 || vp.w <= 0 || vp.h <= 0 || src.len() < src_w * src_h {
        return;
    }

    let (dx0, dy0, dx1, dy1) = match dirty {
        Some(b) => {
            let x0 = vp.x + ((b.min_x as i64 * vp.w as i64) / src_w as i64) as i32 - 1;
            let y0 = vp.y + ((b.min_y as i64 * vp.h as i64) / src_h as i64) as i32 - 1;
            let x1 = vp.x + ((b.max_x as i64 * vp.w as i64 + src_w as i64 - 1) / src_w as i64) as i32 + 1;
            let y1 = vp.y + ((b.max_y as i64 * vp.h as i64 + src_h as i64 - 1) / src_h as i64) as i32 + 1;
            (
                x0.max(vp.x).max(0) as usize,
                y0.max(vp.y).max(0) as usize,
                x1.min(vp.x + vp.w).min(win_w as i32).max(0) as usize,
                y1.min(vp.y + vp.h).min(win_h as i32).max(0) as usize,
            )
        }
        None => (
            vp.x.max(0) as usize,
            vp.y.max(0) as usize,
            (vp.x + vp.w).min(win_w as i32).max(0) as usize,
            (vp.y + vp.h).min(win_h as i32).max(0) as usize,
        ),
    };

    if dx0 >= dx1 || dy0 >= dy1 {
        return;
    }

    // Fast path: 1:1 unscaled copy
    if vp.w as usize == src_w && vp.h as usize == src_h {
        let sx0 = (dx0 as i32 - vp.x) as usize;
        let copy_w = (dx1 - dx0).min(src_w.saturating_sub(sx0));
        if copy_w == 0 {
            return;
        }
        for dy in dy0..dy1 {
            let sy = (dy as i32 - vp.y) as usize;
            if sy >= src_h {
                break;
            }
            let src_off = sy * src_w + sx0;
            let dst_off = dy * win_w + dx0;
            dst[dst_off..dst_off + copy_w].copy_from_slice(&src[src_off..src_off + copy_w]);
        }
        return;
    }

    // High-quality separable Catmull-Rom bicubic scaling (fixed-point, 4-row ring cache).
    // Produces crisp, even font strokes on fractional scale ratios (e.g. 1080p -> 2K/Retina)
    // instead of jagged nearest-neighbor pixel doubling.
    let vp_w = vp.w as usize;
    let vp_h = vp.h as usize;
    let out_w = dx1 - dx0;
    let max_sx = (src_w - 1) as isize;
    let max_sy = (src_h - 1) as isize;

    let x_taps: Vec<([usize; 4], [i32; 4])> = (dx0..dx1)
        .map(|dx| {
            let dst_rel = (dx as i32 - vp.x) as f64;
            let src_f = ((dst_rel + 0.5) * (src_w as f64) / (vp_w as f64)) - 0.5;
            let base = src_f.floor() as isize;
            let t = (src_f - base as f64).clamp(0.0, 1.0);
            let idx = [
                (base - 1).clamp(0, max_sx) as usize,
                base.clamp(0, max_sx) as usize,
                (base + 1).clamp(0, max_sx) as usize,
                (base + 2).clamp(0, max_sx) as usize,
            ];
            (idx, catmull_rom_weights(t))
        })
        .collect();

    // 4-slot ring buffer indexed by (sy & 3). Any 4 consecutive source rows map to distinct slots.
    let mut cache_sy = [usize::MAX; 4];
    let mut cache_rows: [Vec<u32>; 4] = [
        vec![0u32; out_w],
        vec![0u32; out_w],
        vec![0u32; out_w],
        vec![0u32; out_w],
    ];

    for dy in dy0..dy1 {
        let dst_rel = (dy as i32 - vp.y) as f64;
        let src_f = ((dst_rel + 0.5) * (src_h as f64) / (vp_h as f64)) - 0.5;
        let base = src_f.floor() as isize;
        let t = (src_f - base as f64).clamp(0.0, 1.0);
        let ys = [
            (base - 1).clamp(0, max_sy) as usize,
            base.clamp(0, max_sy) as usize,
            (base + 1).clamp(0, max_sy) as usize,
            (base + 2).clamp(0, max_sy) as usize,
        ];
        let wy = catmull_rom_weights(t);

        for &sy in &ys {
            let slot = sy & 3;
            if cache_sy[slot] != sy {
                resample_row_catmull_rom(
                    &src[sy * src_w..(sy + 1) * src_w],
                    &x_taps,
                    &mut cache_rows[slot],
                );
                cache_sy[slot] = sy;
            }
        }

        let dst_start = dy * win_w + dx0;
        let dst_row = &mut dst[dst_start..dst_start + out_w];
        if wy == [0, 256, 0, 0] {
            dst_row.copy_from_slice(&cache_rows[ys[1] & 3]);
            continue;
        }

        let r0 = &cache_rows[ys[0] & 3];
        let r1 = &cache_rows[ys[1] & 3];
        let r2 = &cache_rows[ys[2] & 3];
        let r3 = &cache_rows[ys[3] & 3];
        let (wy0, wy1, wy2, wy3) = (wy[0], wy[1], wy[2], wy[3]);

        for x in 0..out_w {
            let p0 = r0[x];
            let p1 = r1[x];
            let p2 = r2[x];
            let p3 = r3[x];

            let r = ((((p0 >> 16) & 0xFF) as i32 * wy0
                + ((p1 >> 16) & 0xFF) as i32 * wy1
                + ((p2 >> 16) & 0xFF) as i32 * wy2
                + ((p3 >> 16) & 0xFF) as i32 * wy3
                + 128)
                >> 8)
                .clamp(0, 255) as u32;
            let g = ((((p0 >> 8) & 0xFF) as i32 * wy0
                + ((p1 >> 8) & 0xFF) as i32 * wy1
                + ((p2 >> 8) & 0xFF) as i32 * wy2
                + ((p3 >> 8) & 0xFF) as i32 * wy3
                + 128)
                >> 8)
                .clamp(0, 255) as u32;
            let b = (((p0 & 0xFF) as i32 * wy0
                + (p1 & 0xFF) as i32 * wy1
                + (p2 & 0xFF) as i32 * wy2
                + (p3 & 0xFF) as i32 * wy3
                + 128)
                >> 8)
                .clamp(0, 255) as u32;

            dst_row[x] = (r << 16) | (g << 8) | b;
        }
    }
}

#[inline]
fn catmull_rom_weights(t: f64) -> [i32; 4] {
    let t2 = t * t;
    let t3 = t2 * t;
    let f0 = -0.5 * t + t2 - 0.5 * t3;
    let f2 = 0.5 * t + 2.0 * t2 - 1.5 * t3;
    let f3 = -0.5 * t2 + 0.5 * t3;
    let w0 = (f0 * 256.0).round() as i32;
    let w2 = (f2 * 256.0).round() as i32;
    let w3 = (f3 * 256.0).round() as i32;
    let w1 = 256 - w0 - w2 - w3;
    [w0, w1, w2, w3]
}

#[inline]
fn resample_row_catmull_rom(src_row: &[u32], x_taps: &[([usize; 4], [i32; 4])], dst_row: &mut [u32]) {
    for (d, &(ix, wx)) in dst_row.iter_mut().zip(x_taps.iter()) {
        if wx == [0, 256, 0, 0] {
            *d = src_row[ix[1]];
            continue;
        }
        let p0 = src_row[ix[0]];
        let p1 = src_row[ix[1]];
        let p2 = src_row[ix[2]];
        let p3 = src_row[ix[3]];

        let r = ((((p0 >> 16) & 0xFF) as i32 * wx[0]
            + ((p1 >> 16) & 0xFF) as i32 * wx[1]
            + ((p2 >> 16) & 0xFF) as i32 * wx[2]
            + ((p3 >> 16) & 0xFF) as i32 * wx[3]
            + 128)
            >> 8)
            .clamp(0, 255) as u32;
        let g = ((((p0 >> 8) & 0xFF) as i32 * wx[0]
            + ((p1 >> 8) & 0xFF) as i32 * wx[1]
            + ((p2 >> 8) & 0xFF) as i32 * wx[2]
            + ((p3 >> 8) & 0xFF) as i32 * wx[3]
            + 128)
            >> 8)
            .clamp(0, 255) as u32;
        let b = (((p0 & 0xFF) as i32 * wx[0]
            + (p1 & 0xFF) as i32 * wx[1]
            + (p2 & 0xFF) as i32 * wx[2]
            + (p3 & 0xFF) as i32 * wx[3]
            + 128)
            >> 8)
            .clamp(0, 255) as u32;

        *d = (r << 16) | (g << 8) | b;
    }
}

pub fn draw_cursor_overlay(buf: &mut [u32], bw: usize, bh: usize, cx: i32, cy: i32) {
    const ARROW: [&str; 12] = [
        "X...........",
        "XX..........",
        "XOX.........",
        "XOOX........",
        "XOOOX.......",
        "XOOOOX......",
        "XOOOOOX.....",
        "XOOOOOOX....",
        "XOOOOOXX....",
        "XOOXOOX.....",
        "XOX.XOOX....",
        "XX...XX.....",
    ];
    for (dy, row) in ARROW.iter().enumerate() {
        let py = cy + dy as i32;
        if py < 0 || py >= bh as i32 {
            continue;
        }
        for (dx, ch) in row.bytes().enumerate() {
            let px = cx + dx as i32;
            if px < 0 || px >= bw as i32 {
                continue;
            }
            match ch {
                b'X' => buf[py as usize * bw + px as usize] = 0x0010_1010,
                b'O' => buf[py as usize * bw + px as usize] = 0x00FF_FFFF,
                _ => {}
            }
        }
    }
}

/// Compact 8x8 ASCII bitmap font (LSB = leftmost pixel).
fn glyph_8x8(ch: char) -> [u8; 8] {
    match ch {
        ' ' => [0x00; 8],
        '!' => [0x18, 0x18, 0x18, 0x18, 0x18, 0x00, 0x18, 0x00],
        '"' => [0x36, 0x36, 0x14, 0x00, 0x00, 0x00, 0x00, 0x00],
        '#' => [0x36, 0x36, 0x7F, 0x36, 0x7F, 0x36, 0x36, 0x00],
        '%' => [0x63, 0x66, 0x0C, 0x18, 0x30, 0x63, 0x43, 0x00],
        '&' => [0x1C, 0x36, 0x1C, 0x3B, 0x6E, 0x66, 0x3B, 0x00],
        '\'' => [0x18, 0x18, 0x0C, 0x00, 0x00, 0x00, 0x00, 0x00],
        '(' => [0x30, 0x18, 0x0C, 0x0C, 0x0C, 0x18, 0x30, 0x00],
        ')' => [0x0C, 0x18, 0x30, 0x30, 0x30, 0x18, 0x0C, 0x00],
        '*' => [0x00, 0x66, 0x3C, 0xFF, 0x3C, 0x66, 0x00, 0x00],
        '+' => [0x00, 0x18, 0x18, 0x7E, 0x18, 0x18, 0x00, 0x00],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x18, 0x18, 0x0C],
        '-' => [0x00, 0x00, 0x00, 0x7E, 0x00, 0x00, 0x00, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x18, 0x18, 0x00],
        '/' => [0x60, 0x30, 0x18, 0x0C, 0x06, 0x03, 0x01, 0x00],
        '0' => [0x3E, 0x63, 0x73, 0x7B, 0x6F, 0x67, 0x3E, 0x00],
        '1' => [0x18, 0x1E, 0x18, 0x18, 0x18, 0x18, 0x7E, 0x00],
        '2' => [0x3E, 0x63, 0x60, 0x38, 0x0E, 0x03, 0x7F, 0x00],
        '3' => [0x3E, 0x63, 0x60, 0x3C, 0x60, 0x63, 0x3E, 0x00],
        '4' => [0x30, 0x38, 0x3C, 0x36, 0x7F, 0x30, 0x30, 0x00],
        '5' => [0x7F, 0x03, 0x3F, 0x60, 0x60, 0x63, 0x3E, 0x00],
        '6' => [0x3C, 0x06, 0x03, 0x3F, 0x63, 0x63, 0x3E, 0x00],
        '7' => [0x7F, 0x63, 0x30, 0x18, 0x0C, 0x0C, 0x0C, 0x00],
        '8' => [0x3E, 0x63, 0x63, 0x3E, 0x63, 0x63, 0x3E, 0x00],
        '9' => [0x3E, 0x63, 0x63, 0x7E, 0x60, 0x30, 0x1E, 0x00],
        ':' => [0x00, 0x18, 0x18, 0x00, 0x18, 0x18, 0x00, 0x00],
        ';' => [0x00, 0x18, 0x18, 0x00, 0x18, 0x18, 0x0C, 0x00],
        '<' => [0x30, 0x18, 0x0C, 0x06, 0x0C, 0x18, 0x30, 0x00],
        '=' => [0x00, 0x00, 0x7E, 0x00, 0x7E, 0x00, 0x00, 0x00],
        '>' => [0x0C, 0x18, 0x30, 0x60, 0x30, 0x18, 0x0C, 0x00],
        '?' => [0x3E, 0x63, 0x60, 0x38, 0x18, 0x00, 0x18, 0x00],
        '@' => [0x3E, 0x63, 0x7B, 0x7B, 0x3B, 0x03, 0x3E, 0x00],
        'A' => [0x1C, 0x36, 0x63, 0x63, 0x7F, 0x63, 0x63, 0x00],
        'B' => [0x3F, 0x63, 0x63, 0x3F, 0x63, 0x63, 0x3F, 0x00],
        'C' => [0x3E, 0x63, 0x03, 0x03, 0x03, 0x63, 0x3E, 0x00],
        'D' => [0x1F, 0x33, 0x63, 0x63, 0x63, 0x33, 0x1F, 0x00],
        'E' => [0x7F, 0x03, 0x03, 0x3F, 0x03, 0x03, 0x7F, 0x00],
        'F' => [0x7F, 0x03, 0x03, 0x3F, 0x03, 0x03, 0x03, 0x00],
        'G' => [0x3E, 0x63, 0x03, 0x73, 0x63, 0x63, 0x3E, 0x00],
        'H' => [0x63, 0x63, 0x63, 0x7F, 0x63, 0x63, 0x63, 0x00],
        'I' => [0x3C, 0x18, 0x18, 0x18, 0x18, 0x18, 0x3C, 0x00],
        'J' => [0x78, 0x30, 0x30, 0x30, 0x33, 0x33, 0x1E, 0x00],
        'K' => [0x63, 0x33, 0x1B, 0x0F, 0x1B, 0x33, 0x63, 0x00],
        'L' => [0x03, 0x03, 0x03, 0x03, 0x03, 0x03, 0x7F, 0x00],
        'M' => [0x63, 0x77, 0x7F, 0x6B, 0x63, 0x63, 0x63, 0x00],
        'N' => [0x63, 0x67, 0x6F, 0x7B, 0x73, 0x63, 0x63, 0x00],
        'O' => [0x3E, 0x63, 0x63, 0x63, 0x63, 0x63, 0x3E, 0x00],
        'P' => [0x3F, 0x63, 0x63, 0x3F, 0x03, 0x03, 0x03, 0x00],
        'Q' => [0x3E, 0x63, 0x63, 0x63, 0x6B, 0x33, 0x5E, 0x00],
        'R' => [0x3F, 0x63, 0x63, 0x3F, 0x1B, 0x33, 0x63, 0x00],
        'S' => [0x3E, 0x63, 0x03, 0x3E, 0x60, 0x63, 0x3E, 0x00],
        'T' => [0x7E, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x00],
        'U' => [0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x3E, 0x00],
        'V' => [0x63, 0x63, 0x63, 0x63, 0x36, 0x1C, 0x08, 0x00],
        'W' => [0x63, 0x63, 0x63, 0x6B, 0x7F, 0x77, 0x63, 0x00],
        'X' => [0x63, 0x36, 0x1C, 0x1C, 0x1C, 0x36, 0x63, 0x00],
        'Y' => [0x66, 0x66, 0x3C, 0x18, 0x18, 0x18, 0x18, 0x00],
        'Z' => [0x7F, 0x60, 0x30, 0x18, 0x0C, 0x06, 0x7F, 0x00],
        '[' => [0x3C, 0x0C, 0x0C, 0x0C, 0x0C, 0x0C, 0x3C, 0x00],
        '\\' => [0x03, 0x06, 0x0C, 0x18, 0x30, 0x60, 0x40, 0x00],
        ']' => [0x3C, 0x30, 0x30, 0x30, 0x30, 0x30, 0x3C, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x7F, 0x00],
        'a' => [0x00, 0x00, 0x3E, 0x60, 0x7E, 0x63, 0x7E, 0x00],
        'b' => [0x03, 0x03, 0x3F, 0x63, 0x63, 0x63, 0x3F, 0x00],
        'c' => [0x00, 0x00, 0x3E, 0x03, 0x03, 0x03, 0x3E, 0x00],
        'd' => [0x60, 0x60, 0x7E, 0x63, 0x63, 0x63, 0x7E, 0x00],
        'e' => [0x00, 0x00, 0x3E, 0x63, 0x7F, 0x03, 0x3E, 0x00],
        'f' => [0x38, 0x0C, 0x3E, 0x0C, 0x0C, 0x0C, 0x0C, 0x00],
        'g' => [0x00, 0x00, 0x7E, 0x63, 0x63, 0x7E, 0x60, 0x3E],
        'h' => [0x03, 0x03, 0x3F, 0x63, 0x63, 0x63, 0x63, 0x00],
        'i' => [0x18, 0x00, 0x1C, 0x18, 0x18, 0x18, 0x3C, 0x00],
        'j' => [0x30, 0x00, 0x38, 0x30, 0x30, 0x33, 0x1E, 0x00],
        'k' => [0x03, 0x03, 0x33, 0x1B, 0x0F, 0x1B, 0x33, 0x00],
        'l' => [0x1C, 0x18, 0x18, 0x18, 0x18, 0x18, 0x3C, 0x00],
        'm' => [0x00, 0x00, 0x37, 0x7F, 0x6B, 0x63, 0x63, 0x00],
        'n' => [0x00, 0x00, 0x3F, 0x63, 0x63, 0x63, 0x63, 0x00],
        'o' => [0x00, 0x00, 0x3E, 0x63, 0x63, 0x63, 0x3E, 0x00],
        'p' => [0x00, 0x00, 0x3F, 0x63, 0x63, 0x3F, 0x03, 0x03],
        'q' => [0x00, 0x00, 0x7E, 0x63, 0x63, 0x7E, 0x60, 0x60],
        'r' => [0x00, 0x00, 0x3B, 0x66, 0x06, 0x06, 0x06, 0x00],
        's' => [0x00, 0x00, 0x3E, 0x03, 0x3E, 0x60, 0x3E, 0x00],
        't' => [0x0C, 0x0C, 0x3E, 0x0C, 0x0C, 0x0C, 0x38, 0x00],
        'u' => [0x00, 0x00, 0x63, 0x63, 0x63, 0x63, 0x7E, 0x00],
        'v' => [0x00, 0x00, 0x63, 0x63, 0x63, 0x36, 0x1C, 0x00],
        'w' => [0x00, 0x00, 0x63, 0x63, 0x6B, 0x7F, 0x36, 0x00],
        'x' => [0x00, 0x00, 0x63, 0x36, 0x1C, 0x36, 0x63, 0x00],
        'y' => [0x00, 0x00, 0x63, 0x63, 0x63, 0x7E, 0x60, 0x3E],
        'z' => [0x00, 0x00, 0x7F, 0x30, 0x18, 0x0C, 0x7F, 0x00],
        '|' => [0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x00],
        '~' => [0x00, 0x00, 0x32, 0x4C, 0x00, 0x00, 0x00, 0x00],
        _ => [0x3E, 0x63, 0x30, 0x18, 0x18, 0x00, 0x18, 0x00],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catmull_rom_preserves_flat_color_and_smooths_edges() {
        // 1) Flat color stays exact under fractional 1.333x scaling (192x108 -> 256x144).
        let src_w = 192;
        let src_h = 108;
        let win_w = 256;
        let win_h = 144;
        let color = 0x001E_84C8;
        let src = vec![color; src_w * src_h];
        let mut dst = vec![0u32; win_w * win_h];
        let vp = compute_viewport(win_w, win_h, src_w, src_h, true);
        blit_scaled_xrgb(&mut dst, win_w, win_h, &src, src_w, src_h, vp, None);
        assert!(dst.iter().all(|&p| p == color), "flat color must not drift");

        // 2) Sharp vertical step edge produces smooth intermediate values (not nearest-neighbor).
        let mut step = vec![0x0010_1010u32; src_w * src_h];
        for y in 0..src_h {
            for x in (src_w / 2)..src_w {
                step[y * src_w + x] = 0x00F0_F0F0;
            }
        }
        let mut dst_step = vec![0u32; win_w * win_h];
        blit_scaled_xrgb(&mut dst_step, win_w, win_h, &step, src_w, src_h, vp, None);
        let mid_row = &dst_step[(win_h / 2) * win_w..(win_h / 2 + 1) * win_w];
        let has_intermediate = mid_row.iter().any(|&p| {
            let r = (p >> 16) & 0xFF;
            r > 0x20 && r < 0xE0
        });
        assert!(has_intermediate, "expected smooth interpolated transition across step edge");
    }
}
