use crate::codec::TileEncoder;
use crate::platform::{self, ClipboardPayload, InputInjector, ScreenCapturer};
use crate::protocol::{
    ClientMsg, ServerMsg, read_client_msg, write_server_msg,
};
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostStatus {
    Stopped,
    Listening,
    Streaming {
        viewer_addr: String,
        fps: u16,
        kbps: u32,
    },
    Error(String),
}

pub struct HostService {
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<HostStatus>>,
    handle: Option<JoinHandle<()>>,
}

impl HostService {
    pub fn start<C, I, F>(
        tcp_port: u16,
        hostname: String,
        capturer_factory: C,
        injector_factory: I,
        on_status: F,
    ) -> io::Result<Self>
    where
        C: Fn() -> io::Result<Box<dyn ScreenCapturer>> + Send + 'static,
        I: Fn() -> Box<dyn InputInjector> + Send + 'static,
        F: Fn() + Send + 'static,
    {
        let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, tcp_port))?;
        listener.set_nonblocking(true)?;

        let stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(HostStatus::Listening));

        let stop_t = Arc::clone(&stop);
        let status_t = Arc::clone(&status);

        let handle = thread::Builder::new()
            .name("host-server".into())
            .spawn(move || {
                on_status();
                while !stop_t.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, addr)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_nodelay(true);
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));

                            set_status(
                                &status_t,
                                HostStatus::Streaming {
                                    viewer_addr: addr.ip().to_string(),
                                    fps: 0,
                                    kbps: 0,
                                },
                                &on_status,
                            );

                            run_host_session(
                                stream,
                                addr.ip().to_string(),
                                &hostname,
                                &stop_t,
                                &status_t,
                                &capturer_factory,
                                &injector_factory,
                                &on_status,
                            );

                            if !stop_t.load(Ordering::Relaxed) {
                                set_status(&status_t, HostStatus::Listening, &on_status);
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(50));
                        }
                        Err(e) => {
                            set_status(&status_t, HostStatus::Error(e.to_string()), &on_status);
                            break;
                        }
                    }
                }
                set_status(&status_t, HostStatus::Stopped, &on_status);
            })?;

        Ok(Self {
            stop,
            status,
            handle: Some(handle),
        })
    }

    pub fn status(&self) -> HostStatus {
        self.status
            .lock()
            .map(|g| g.clone())
            .unwrap_or(HostStatus::Stopped)
    }
}

impl Drop for HostService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn set_status<F: Fn()>(status: &Arc<Mutex<HostStatus>>, next: HostStatus, on_status: &F) {
    if let Ok(mut g) = status.lock() {
        *g = next;
    }
    on_status();
}

#[allow(clippy::too_many_arguments)]
fn run_host_session<C, I, F>(
    mut stream: TcpStream,
    viewer_addr: String,
    hostname: &str,
    global_stop: &Arc<AtomicBool>,
    status: &Arc<Mutex<HostStatus>>,
    capturer_factory: &C,
    injector_factory: &I,
    on_status: &F,
) where
    C: Fn() -> io::Result<Box<dyn ScreenCapturer>>,
    I: Fn() -> Box<dyn InputInjector>,
    F: Fn(),
{
    let mut r_scratch = Vec::new();
    match read_client_msg(&mut stream, &mut r_scratch) {
        Ok(ClientMsg::Hello { .. }) => {}
        _ => return,
    }

    let mut capturer = match capturer_factory() {
        Ok(c) => c,
        Err(e) => {
            set_status(status, HostStatus::Error(e.to_string()), on_status);
            return;
        }
    };
    let (init_w, init_h) = capturer.screen_size();

    let mut w_scratch = Vec::with_capacity(64 * 1024);
    if write_server_msg(
        &mut stream,
        &ServerMsg::Hello {
            width: init_w,
            height: init_h,
            hostname: hostname.to_string(),
        },
        &mut w_scratch,
    )
    .is_err()
    {
        return;
    }

    let Ok(mut reader_stream) = stream.try_clone() else {
        return;
    };

    let session_stop = Arc::new(AtomicBool::new(false));
    let acked_frame = Arc::new(AtomicU32::new(0));
    let screen_dims = Arc::new(AtomicU32::new(((init_w as u32) << 16) | (init_h as u32)));
    let last_clip_seq = Arc::new(AtomicU64::new(platform::clipboard_change_count()));

    let r_stop = Arc::clone(&session_stop);
    let r_global = Arc::clone(global_stop);
    let r_ack = Arc::clone(&acked_frame);
    let r_dims = Arc::clone(&screen_dims);
    let r_clip_seq = Arc::clone(&last_clip_seq);
    let mut injector = injector_factory();

    let input_thread = thread::Builder::new()
        .name("host-input".into())
        .spawn(move || {
            let mut scratch = Vec::new();
            while !r_stop.load(Ordering::Relaxed) && !r_global.load(Ordering::Relaxed) {
                match read_client_msg(&mut reader_stream, &mut scratch) {
                    Ok(ClientMsg::FrameAck { frame_id }) => {
                        r_ack.store(frame_id, Ordering::Relaxed);
                    }
                    Ok(ClientMsg::MouseMove { x, y }) => {
                        let packed = r_dims.load(Ordering::Relaxed);
                        let sw = (packed >> 16) as u16;
                        let sh = (packed & 0xffff) as u16;
                        injector.move_mouse(x, y, sw, sh);
                    }
                    Ok(ClientMsg::MouseButton { button, pressed }) => {
                        injector.mouse_button(button, pressed);
                    }
                    Ok(ClientMsg::MouseWheel { delta_x, delta_y }) => {
                        injector.mouse_wheel(delta_x, delta_y);
                    }
                    Ok(ClientMsg::KeyEvent { vk, pressed }) => {
                        injector.key_event(vk, pressed);
                    }
                    Ok(ClientMsg::ClipboardSet { format, data }) => {
                        let payload = ClipboardPayload { format, data };
                        if platform::write_clipboard(&payload) {
                            r_clip_seq.store(platform::clipboard_change_count(), Ordering::Relaxed);
                        }
                    }
                    Ok(ClientMsg::Hello { .. }) => {}
                    Err(e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            || e.kind() == io::ErrorKind::TimedOut =>
                    {
                        continue;
                    }
                    Err(_) => break,
                }
            }
            injector.release_all();
            r_stop.store(true, Ordering::Relaxed);
        })
        .ok();

    let mut encoder = TileEncoder::new();
    let mut frame_id: u32 = 1;
    let mut last_cursor = (0u16, 0u16, false);
    let mut last_sent = Instant::now();
    let mut stats_timer = Instant::now();
    let mut clip_poll_timer = Instant::now();
    let mut frames_in_sec: u16 = 0;
    let mut bytes_in_sec: u64 = 0;

    while !session_stop.load(Ordering::Relaxed) && !global_stop.load(Ordering::Relaxed) {
        if clip_poll_timer.elapsed() >= Duration::from_millis(300) {
            clip_poll_timer = Instant::now();
            let seq = platform::clipboard_change_count();
            if seq != 0 && seq != last_clip_seq.load(Ordering::Relaxed) {
                last_clip_seq.store(seq, Ordering::Relaxed);
                if let Some(payload) = platform::read_clipboard() {
                    let msg = ServerMsg::ClipboardSet {
                        format: payload.format,
                        data: payload.data,
                    };
                    if write_server_msg(&mut stream, &msg, &mut w_scratch).is_err() {
                        break;
                    }
                }
            }
        }
        // Bounded 2-frame in-flight window prevents Wi-Fi TCP bufferbloat.
        let acked = acked_frame.load(Ordering::Relaxed);
        if frame_id.saturating_sub(acked) > 2 {
            thread::sleep(Duration::from_millis(2));
            continue;
        }

        match capturer.acquire_frame(16) {
            Ok(Some(frame)) => {
                screen_dims.store(
                    ((frame.width as u32) << 16) | (frame.height as u32),
                    Ordering::Relaxed,
                );
                let force_key = frame_id == 1;
                let tiles = encoder.encode_dirty_rects(
                    frame.bgra,
                    frame.stride_bytes,
                    frame.width,
                    frame.height,
                    frame.dirty_rects,
                    force_key,
                );
                let cursor_now = (frame.cursor_x, frame.cursor_y, frame.cursor_visible);
                let cursor_changed = cursor_now != last_cursor;
                if tiles.is_empty() && !cursor_changed && last_sent.elapsed() < Duration::from_secs(1) {
                    continue;
                }
                last_cursor = cursor_now;
                last_sent = Instant::now();

                let msg = ServerMsg::FrameUpdate {
                    frame_id,
                    width: frame.width,
                    height: frame.height,
                    cursor_x: frame.cursor_x,
                    cursor_y: frame.cursor_y,
                    cursor_visible: frame.cursor_visible,
                    tiles,
                };
                if write_server_msg(&mut stream, &msg, &mut w_scratch).is_err() {
                    break;
                }
                bytes_in_sec += w_scratch.len() as u64;
                frames_in_sec = frames_in_sec.saturating_add(1);
                frame_id = frame_id.wrapping_add(1).max(1);
            }
            Ok(None) => {}
            Err(_) => {
                thread::sleep(Duration::from_millis(20));
            }
        }

        if stats_timer.elapsed() >= Duration::from_secs(1) {
            let kbps = ((bytes_in_sec * 8) / 1000) as u32;
            set_status(
                status,
                HostStatus::Streaming {
                    viewer_addr: viewer_addr.clone(),
                    fps: frames_in_sec,
                    kbps,
                },
                on_status,
            );
            frames_in_sec = 0;
            bytes_in_sec = 0;
            stats_timer = Instant::now();
        }
    }

    session_stop.store(true, Ordering::Relaxed);
    let _ = stream.shutdown(std::net::Shutdown::Both);
    if let Some(h) = input_thread {
        let _ = h.join();
    }
}
