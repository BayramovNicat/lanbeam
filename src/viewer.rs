use crate::codec::{DirtyBounds, TileDecoder};
use crate::platform::ClipboardPayload;
use crate::protocol::{
    ClientMsg, ClipboardFormat, MouseBtn, PROTOCOL_VERSION, ServerMsg, read_server_msg,
    write_client_msg,
};
use std::io;
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct SharedFrameBuffer {
    pub width: u16,
    pub height: u16,
    pub pixels: Vec<u32>,
    pub dirty: Option<DirtyBounds>,
    pub cursor_x: u16,
    pub cursor_y: u16,
    pub cursor_visible: bool,
    pub fps: u16,
    pub kbps: u32,
    pub connected: bool,
    pub error: Option<String>,
    pub hostname: String,
    pub pending_clipboard: Option<ClipboardPayload>,
}

pub struct ViewerSession {
    stop: Arc<AtomicBool>,
    occluded: Arc<AtomicBool>,
    pending_ack: Arc<AtomicU32>,
    tx: SyncSender<ClientMsg>,
    pub fb: Arc<Mutex<SharedFrameBuffer>>,
    reader_handle: Option<JoinHandle<()>>,
    writer_handle: Option<JoinHandle<()>>,
}

impl ViewerSession {
    pub fn connect<F>(addr: SocketAddr, on_frame: F) -> io::Result<Self>
    where
        F: Fn() + Send + 'static,
    {
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(2500))?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(Duration::from_millis(500)))?;

        let mut w_scratch = Vec::with_capacity(256);
        write_client_msg(
            &mut stream,
            &ClientMsg::Hello {
                version: PROTOCOL_VERSION,
            },
            &mut w_scratch,
        )?;

        let mut r_scratch = Vec::with_capacity(64 * 1024);
        let (init_w, init_h, hostname) = match read_server_msg(&mut stream, &mut r_scratch)? {
            ServerMsg::Hello {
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
        let stop = Arc::new(AtomicBool::new(false));
        let occluded = Arc::new(AtomicBool::new(false));
        let pending_ack = Arc::new(AtomicU32::new(0));
        let fb = Arc::new(Mutex::new(SharedFrameBuffer {
            width: init_w,
            height: init_h,
            pixels: vec![0u32; init_w as usize * init_h as usize],
            dirty: None,
            cursor_x: 0,
            cursor_y: 0,
            cursor_visible: false,
            fps: 0,
            kbps: 0,
            connected: true,
            error: None,
            hostname,
            pending_clipboard: None,
        }));

        let (tx, rx) = mpsc::sync_channel::<ClientMsg>(256);
        let w_stop = Arc::clone(&stop);
        let writer_handle = thread::Builder::new()
            .name("viewer-writer".into())
            .spawn(move || {
                let mut scratch = Vec::with_capacity(256);
                while !w_stop.load(Ordering::Relaxed) {
                    match rx.recv_timeout(Duration::from_millis(100)) {
                        Ok(msg) => {
                            if write_client_msg(&mut w_stream, &msg, &mut scratch).is_err() {
                                break;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })?;

        let r_stop = Arc::clone(&stop);
        let r_occluded = Arc::clone(&occluded);
        let r_pending_ack = Arc::clone(&pending_ack);
        let r_fb = Arc::clone(&fb);
        let ack_tx = tx.clone();
        let reader_handle = thread::Builder::new()
            .name("viewer-reader".into())
            .spawn(move || {
                const OCCLUDED_ACK_INTERVAL: Duration = Duration::from_millis(350);
                let mut decoder = TileDecoder::new();
                let mut stats_timer = Instant::now();
                let mut last_ack_time = Instant::now();
                let mut prev_cursor = (0u16, 0u16, false);
                let mut frames_in_sec: u16 = 0;
                let mut bytes_in_sec: u64 = 0;

                while !r_stop.load(Ordering::Relaxed) {
                    match read_server_msg(&mut stream, &mut r_scratch) {
                        Ok(ServerMsg::FrameUpdate {
                            frame_id,
                            width,
                            height,
                            cursor_x,
                            cursor_y,
                            cursor_visible,
                            tiles,
                        }) => {
                            bytes_in_sec += r_scratch.len() as u64;
                            frames_in_sec = frames_in_sec.saturating_add(1);

                            let mut resized = false;
                            let mut stats_updated = false;
                            if let Ok(mut guard) = r_fb.lock() {
                                if guard.width != width || guard.height != height {
                                    guard.width = width;
                                    guard.height = height;
                                    guard.pixels.clear();
                                    guard.pixels.resize(width as usize * height as usize, 0);
                                    guard.dirty = Some(DirtyBounds {
                                        min_x: 0,
                                        min_y: 0,
                                        max_x: width,
                                        max_y: height,
                                    });
                                    resized = true;
                                }
                                let SharedFrameBuffer {
                                    ref mut pixels,
                                    ref mut dirty,
                                    ..
                                } = *guard;
                                if let Some(tb) = decoder.decode_tiles(&tiles, pixels, width, height) {
                                    *dirty = Some(match *dirty {
                                        Some(mut cur) => {
                                            cur.merge(tb);
                                            cur
                                        }
                                        None => tb,
                                    });
                                }
                                guard.cursor_x = cursor_x;
                                guard.cursor_y = cursor_y;
                                guard.cursor_visible = cursor_visible;

                                if stats_timer.elapsed() >= Duration::from_secs(1) {
                                    guard.fps = frames_in_sec;
                                    guard.kbps = ((bytes_in_sec * 8) / 1000) as u32;
                                    frames_in_sec = 0;
                                    bytes_in_sec = 0;
                                    stats_timer = Instant::now();
                                    stats_updated = true;
                                }
                            }

                            let cursor_now = (cursor_x, cursor_y, cursor_visible);
                            let visual_changed = resized || !tiles.is_empty() || cursor_now != prev_cursor;
                            prev_cursor = cursor_now;

                            let is_occluded = r_occluded.load(Ordering::Relaxed);
                            if !is_occluded || last_ack_time.elapsed() >= OCCLUDED_ACK_INTERVAL {
                                r_pending_ack.store(0, Ordering::Relaxed);
                                let _ = ack_tx.try_send(ClientMsg::FrameAck { frame_id });
                                last_ack_time = Instant::now();
                            } else {
                                r_pending_ack.store(frame_id, Ordering::Relaxed);
                            }

                            if !is_occluded && (visual_changed || stats_updated) {
                                on_frame();
                            }
                        }
                        Ok(ServerMsg::ClipboardSet { format, data }) => {
                            if let Ok(mut guard) = r_fb.lock() {
                                guard.pending_clipboard = Some(ClipboardPayload { format, data });
                            }
                            on_frame();
                        }
                        Ok(ServerMsg::Hello { .. }) => {}
                        Err(e)
                            if e.kind() == io::ErrorKind::WouldBlock
                                || e.kind() == io::ErrorKind::TimedOut =>
                        {
                            if last_ack_time.elapsed() >= OCCLUDED_ACK_INTERVAL {
                                let fid = r_pending_ack.swap(0, Ordering::Relaxed);
                                if fid != 0 {
                                    let _ = ack_tx.try_send(ClientMsg::FrameAck { frame_id: fid });
                                    last_ack_time = Instant::now();
                                }
                            }
                            continue;
                        }
                        Err(e) => {
                            if let Ok(mut guard) = r_fb.lock() {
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
            tx,
            fb,
            reader_handle: Some(reader_handle),
            writer_handle: Some(writer_handle),
        })
    }

    pub fn set_occluded(&self, occluded: bool) {
        self.occluded.store(occluded, Ordering::Relaxed);
        if !occluded {
            let fid = self.pending_ack.swap(0, Ordering::Relaxed);
            if fid != 0 {
                let _ = self.tx.try_send(ClientMsg::FrameAck { frame_id: fid });
            }
        }
    }

    pub fn send_mouse_move(&self, x: u16, y: u16) {
        let _ = self.tx.try_send(ClientMsg::MouseMove { x, y });
    }

    pub fn send_mouse_button(&self, button: MouseBtn, pressed: bool) {
        let _ = self.tx.try_send(ClientMsg::MouseButton { button, pressed });
    }

    pub fn send_mouse_wheel(&self, delta_x: i16, delta_y: i16) {
        let _ = self.tx.try_send(ClientMsg::MouseWheel { delta_x, delta_y });
    }

    pub fn send_key(&self, vk: u16, pressed: bool) {
        let _ = self.tx.try_send(ClientMsg::KeyEvent { vk, pressed });
    }

    pub fn send_clipboard(&self, format: ClipboardFormat, data: Vec<u8>) {
        let _ = self.tx.try_send(ClientMsg::ClipboardSet { format, data });
    }
}

impl Drop for ViewerSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.reader_handle.take() {
            let _ = h.join();
        }
        if let Some(h) = self.writer_handle.take() {
            let _ = h.join();
        }
    }
}
