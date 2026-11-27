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
#[path = "../src/viewer.rs"]
mod viewer;

use host::HostService;
use platform::{CapturedFrame, InputInjector, Rect, ScreenCapturer};
use protocol::MouseBtn;
use viewer::ViewerSession;

struct MockCapturer {
    w: u16,
    h: u16,
    bgra: Vec<u8>,
    dirty: Vec<Rect>,
    sent_once: bool,
}

impl MockCapturer {
    fn new(w: u16, h: u16) -> Self {
        let mut bgra = vec![0u8; w as usize * h as usize * 4];
        for px in bgra.as_chunks_mut::<4>().0 {
            px[0] = 10;  // B
            px[1] = 200; // G
            px[2] = 30;  // R
            px[3] = 255;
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
            sent_once: false,
        }
    }
}

impl ScreenCapturer for MockCapturer {
    fn screen_size(&self) -> (u16, u16) {
        (self.w, self.h)
    }

    fn acquire_frame(&mut self, timeout_ms: u32) -> io::Result<Option<CapturedFrame<'_>>> {
        if self.sent_once {
            std::thread::sleep(Duration::from_millis(timeout_ms.min(10) as u64));
            return Ok(None);
        }
        self.sent_once = true;
        Ok(Some(CapturedFrame {
            width: self.w,
            height: self.h,
            stride_bytes: self.w as usize * 4,
            bgra: &self.bgra,
            dirty_rects: &self.dirty,
            cursor_x: 32,
            cursor_y: 16,
            cursor_visible: true,
        }))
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

    // Wait up to 2s for first decoded frame
    let start = Instant::now();
    let mut got_pixel = false;
    while start.elapsed() < Duration::from_secs(2) {
        if let Ok(fb) = viewer.fb.lock()
            && fb.pixels.first().copied() == Some((30 << 16) | (200 << 8) | 10)
        {
            got_pixel = true;
            assert_eq!(fb.cursor_x, 32);
            assert_eq!(fb.cursor_y, 16);
            assert!(fb.cursor_visible);
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(got_pixel, "expected decoded frame pixel");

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
