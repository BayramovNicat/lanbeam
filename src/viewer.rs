use crate::codec::{DirtyBounds, TileDecoder, apply_move_rects_u32};
use crate::platform::{self, ClipboardPayload};
use crate::protocol::{
    CLIENT_CAP_H264, ClientMsg, ClipboardFormat, MouseBtn, PROTOCOL_VERSION, ServerMsgRef,
    TileCodec, read_server_msg_borrowed_timed, write_client_msg,
};
#[cfg(target_os = "macos")]
use crate::video_decoder::{DecodedVideoFrame, VideoToolboxDecoder};
use std::collections::VecDeque;
use std::io;
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub struct FrameMetrics {
    pub frame_id: u32,
    pub wire_bytes: usize,
    pub host_encode_us: u32,
    pub wire_recv_us: u32,
    pub decode_us: u32,
    pub move_rect_count: u16,
    pub lz4_tile_count: u16,
    pub jpeg_tile_count: u16,
    pub raw_tile_count: u16,
    pub h264_frame: bool,
    pub capture_us: u64,
}

#[derive(Clone)]
pub struct SharedFrameBuffer {
    pub width: u16,
    pub height: u16,
    pub pixels: Vec<u32>,
    pub dirty: Option<DirtyBounds>,
    #[cfg(target_os = "macos")]
    pub latest_video: Option<Arc<DecodedVideoFrame>>,
    #[cfg(target_os = "macos")]
    pub video_active: bool,
    pub fps: u16,
    pub kbps: u32,
    pub connected: bool,
    pub error: Option<String>,
    pub hostname: String,
    pub pending_clipboard: Option<ClipboardPayload>,
}

#[derive(Default)]
struct WriterPending {
    pending_ack: Option<(u32, u64)>,
    pending_mouse_move: Option<(u16, u16)>,
    small_events: VecDeque<ClientMsg>,
    pending_clipboard: Option<(ClipboardFormat, Vec<u8>)>,
    closed: bool,
}

#[derive(Clone)]
struct WriterQueue {
    inner: Arc<(Mutex<WriterPending>, Condvar)>,
}

impl WriterQueue {
    fn new() -> Self {
        Self {
            inner: Arc::new((Mutex::new(WriterPending::default()), Condvar::new())),
        }
    }

    fn set_ack(&self, frame_id: u32, echo_capture_us: u64) {
        if let Ok(mut g) = self.inner.0.lock() {
            g.pending_ack = Some((frame_id, echo_capture_us));
            self.inner.1.notify_one();
        }
    }

    fn set_mouse_move(&self, x: u16, y: u16) {
        if let Ok(mut g) = self.inner.0.lock() {
            g.pending_mouse_move = Some((x, y));
            self.inner.1.notify_one();
        }
    }

    fn push_event(&self, msg: ClientMsg) {
        if let Ok(mut g) = self.inner.0.lock() {
            if g.small_events.len() < 256 {
                g.small_events.push_back(msg);
            }
            self.inner.1.notify_one();
        }
    }

    fn set_clipboard(&self, format: ClipboardFormat, data: Vec<u8>) {
        if let Ok(mut g) = self.inner.0.lock() {
            g.pending_clipboard = Some((format, data));
            self.inner.1.notify_one();
        }
    }

    fn close(&self) {
        if let Ok(mut g) = self.inner.0.lock() {
            g.closed = true;
            self.inner.1.notify_all();
        }
    }

    fn pop_next(&self) -> Option<ClientMsg> {
        let Ok(mut g) = self.inner.0.lock() else {
            return None;
        };
        loop {
            if let Some((frame_id, echo_capture_us)) = g.pending_ack.take() {
                return Some(ClientMsg::FrameAck {
                    frame_id,
                    echo_capture_us,
                });
            }
            if let Some((x, y)) = g.pending_mouse_move.take() {
                return Some(ClientMsg::MouseMove { x, y });
            }
            if let Some(msg) = g.small_events.pop_front() {
                return Some(msg);
            }
            if let Some((format, data)) = g.pending_clipboard.take() {
                return Some(ClientMsg::ClipboardSet { format, data });
            }
            if g.closed {
                return None;
            }
            let Ok(next) = self.inner.1.wait(g) else {
                return None;
            };
            g = next;
        }
    }
}

pub struct ViewerSession {
    stop: Arc<AtomicBool>,
    occluded: Arc<AtomicBool>,
    pending_ack: Arc<Mutex<Option<(u32, u64)>>>,
    screen_dims: Arc<AtomicU32>,
    writer_queue: WriterQueue,
    shutdown_stream: TcpStream,
    pub fb: Arc<Mutex<SharedFrameBuffer>>,
    reader_handle: Option<JoinHandle<()>>,
    writer_handle: Option<JoinHandle<()>>,
}

impl ViewerSession {
    #[allow(dead_code)]
    pub fn connect<F>(addr: SocketAddr, on_frame: F) -> io::Result<Self>
    where
        F: Fn() + Send + 'static,
    {
        Self::connect_with_metrics(addr, on_frame, |_| {})
    }

    pub fn connect_with_metrics<F, M>(
        addr: SocketAddr,
        on_frame: F,
        mut on_metrics: M,
    ) -> io::Result<Self>
    where
        F: Fn() + Send + 'static,
        M: FnMut(FrameMetrics) + Send + 'static,
    {
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(2500))?;
        platform::tune_tcp_stream(&stream);
        stream.set_read_timeout(Some(Duration::from_millis(500)))?;

        let capabilities = if cfg!(target_os = "macos") {
            CLIENT_CAP_H264
        } else {
            0
        };
        let mut w_scratch = Vec::with_capacity(256);
        write_client_msg(
            &mut stream,
            &ClientMsg::Hello {
                version: PROTOCOL_VERSION,
                capabilities,
            },
            &mut w_scratch,
        )?;

        let mut r_scratch = Vec::with_capacity(128 * 1024);
        let (init_w, init_h, hostname) =
            match read_server_msg_borrowed_timed(&mut stream, &mut r_scratch)?.0 {
                ServerMsgRef::Hello {
                    width,
                    height,
                    hostname,
                } => (width, height, hostname),
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "expected ServerHello",
                    ));
                }
            };

        let mut w_stream = stream.try_clone()?;
        let shutdown_stream = stream.try_clone()?;
        let stop = Arc::new(AtomicBool::new(false));
        let occluded = Arc::new(AtomicBool::new(false));
        let pending_ack = Arc::new(Mutex::new(None));
        let screen_dims = Arc::new(AtomicU32::new(((init_w as u32) << 16) | (init_h as u32)));
        let fb = Arc::new(Mutex::new(SharedFrameBuffer {
            width: init_w,
            height: init_h,
            pixels: vec![0u32; init_w as usize * init_h as usize],
            dirty: None,
            #[cfg(target_os = "macos")]
            latest_video: None,
            #[cfg(target_os = "macos")]
            video_active: false,
            fps: 0,
            kbps: 0,
            connected: true,
            error: None,
            hostname,
            pending_clipboard: None,
        }));

        let writer_queue = WriterQueue::new();
        let w_stop = Arc::clone(&stop);
        let w_queue = writer_queue.clone();
        let writer_handle = thread::Builder::new()
            .name("viewer-writer".into())
            .spawn(move || {
                let mut scratch = Vec::with_capacity(256);
                while !w_stop.load(Ordering::Relaxed) {
                    let Some(msg) = w_queue.pop_next() else {
                        break;
                    };
                    if write_client_msg(&mut w_stream, &msg, &mut scratch).is_err() {
                        break;
                    }
                }
            })?;

        let r_stop = Arc::clone(&stop);
        let r_occluded = Arc::clone(&occluded);
        let r_pending_ack = Arc::clone(&pending_ack);
        let r_dims = Arc::clone(&screen_dims);
        let r_fb = Arc::clone(&fb);
        let ack_queue = writer_queue.clone();
        let reader_handle = thread::Builder::new()
            .name("viewer-reader".into())
            .spawn(move || {
                const OCCLUDED_ACK_INTERVAL: Duration = Duration::from_millis(350);
                let mut decoder = TileDecoder::new();
                #[cfg(target_os = "macos")]
                let mut h264_decoder: Option<VideoToolboxDecoder> = None;
                let mut local_w = init_w;
                let mut local_h = init_h;
                let mut local_pixels = vec![0u32; init_w as usize * init_h as usize];
                let mut stats_timer = Instant::now();
                let mut last_ack_time = Instant::now();
                let mut frames_in_sec: u16 = 0;
                let mut bytes_in_sec: u64 = 0;

                while !r_stop.load(Ordering::Relaxed) {
                    match read_server_msg_borrowed_timed(&mut stream, &mut r_scratch) {
                        Ok((
                            ServerMsgRef::FrameUpdate {
                                frame_id,
                                width,
                                height,
                                capture_us,
                                encode_us,
                                move_rects,
                                tiles,
                            },
                            wire_recv_us,
                            wire_bytes,
                        )) => {
                            bytes_in_sec += wire_bytes as u64;
                            frames_in_sec = frames_in_sec.saturating_add(1);

                            let t_dec = Instant::now();
                            let resized = local_w != width || local_h != height;
                            if resized {
                                local_w = width;
                                local_h = height;
                                local_pixels.clear();
                                local_pixels.resize(width as usize * height as usize, 0);
                                r_dims.store(
                                    ((width as u32) << 16) | (height as u32),
                                    Ordering::Relaxed,
                                );
                            }

                            // Decode MoveRects + tiles completely lock-free into reader-owned buffer.
                            let move_bounds = apply_move_rects_u32(
                                &mut local_pixels,
                                width,
                                height,
                                &move_rects,
                            );
                            let tile_bounds = decoder.decode_tiles_borrowed(
                                &tiles,
                                &mut local_pixels,
                                width,
                                height,
                            );
                            let decode_us =
                                t_dec.elapsed().as_micros().min(u32::MAX as u128) as u32;

                            // Immediately issue priority FrameAck before taking UI framebuffer lock.
                            let is_occluded = r_occluded.load(Ordering::Relaxed);
                            if !is_occluded || last_ack_time.elapsed() >= OCCLUDED_ACK_INTERVAL {
                                if let Ok(mut pa) = r_pending_ack.lock() {
                                    *pa = None;
                                }
                                ack_queue.set_ack(frame_id, capture_us);
                                last_ack_time = Instant::now();
                            } else if let Ok(mut pa) = r_pending_ack.lock() {
                                *pa = Some((frame_id, capture_us));
                            }

                            let mut lz4_tile_count = 0u16;
                            let mut jpeg_tile_count = 0u16;
                            let mut raw_tile_count = 0u16;
                            for t in &tiles {
                                match t.codec {
                                    TileCodec::Lz4Rgb24 => lz4_tile_count += 1,
                                    TileCodec::Jpeg => jpeg_tile_count += 1,
                                    TileCodec::RawXrgb => raw_tile_count += 1,
                                }
                            }
                            on_metrics(FrameMetrics {
                                frame_id,
                                wire_bytes,
                                host_encode_us: encode_us,
                                wire_recv_us,
                                decode_us,
                                move_rect_count: move_rects.len().min(u16::MAX as usize) as u16,
                                lz4_tile_count,
                                jpeg_tile_count,
                                raw_tile_count,
                                h264_frame: false,
                                capture_us,
                            });

                            let mut combined = merge_bounds(move_bounds, tile_bounds);
                            if resized {
                                combined = Some(DirtyBounds {
                                    min_x: 0,
                                    min_y: 0,
                                    max_x: width,
                                    max_y: height,
                                });
                            }

                            let mut stats_updated = false;
                            #[cfg(target_os = "macos")]
                            let mut exited_video = false;
                            #[cfg(not(target_os = "macos"))]
                            let exited_video = false;
                            if let Ok(mut guard) = r_fb.lock() {
                                if guard.width != width || guard.height != height {
                                    guard.width = width;
                                    guard.height = height;
                                    guard.pixels.clear();
                                    guard.pixels.resize(width as usize * height as usize, 0);
                                }
                                if let Some(b) = combined {
                                    copy_dirty_rect(
                                        &local_pixels,
                                        &mut guard.pixels,
                                        width as usize,
                                        height as usize,
                                        b,
                                    );
                                    guard.dirty = merge_bounds(guard.dirty, Some(b));
                                }
                                #[cfg(target_os = "macos")]
                                {
                                    exited_video = guard.video_active;
                                    guard.video_active = false;
                                    guard.latest_video = None;
                                }

                                if stats_timer.elapsed() >= Duration::from_secs(1) {
                                    guard.fps = frames_in_sec;
                                    guard.kbps = ((bytes_in_sec * 8) / 1000) as u32;
                                    frames_in_sec = 0;
                                    bytes_in_sec = 0;
                                    stats_timer = Instant::now();
                                    stats_updated = true;
                                }
                            }

                            if !is_occluded && (combined.is_some() || stats_updated || exited_video)
                            {
                                on_frame();
                            }
                        }
                        Ok((
                            ServerMsgRef::VideoFrame {
                                frame_id,
                                width,
                                height,
                                capture_us,
                                encode_us,
                                is_keyframe: _,
                                data,
                            },
                            wire_recv_us,
                            wire_bytes,
                        )) => {
                            bytes_in_sec += wire_bytes as u64;
                            frames_in_sec = frames_in_sec.saturating_add(1);

                            let t_dec = Instant::now();
                            let resized = local_w != width || local_h != height;
                            if resized {
                                local_w = width;
                                local_h = height;
                                local_pixels.clear();
                                local_pixels.resize(width as usize * height as usize, 0);
                                r_dims.store(
                                    ((width as u32) << 16) | (height as u32),
                                    Ordering::Relaxed,
                                );
                            }

                            #[cfg(target_os = "macos")]
                            let decoded_video = {
                                let dec = h264_decoder.get_or_insert_with(VideoToolboxDecoder::new);
                                dec.decode(data)
                            };
                            #[cfg(not(target_os = "macos"))]
                            let _ = data;

                            let decode_us =
                                t_dec.elapsed().as_micros().min(u32::MAX as u128) as u32;

                            let is_occluded = r_occluded.load(Ordering::Relaxed);
                            if !is_occluded || last_ack_time.elapsed() >= OCCLUDED_ACK_INTERVAL {
                                if let Ok(mut pa) = r_pending_ack.lock() {
                                    *pa = None;
                                }
                                ack_queue.set_ack(frame_id, capture_us);
                                last_ack_time = Instant::now();
                            } else if let Ok(mut pa) = r_pending_ack.lock() {
                                *pa = Some((frame_id, capture_us));
                            }

                            on_metrics(FrameMetrics {
                                frame_id,
                                wire_bytes,
                                host_encode_us: encode_us,
                                wire_recv_us,
                                decode_us,
                                move_rect_count: 0,
                                lz4_tile_count: 0,
                                jpeg_tile_count: 0,
                                raw_tile_count: 0,
                                h264_frame: true,
                                capture_us,
                            });

                            #[cfg(target_os = "macos")]
                            let has_video = decoded_video.is_some();
                            #[cfg(not(target_os = "macos"))]
                            let has_video = false;

                            let mut stats_updated = false;
                            if let Ok(mut guard) = r_fb.lock() {
                                if guard.width != width || guard.height != height {
                                    guard.width = width;
                                    guard.height = height;
                                    guard.pixels.clear();
                                    guard.pixels.resize(width as usize * height as usize, 0);
                                }
                                #[cfg(target_os = "macos")]
                                if let Some(vf) = decoded_video {
                                    guard.latest_video = Some(vf);
                                    guard.video_active = true;
                                }

                                if stats_timer.elapsed() >= Duration::from_secs(1) {
                                    guard.fps = frames_in_sec;
                                    guard.kbps = ((bytes_in_sec * 8) / 1000) as u32;
                                    frames_in_sec = 0;
                                    bytes_in_sec = 0;
                                    stats_timer = Instant::now();
                                    stats_updated = true;
                                }
                            }

                            if !is_occluded && (has_video || stats_updated) {
                                on_frame();
                            }
                        }
                        Ok((ServerMsgRef::ClipboardSet { format, data }, _, _)) => {
                            if let Ok(mut guard) = r_fb.lock() {
                                guard.pending_clipboard = Some(ClipboardPayload {
                                    format,
                                    data: data.to_vec(),
                                });
                            }
                            on_frame();
                        }
                        Ok((ServerMsgRef::Hello { .. }, _, _)) => {}
                        Err(e)
                            if e.kind() == io::ErrorKind::WouldBlock
                                || e.kind() == io::ErrorKind::TimedOut =>
                        {
                            if last_ack_time.elapsed() >= OCCLUDED_ACK_INTERVAL
                                && let Ok(mut pa) = r_pending_ack.lock()
                                && let Some((fid, cap_us)) = pa.take()
                            {
                                ack_queue.set_ack(fid, cap_us);
                                last_ack_time = Instant::now();
                            }
                            continue;
                        }
                        Err(e) => {
                            if !r_stop.load(Ordering::Relaxed)
                                && let Ok(mut guard) = r_fb.lock()
                            {
                                guard.connected = false;
                                guard.error = Some(e.to_string());
                            }
                            on_frame();
                            break;
                        }
                    }
                }
            })?;

        Ok(Self {
            stop,
            occluded,
            pending_ack,
            screen_dims,
            writer_queue,
            shutdown_stream,
            fb,
            reader_handle: Some(reader_handle),
            writer_handle: Some(writer_handle),
        })
    }

    pub fn screen_size(&self) -> (u16, u16) {
        let packed = self.screen_dims.load(Ordering::Relaxed);
        ((packed >> 16) as u16, (packed & 0xffff) as u16)
    }

    pub fn set_occluded(&self, occluded: bool) {
        self.occluded.store(occluded, Ordering::Relaxed);
        if !occluded
            && let Ok(mut pa) = self.pending_ack.lock()
            && let Some((fid, cap_us)) = pa.take()
        {
            self.writer_queue.set_ack(fid, cap_us);
        }
    }

    pub fn send_mouse_move(&self, x: u16, y: u16) {
        self.writer_queue.set_mouse_move(x, y);
    }

    pub fn send_mouse_button(&self, button: MouseBtn, pressed: bool) {
        self.writer_queue
            .push_event(ClientMsg::MouseButton { button, pressed });
    }

    pub fn send_mouse_wheel(&self, delta_x: i16, delta_y: i16) {
        self.writer_queue
            .push_event(ClientMsg::MouseWheel { delta_x, delta_y });
    }

    pub fn send_key(&self, vk: u16, pressed: bool) {
        self.writer_queue
            .push_event(ClientMsg::KeyEvent { vk, pressed });
    }

    pub fn send_clipboard(&self, format: ClipboardFormat, data: Vec<u8>) {
        self.writer_queue.set_clipboard(format, data);
    }
}

impl Drop for ViewerSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.writer_queue.close();
        let _ = self.shutdown_stream.shutdown(Shutdown::Both);
        if let Some(h) = self.reader_handle.take() {
            let _ = h.join();
        }
        if let Some(h) = self.writer_handle.take() {
            let _ = h.join();
        }
    }
}

#[inline]
fn merge_bounds(a: Option<DirtyBounds>, b: Option<DirtyBounds>) -> Option<DirtyBounds> {
    match (a, b) {
        (Some(mut x), Some(y)) => {
            x.merge(y);
            Some(x)
        }
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

fn copy_dirty_rect(src: &[u32], dst: &mut [u32], w: usize, h: usize, b: DirtyBounds) {
    let x0 = (b.min_x as usize).min(w);
    let x1 = (b.max_x as usize).min(w);
    let y0 = (b.min_y as usize).min(h);
    let y1 = (b.max_y as usize).min(h);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    if x0 == 0 && x1 == w && y0 == 0 && y1 == h {
        dst[..w * h].copy_from_slice(&src[..w * h]);
        return;
    }
    let copy_w = x1 - x0;
    for y in y0..y1 {
        let off = y * w + x0;
        dst[off..off + copy_w].copy_from_slice(&src[off..off + copy_w]);
    }
}
