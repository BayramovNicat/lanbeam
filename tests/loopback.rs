#![allow(dead_code)]

use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[path = "../src/codec.rs"]
mod codec;
#[path = "../src/host.rs"]
mod host;
#[path = "../src/platform/mod.rs"]
mod platform;
#[path = "../src/protocol.rs"]
mod protocol;
#[cfg(target_os = "macos")]
#[path = "../src/video_decoder.rs"]
mod video_decoder;
#[path = "../src/viewer.rs"]
mod viewer;

use codec::apply_move_rects_bgra;
use host::HostService;
use platform::{CapturedFrame, InputInjector, Rect, ScreenCapturer};
use protocol::{MouseBtn, MoveRect};
use viewer::ViewerSession;

struct MockCapturer {
    w: u16,
    h: u16,
    bgra: Vec<u8>,
    dirty: Vec<Rect>,
    moves: Vec<MoveRect>,
    frame_step: u8,
}

impl MockCapturer {
    fn new(w: u16, h: u16) -> Self {
        let mut bgra = vec![0u8; w as usize * h as usize * 4];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let off = (y * w as usize + x) * 4;
                if y >= 32 {
                    bgra[off] = 90;  // B
                    bgra[off + 1] = 150; // G
                    bgra[off + 2] = 210; // R
                } else {
                    bgra[off] = 10;  // B
                    bgra[off + 1] = 200; // G
                    bgra[off + 2] = 30;  // R
                }
                bgra[off + 3] = 255;
            }
        }
        Self {
            w,
            h,
            bgra,
            dirty: vec![Rect {
                left: 0,
                top: 0,
                right: w as i32,
                bottom: h as i32,
            }],
            moves: Vec::new(),
            frame_step: 0,
        }
    }
}

impl ScreenCapturer for MockCapturer {
    fn screen_size(&self) -> (u16, u16) {
        (self.w, self.h)
    }

    fn acquire_frame(&mut self, timeout_ms: u32) -> io::Result<Option<CapturedFrame<'_>>> {
        if self.frame_step == 0 {
            self.frame_step = 1;
            return Ok(Some(CapturedFrame {
                width: self.w,
                height: self.h,
                stride_bytes: self.w as usize * 4,
                bgra: &self.bgra,
                move_rects: &self.moves,
                dirty_rects: &self.dirty,
            }));
        }
        if self.frame_step == 1 {
            // Second frame: MoveRect scrolls bottom half (y=32..64) up to y=0..32!
            self.frame_step = 2;
            let mr = MoveRect {
                src_x: 0,
                src_y: 32,
                dst_x: 0,
                dst_y: 0,
                width: self.w,
                height: 32,
            };
            apply_move_rects_bgra(&mut self.bgra, self.w as usize * 4, self.w, self.h, &[mr]);
            self.moves.clear();
            self.moves.push(mr);
            self.dirty.clear();
            return Ok(Some(CapturedFrame {
                width: self.w,
                height: self.h,
                stride_bytes: self.w as usize * 4,
                bgra: &self.bgra,
                move_rects: &self.moves,
                dirty_rects: &self.dirty,
            }));
        }
        std::thread::sleep(Duration::from_millis(timeout_ms.min(10) as u64));
        Ok(None)
    }
}

#[derive(Default)]
struct MockInputState {
    moves: Vec<(u16, u16)>,
    keys: Vec<(u16, bool)>,
    released: bool,
}

struct MockInjector(Arc<Mutex<MockInputState>>);

impl InputInjector for MockInjector {
    fn move_mouse(&mut self, x: u16, y: u16, _sw: u16, _sh: u16) {
        self.0.lock().unwrap().moves.push((x, y));
    }
    fn mouse_button(&mut self, _button: MouseBtn, _pressed: bool) {}
    fn mouse_wheel(&mut self, _dx: i16, _dy: i16) {}
    fn key_event(&mut self, vk: u16, pressed: bool) {
        self.0.lock().unwrap().keys.push((vk, pressed));
    }
    fn release_all(&mut self) {
        self.0.lock().unwrap().released = true;
    }
}

#[test]
fn loopback_host_and_viewer_stream_and_input() {
    // Pick a free ephemeral port
    let probe = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);

    let input_state = Arc::new(Mutex::new(MockInputState::default()));
    let inj_state = Arc::clone(&input_state);

    let _host = HostService::start(
        port,
        "MOCK-WIN10".into(),
        || Ok(Box::new(MockCapturer::new(128, 64))),
        move || Box::new(MockInjector(Arc::clone(&inj_state))),
        || {},
    )
    .expect("host starts");

    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let viewer = ViewerSession::connect(addr, || {}).expect("viewer connects");

    // Wait up to 2s for MoveRect frame to update pixel (0,0) to (210, 150, 90)
    let expected_moved = (210 << 16) | (150 << 8) | 90;
    let start = Instant::now();
    let mut got_moved_pixel = false;
    while start.elapsed() < Duration::from_secs(2) {
        if let Ok(fb) = viewer.fb.lock()
            && fb.pixels.first().copied() == Some(expected_moved)
        {
            got_moved_pixel = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(got_moved_pixel, "expected initial + MoveRect decoded frame pixel");

    // Send mouse + key down, then disconnect and verify release_all runs.
    viewer.send_mouse_move(77, 44);
    viewer.send_key(0x41, true);
    std::thread::sleep(Duration::from_millis(80));
    drop(viewer);

    let wait_rel = Instant::now();
    while wait_rel.elapsed() < Duration::from_secs(2) {
        if input_state.lock().unwrap().released {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let st = input_state.lock().unwrap();
    assert!(st.moves.contains(&(77, 44)));
    assert!(st.keys.contains(&(0x41, true)));
    assert!(st.released);
}
