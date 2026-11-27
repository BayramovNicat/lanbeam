use crate::platform::{CapturedFrame, InputInjector, Rect, ScreenCapturer};
use crate::protocol::MouseBtn;
use std::io;
use std::thread;
use std::time::{Duration, Instant};

pub struct DemoCapturer {
    width: u16,
    height: u16,
    bgra: Vec<u8>,
    dirty: Vec<Rect>,
    tick: u64,
    last_frame: Instant,
    cursor_x: u16,
    cursor_y: u16,
}

impl DemoCapturer {
    pub fn new() -> Self {
        let width: u16 = 1280;
        let height: u16 = 720;
        let mut bgra = vec![0u8; width as usize * height as usize * 4];
        for y in 0..height as usize {
            for x in 0..width as usize {
                let off = (y * width as usize + x) * 4;
                bgra[off] = 38;     // B
                bgra[off + 1] = 28; // G
                bgra[off + 2] = 22; // R
                bgra[off + 3] = 255;
            }
        }
        Self {
            width,
            height,
            bgra,
            dirty: vec![Rect {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            }],
            tick: 0,
            last_frame: Instant::now() - Duration::from_millis(33),
            cursor_x: 640,
            cursor_y: 360,
        }
    }
}

impl ScreenCapturer for DemoCapturer {
    fn screen_size(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    fn acquire_frame(&mut self, timeout_ms: u32) -> io::Result<Option<CapturedFrame<'_>>> {
        let target = Duration::from_millis(33);
        let elapsed = self.last_frame.elapsed();
        if elapsed < target {
            let wait = (target - elapsed).min(Duration::from_millis(timeout_ms as u64));
            thread::sleep(wait);
            if self.last_frame.elapsed() < target {
                return Ok(None);
            }
        }
        self.last_frame = Instant::now();
        self.tick = self.tick.wrapping_add(1);

        // Animate a small moving box so only a few 64x64 tiles are dirty each frame.
        let w = self.width as usize;
        let prev_bx = ((self.tick.saturating_sub(1) * 6) % 1000) as usize + 80;
        let bx = ((self.tick * 6) % 1000) as usize + 80;
        let by = 220usize;
        let bw = 120usize;
        let bh = 120usize;

        // Clear previous box
        for y in by..by + bh {
            for x in prev_bx..prev_bx + bw {
                let off = (y * w + x) * 4;
                self.bgra[off] = 38;
                self.bgra[off + 1] = 28;
                self.bgra[off + 2] = 22;
            }
        }
        // Draw new box
        for y in by..by + bh {
            for x in bx..bx + bw {
                let off = (y * w + x) * 4;
                self.bgra[off] = 220;
                self.bgra[off + 1] = 140;
                self.bgra[off + 2] = 55;
            }
        }

        self.dirty.clear();
        if self.tick <= 2 {
            self.dirty.push(Rect {
                left: 0,
                top: 0,
                right: self.width as i32,
                bottom: self.height as i32,
            });
        } else {
            self.dirty.push(Rect {
                left: prev_bx as i32,
                top: by as i32,
                right: (prev_bx + bw) as i32,
                bottom: (by + bh) as i32,
            });
            self.dirty.push(Rect {
                left: bx as i32,
                top: by as i32,
                right: (bx + bw) as i32,
                bottom: (by + bh) as i32,
            });
        }

        self.cursor_x = (bx + bw / 2) as u16;
        self.cursor_y = (by + bh / 2) as u16;

        Ok(Some(CapturedFrame {
            width: self.width,
            height: self.height,
            stride_bytes: w * 4,
            bgra: &self.bgra,
            dirty_rects: &self.dirty,
            cursor_x: self.cursor_x,
            cursor_y: self.cursor_y,
            cursor_visible: true,
        }))
    }
}

pub struct NoopInputInjector;

impl InputInjector for NoopInputInjector {
    fn move_mouse(&mut self, _x: u16, _y: u16, _screen_w: u16, _screen_h: u16) {}
    fn mouse_button(&mut self, _button: MouseBtn, _pressed: bool) {}
    fn mouse_wheel(&mut self, _delta_x: i16, _delta_y: i16) {}
    fn key_event(&mut self, _vk: u16, _pressed: bool) {}
    fn release_all(&mut self) {}
}
