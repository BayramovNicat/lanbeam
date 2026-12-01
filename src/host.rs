use crate::codec::{TileEncoder, estimate_dirty_tiles};
use crate::platform::{self, ClipboardPayload, H264Encoder, InputInjector, ScreenCapturer};
use crate::protocol::{
    CLIENT_CAP_H264, ClientMsg, PROTOCOL_VERSION, ServerMsg, read_client_msg,
    serialize_frame_update_into, serialize_server_msg_into, serialize_video_frame_into,
    write_server_msg,
};
use std::io::{self, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddrV4, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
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
                            platform::tune_tcp_stream(&stream);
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
    let _timer_guard = platform::HighResTimerGuard::new();

    let mut r_scratch = Vec::new();
    let client_caps = match read_client_msg(&mut stream, &mut r_scratch) {
        Ok(ClientMsg::Hello {
            version,
            capabilities,
        }) if version == PROTOCOL_VERSION => capabilities,
        _ => return,
    };
    let client_supports_h264 = (client_caps & CLIENT_CAP_H264) != 0;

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
    let Ok(shutdown_stream) = stream.try_clone() else {
        return;
    };

    let session_stop = Arc::new(AtomicBool::new(false));
    let ack_state = Arc::new((Mutex::new(0u32), Condvar::new()));
    let screen_dims = Arc::new(AtomicU32::new(((init_w as u32) << 16) | (init_h as u32)));
    let last_clip_seq = Arc::new(AtomicU64::new(platform::clipboard_change_count()));
    let bytes_sent = Arc::new(AtomicU64::new(0));

    let (write_tx, write_rx) = mpsc::sync_channel::<Vec<u8>>(2);
    let (recycle_tx, recycle_rx) = mpsc::sync_channel::<Vec<u8>>(3);
    for _ in 0..3 {
        let _ = recycle_tx.try_send(Vec::with_capacity(128 * 1024));
    }

    // Dedicated writer thread overlaps socket writes with next frame capture & encode.
    let w_stop = Arc::clone(&session_stop);
    let w_ack = Arc::clone(&ack_state);
    let w_bytes = Arc::clone(&bytes_sent);
    let writer_thread = thread::Builder::new()
        .name("host-writer".into())
        .spawn(move || {
            while let Ok(buf) = write_rx.recv() {
                if w_stop.load(Ordering::Relaxed) {
                    break;
                }
                let len = buf.len() as u64;
                if stream.write_all(&buf).is_err() {
                    w_stop.store(true, Ordering::Relaxed);
                    w_ack.1.notify_all();
                    break;
                }
                w_bytes.fetch_add(len, Ordering::Relaxed);
                let _ = recycle_tx.try_send(buf);
            }
            w_stop.store(true, Ordering::Relaxed);
            w_ack.1.notify_all();
        })
        .ok();

    let r_stop = Arc::clone(&session_stop);
    let r_global = Arc::clone(global_stop);
    let r_ack = Arc::clone(&ack_state);
    let r_dims = Arc::clone(&screen_dims);
    let r_clip_seq = Arc::clone(&last_clip_seq);
    let mut injector = injector_factory();

    let input_thread = thread::Builder::new()
        .name("host-input".into())
        .spawn(move || {
            let mut scratch = Vec::new();
            while !r_stop.load(Ordering::Relaxed) && !r_global.load(Ordering::Relaxed) {
                match read_client_msg(&mut reader_stream, &mut scratch) {
                    Ok(ClientMsg::FrameAck { frame_id, .. }) => {
                        if let Ok(mut guard) = r_ack.0.lock() {
                            if frame_id > *guard || (*guard).wrapping_sub(frame_id) > 0x8000_0000 {
                                *guard = frame_id;
                            }
                            r_ack.1.notify_one();
                        }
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
            r_ack.1.notify_all();
        })
        .ok();

    // Offload clipboard polling so OpenClipboard retries & LZ4 image compression never stall video.
    let c_stop = Arc::clone(&session_stop);
    let c_global = Arc::clone(global_stop);
    let c_seq = Arc::clone(&last_clip_seq);
    let c_tx = write_tx.clone();
    let clipboard_thread = thread::Builder::new()
        .name("host-clipboard".into())
        .spawn(move || {
            let mut last_check = Instant::now();
            while !c_stop.load(Ordering::Relaxed) && !c_global.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(50));
                if last_check.elapsed() < Duration::from_millis(300) {
                    continue;
                }
                last_check = Instant::now();
                let seq = platform::clipboard_change_count();
                if seq != 0 && seq != c_seq.load(Ordering::Relaxed) {
                    c_seq.store(seq, Ordering::Relaxed);
                    if let Some(payload) = platform::read_clipboard() {
                        let msg = ServerMsg::ClipboardSet {
                            format: payload.format,
                            data: payload.data,
                        };
                        let mut buf = Vec::with_capacity(payload_hint(&msg));
                        serialize_server_msg_into(&mut buf, &msg);
                        if c_tx.send(buf).is_err() {
                            break;
                        }
                    }
                }
            }
        })
        .ok();

    const MAX_IN_FLIGHT: u32 = 3;
    const H264_ENTER_DIRTY_TILES: usize = 64;
    const H264_ENTER_STREAK: u8 = 3;
    const H264_STREAK_WINDOW: Duration = Duration::from_millis(250);
    const H264_SETTLE_IDLE: Duration = Duration::from_millis(500);

    let session_start = Instant::now();
    let mut encoder = TileEncoder::new();
    let mut h264_encoder: Option<Box<dyn H264Encoder>> = if client_supports_h264 {
        platform::create_h264_encoder(init_w, init_h)
    } else {
        None
    };
    let mut h264_dims = (init_w, init_h);
    let mut h264_disabled = !client_supports_h264 || h264_encoder.is_none();
    let mut in_h264_mode = false;
    let mut heavy_streak: u8 = 0;
    let mut force_h264_idr = false;
    let mut force_tile_keyframe = false;
    let mut last_heavy_motion = Instant::now() - H264_SETTLE_IDLE;

    let mut frame_id: u32 = 1;
    let mut last_sent = Instant::now();
    let mut stats_timer = Instant::now();
    let mut frames_in_sec: u16 = 0;

    while !session_stop.load(Ordering::Relaxed) && !global_stop.load(Ordering::Relaxed) {
        {
            let (lock, cvar) = &*ack_state;
            if let Ok(mut acked) = lock.lock() {
                while frame_id.saturating_sub(*acked) > MAX_IN_FLIGHT
                    && !session_stop.load(Ordering::Relaxed)
                    && !global_stop.load(Ordering::Relaxed)
                {
                    let Ok((g, _)) = cvar.wait_timeout(acked, Duration::from_millis(25)) else {
                        break;
                    };
                    acked = g;
                }
            }
        }
        if session_stop.load(Ordering::Relaxed) || global_stop.load(Ordering::Relaxed) {
            break;
        }

        match capturer.acquire_frame(16) {
            Ok(Some(frame)) => {
                let t_enc = Instant::now();
                let capture_us = session_start.elapsed().as_micros() as u64;
                screen_dims.store(
                    ((frame.width as u32) << 16) | (frame.height as u32),
                    Ordering::Relaxed,
                );

                if !h264_disabled && h264_dims != (frame.width, frame.height) {
                    h264_encoder = platform::create_h264_encoder(frame.width, frame.height);
                    h264_dims = (frame.width, frame.height);
                    in_h264_mode = false;
                    force_tile_keyframe = true;
                    if h264_encoder.is_none() {
                        h264_disabled = true;
                    }
                }

                let dirty_tile_count =
                    estimate_dirty_tiles(frame.dirty_rects, frame.width, frame.height);
                if frame_id > 1 && dirty_tile_count >= H264_ENTER_DIRTY_TILES {
                    if last_heavy_motion.elapsed() <= H264_STREAK_WINDOW {
                        heavy_streak = heavy_streak.saturating_add(1);
                    } else {
                        heavy_streak = 1;
                    }
                    last_heavy_motion = Instant::now();
                } else {
                    heavy_streak = 0;
                }

                let want_h264 = frame_id > 1
                    && h264_encoder.is_some()
                    && (heavy_streak >= H264_ENTER_STREAK
                        || (in_h264_mode && last_heavy_motion.elapsed() < H264_SETTLE_IDLE));

                let mut sent_h264 = false;
                if want_h264 && let Some(h264) = h264_encoder.as_mut() {
                    if !in_h264_mode {
                        in_h264_mode = true;
                        force_h264_idr = true;
                    }
                    match h264.encode_bgra(frame.bgra, frame.stride_bytes, force_h264_idr) {
                        Ok(Some(encoded)) => {
                            force_h264_idr = false;
                            last_sent = Instant::now();
                            let encode_us =
                                t_enc.elapsed().as_micros().min(u32::MAX as u128) as u32;
                            let mut pkt = recycle_rx
                                .try_recv()
                                .unwrap_or_else(|_| Vec::with_capacity(128 * 1024));
                            serialize_video_frame_into(
                                &mut pkt,
                                frame_id,
                                frame.width,
                                frame.height,
                                capture_us,
                                encode_us,
                                encoded.is_keyframe,
                                encoded.data,
                            );
                            if write_tx.send(pkt).is_err() {
                                break;
                            }
                            frames_in_sec = frames_in_sec.saturating_add(1);
                            frame_id = frame_id.wrapping_add(1).max(1);
                            sent_h264 = true;
                        }
                        Ok(None) => {
                            sent_h264 = true;
                        }
                        Err(err) => {
                            eprintln!(
                                "[lanbeam-host] H.264 encode failed, falling back to tiles: {err}"
                            );
                            h264_encoder = None;
                            h264_disabled = true;
                            in_h264_mode = false;
                            heavy_streak = 0;
                            force_tile_keyframe = true;
                        }
                    }
                }

                if !sent_h264 {
                    let settling_from_h264 = in_h264_mode;
                    in_h264_mode = false;
                    let force_key = frame_id == 1 || std::mem::take(&mut force_tile_keyframe);
                    let (tiles, move_rects): (Vec<_>, &[crate::protocol::MoveRect]) =
                        if settling_from_h264 && !force_key {
                            (
                                encoder.encode_settle_frame(
                                    frame.bgra,
                                    frame.stride_bytes,
                                    frame.width,
                                    frame.height,
                                ),
                                &[],
                            )
                        } else {
                            (
                                encoder.encode_frame(
                                    frame.bgra,
                                    frame.stride_bytes,
                                    frame.width,
                                    frame.height,
                                    frame.move_rects,
                                    frame.dirty_rects,
                                    force_key,
                                ),
                                frame.move_rects,
                            )
                        };
                    if !settling_from_h264
                        && tiles.is_empty()
                        && move_rects.is_empty()
                        && last_sent.elapsed() < Duration::from_secs(1)
                    {
                        continue;
                    }
                    last_sent = Instant::now();
                    let encode_us = t_enc.elapsed().as_micros().min(u32::MAX as u128) as u32;

                    let mut pkt = recycle_rx
                        .try_recv()
                        .unwrap_or_else(|_| Vec::with_capacity(128 * 1024));
                    serialize_frame_update_into(
                        &mut pkt,
                        frame_id,
                        frame.width,
                        frame.height,
                        capture_us,
                        encode_us,
                        move_rects,
                        &tiles,
                    );
                    if write_tx.send(pkt).is_err() {
                        break;
                    }
                    frames_in_sec = frames_in_sec.saturating_add(1);
                    frame_id = frame_id.wrapping_add(1).max(1);
                }
            }
            Ok(None) => {
                // Once motion stops after an H.264 burst, settle only changed tiles losslessly
                // and always send FrameUpdate so the viewer switches back to the RGBA buffer.
                if in_h264_mode
                    && last_heavy_motion.elapsed() >= H264_SETTLE_IDLE
                    && let Some(frame) = capturer.last_frame()
                {
                    in_h264_mode = false;
                    force_tile_keyframe = false;
                    heavy_streak = 0;
                    let t_enc = Instant::now();
                    let capture_us = session_start.elapsed().as_micros() as u64;
                    let tiles = encoder.encode_settle_frame(
                        frame.bgra,
                        frame.stride_bytes,
                        frame.width,
                        frame.height,
                    );
                    last_sent = Instant::now();
                    let encode_us = t_enc.elapsed().as_micros().min(u32::MAX as u128) as u32;
                    let mut pkt = recycle_rx
                        .try_recv()
                        .unwrap_or_else(|_| Vec::with_capacity(128 * 1024));
                    serialize_frame_update_into(
                        &mut pkt,
                        frame_id,
                        frame.width,
                        frame.height,
                        capture_us,
                        encode_us,
                        &[],
                        &tiles,
                    );
                    if write_tx.send(pkt).is_err() {
                        break;
                    }
                    frames_in_sec = frames_in_sec.saturating_add(1);
                    frame_id = frame_id.wrapping_add(1).max(1);
                }
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(20));
            }
        }

        if stats_timer.elapsed() >= Duration::from_secs(1) {
            let bytes = bytes_sent.swap(0, Ordering::Relaxed);
            let kbps = ((bytes * 8) / 1000) as u32;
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
            stats_timer = Instant::now();
        }
    }

    session_stop.store(true, Ordering::Relaxed);
    ack_state.1.notify_all();
    drop(write_tx);
    let _ = shutdown_stream.shutdown(Shutdown::Both);
    if let Some(h) = clipboard_thread {
        let _ = h.join();
    }
    if let Some(h) = writer_thread {
        let _ = h.join();
    }
    if let Some(h) = input_thread {
        let _ = h.join();
    }
}

fn payload_hint(msg: &ServerMsg) -> usize {
    match msg {
        ServerMsg::ClipboardSet { data, .. } => data.len() + 16,
        _ => 256,
    }
}
