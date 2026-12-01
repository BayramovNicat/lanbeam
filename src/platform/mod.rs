#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "windows")]
pub mod windows_h264;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(not(target_os = "windows"))]
pub mod other;

use crate::protocol::{ClipboardFormat, MouseBtn, MoveRect};
use std::io;
use std::net::{Ipv4Addr, TcpStream, UdpSocket};
use winit::keyboard::KeyCode;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardPayload {
    pub format: ClipboardFormat,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteShortcut {
    /// Windows Snipping Tool (Win+Shift+S), mapped from macOS Cmd+Shift+4
    WinSnip,
    /// Windows PrintScreen, mapped from macOS Cmd+Shift+3
    PrintScreen,
    /// Windows Caps Lock toggle (VK_CAPITAL), since winit drops CapsLock flagsChanged on macOS
    CapsLockToggle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

pub struct CapturedFrame<'a> {
    pub width: u16,
    pub height: u16,
    pub stride_bytes: usize,
    pub bgra: &'a [u8],
    pub move_rects: &'a [MoveRect],
    pub dirty_rects: &'a [Rect],
}

pub fn tune_tcp_stream(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
}

pub struct HighResTimerGuard;

impl HighResTimerGuard {
    pub fn new() -> Self {
        #[cfg(target_os = "windows")]
        unsafe {
            let _ = ::windows::Win32::Media::timeBeginPeriod(1);
        }
        Self
    }
}

impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        unsafe {
            let _ = ::windows::Win32::Media::timeEndPeriod(1);
        }
    }
}

pub trait ScreenCapturer: Send {
    fn screen_size(&self) -> (u16, u16);
    fn acquire_frame(&mut self, timeout_ms: u32) -> io::Result<Option<CapturedFrame<'_>>>;
    /// Returns the most recently captured full BGRA frame without waiting for new
    /// damage, used when settling back from H.264 video to lossless tiles.
    fn last_frame(&self) -> Option<CapturedFrame<'_>> {
        None
    }
}

pub struct EncodedH264Frame<'a> {
    pub data: &'a [u8],
    pub is_keyframe: bool,
}

pub trait H264Encoder: Send {
    fn encode_bgra(
        &mut self,
        bgra: &[u8],
        stride_bytes: usize,
        force_keyframe: bool,
    ) -> io::Result<Option<EncodedH264Frame<'_>>>;
}

pub trait InputInjector: Send {
    fn move_mouse(&mut self, x: u16, y: u16, screen_w: u16, screen_h: u16);
    fn mouse_button(&mut self, button: MouseBtn, pressed: bool);
    fn mouse_wheel(&mut self, delta_x: i16, delta_y: i16);
    fn key_event(&mut self, vk: u16, pressed: bool);
    fn release_all(&mut self);
}

pub fn init_process() {
    #[cfg(target_os = "windows")]
    windows::init_dpi_awareness();
}

pub fn clipboard_change_count() -> u64 {
    #[cfg(target_os = "windows")]
    {
        windows::clipboard_change_count()
    }
    #[cfg(target_os = "macos")]
    {
        macos::clipboard_change_count()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        0
    }
}

pub fn read_clipboard() -> Option<ClipboardPayload> {
    #[cfg(target_os = "windows")]
    {
        windows::read_clipboard()
    }
    #[cfg(target_os = "macos")]
    {
        macos::read_clipboard()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        None
    }
}

pub fn write_clipboard(payload: &ClipboardPayload) -> bool {
    #[cfg(target_os = "windows")]
    {
        windows::write_clipboard(payload)
    }
    #[cfg(target_os = "macos")]
    {
        macos::write_clipboard(payload)
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = payload;
        false
    }
}

#[cfg(target_os = "macos")]
pub fn start_shortcut_tap<F>(active: std::sync::Arc<std::sync::atomic::AtomicBool>, on_shortcut: F)
where
    F: Fn(RemoteShortcut) + Send + 'static,
{
    macos::start_shortcut_tap(active, on_shortcut);
}

#[cfg(target_os = "macos")]
pub fn install_caps_lock_monitor<F>(
    active: std::sync::Arc<std::sync::atomic::AtomicBool>,
    on_shortcut: F,
) where
    F: Fn(RemoteShortcut) + 'static,
{
    macos::install_caps_lock_monitor(active, on_shortcut);
}

pub fn can_share_screen(demo_share: bool) -> bool {
    if cfg!(target_os = "windows") {
        true
    } else {
        demo_share
    }
}

pub fn create_capturer(demo_share: bool) -> io::Result<Box<dyn ScreenCapturer>> {
    #[cfg(target_os = "windows")]
    {
        let _ = demo_share;
        windows::create_capturer()
    }
    #[cfg(not(target_os = "windows"))]
    {
        if demo_share {
            Ok(Box::new(other::DemoCapturer::new()))
        } else {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "screen sharing is only supported on Windows (or with --demo-share)",
            ))
        }
    }
}

pub fn create_injector(demo_share: bool) -> Box<dyn InputInjector> {
    #[cfg(target_os = "windows")]
    {
        let _ = demo_share;
        Box::new(windows::WindowsInputInjector::new())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = demo_share;
        Box::new(other::NoopInputInjector)
    }
}

pub fn create_h264_encoder(width: u16, height: u16) -> Option<Box<dyn H264Encoder>> {
    #[cfg(target_os = "windows")]
    {
        match windows_h264::MfH264Encoder::new(width, height) {
            Ok(enc) => Some(Box::new(enc)),
            Err(err) => {
                eprintln!("[lanbeam-host] H.264 encoder unavailable, falling back to tiles: {err}");
                None
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (width, height);
        None
    }
}

pub fn primary_screen_size() -> (u16, u16) {
    #[cfg(target_os = "windows")]
    {
        windows::primary_screen_size()
    }
    #[cfg(not(target_os = "windows"))]
    {
        (1280, 720)
    }
}

pub fn local_hostname() -> String {
    if let Ok(name) = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")) {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    #[cfg(unix)]
    {
        if let Ok(out) = std::process::Command::new("hostname").arg("-s").output()
            && out.status.success()
        {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                return s;
            }
        }
    }
    "LanBeam-Node".to_string()
}

pub fn local_ipv4() -> Ipv4Addr {
    if let Ok(sock) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        && sock.connect("8.8.8.8:80").is_ok()
        && let Ok(std::net::SocketAddr::V4(addr)) = sock.local_addr()
    {
        return *addr.ip();
    }
    Ipv4Addr::LOCALHOST
}

pub fn keycode_to_vk(code: KeyCode, map_cmd_to_ctrl: bool) -> Option<u16> {
    let vk: u16 = match code {
        KeyCode::KeyA => 0x41,
        KeyCode::KeyB => 0x42,
        KeyCode::KeyC => 0x43,
        KeyCode::KeyD => 0x44,
        KeyCode::KeyE => 0x45,
        KeyCode::KeyF => 0x46,
        KeyCode::KeyG => 0x47,
        KeyCode::KeyH => 0x48,
        KeyCode::KeyI => 0x49,
        KeyCode::KeyJ => 0x4A,
        KeyCode::KeyK => 0x4B,
        KeyCode::KeyL => 0x4C,
        KeyCode::KeyM => 0x4D,
        KeyCode::KeyN => 0x4E,
        KeyCode::KeyO => 0x4F,
        KeyCode::KeyP => 0x50,
        KeyCode::KeyQ => 0x51,
        KeyCode::KeyR => 0x52,
        KeyCode::KeyS => 0x53,
        KeyCode::KeyT => 0x54,
        KeyCode::KeyU => 0x55,
        KeyCode::KeyV => 0x56,
        KeyCode::KeyW => 0x57,
        KeyCode::KeyX => 0x58,
        KeyCode::KeyY => 0x59,
        KeyCode::KeyZ => 0x5A,
        KeyCode::Digit0 => 0x30,
        KeyCode::Digit1 => 0x31,
        KeyCode::Digit2 => 0x32,
        KeyCode::Digit3 => 0x33,
        KeyCode::Digit4 => 0x34,
        KeyCode::Digit5 => 0x35,
        KeyCode::Digit6 => 0x36,
        KeyCode::Digit7 => 0x37,
        KeyCode::Digit8 => 0x38,
        KeyCode::Digit9 => 0x39,
        KeyCode::F1 => 0x70,
        KeyCode::F2 => 0x71,
        KeyCode::F3 => 0x72,
        KeyCode::F4 => 0x73,
        KeyCode::F5 => 0x74,
        KeyCode::F6 => 0x75,
        KeyCode::F7 => 0x76,
        KeyCode::F8 => 0x77,
        KeyCode::F9 => 0x78,
        KeyCode::F10 => 0x79,
        KeyCode::F11 => 0x7A,
        KeyCode::F12 => 0x7B,
        KeyCode::Backspace => 0x08,
        KeyCode::Tab => 0x09,
        KeyCode::Enter | KeyCode::NumpadEnter => 0x0D,
        KeyCode::Escape => 0x1B,
        KeyCode::Space => 0x20,
        KeyCode::PageUp => 0x21,
        KeyCode::PageDown => 0x22,
        KeyCode::End => 0x23,
        KeyCode::Home => 0x24,
        KeyCode::ArrowLeft => 0x25,
        KeyCode::ArrowUp => 0x26,
        KeyCode::ArrowRight => 0x27,
        KeyCode::ArrowDown => 0x28,
        KeyCode::Insert => 0x2D,
        KeyCode::Delete => 0x2E,
        KeyCode::ShiftLeft => 0xA0,
        KeyCode::ShiftRight => 0xA1,
        KeyCode::ControlLeft => 0xA2,
        KeyCode::ControlRight => 0xA3,
        KeyCode::AltLeft => 0xA4,
        KeyCode::AltRight => 0xA5,
        KeyCode::SuperLeft => {
            if map_cmd_to_ctrl {
                0xA2
            } else {
                0x5B
            }
        }
        KeyCode::SuperRight => {
            if map_cmd_to_ctrl {
                0xA3
            } else {
                0x5C
            }
        }
        KeyCode::CapsLock => 0x14,
        KeyCode::NumLock => 0x90,
        KeyCode::ScrollLock => 0x91,
        KeyCode::PrintScreen => 0x2C,
        KeyCode::Pause => 0x13,
        KeyCode::Semicolon => 0xBA,
        KeyCode::Equal => 0xBB,
        KeyCode::Comma => 0xBC,
        KeyCode::Minus => 0xBD,
        KeyCode::Period => 0xBE,
        KeyCode::Slash => 0xBF,
        KeyCode::Backquote => 0xC0,
        KeyCode::BracketLeft => 0xDB,
        KeyCode::Backslash => 0xDC,
        KeyCode::BracketRight => 0xDD,
        KeyCode::Quote => 0xDE,
        KeyCode::Numpad0 => 0x60,
        KeyCode::Numpad1 => 0x61,
        KeyCode::Numpad2 => 0x62,
        KeyCode::Numpad3 => 0x63,
        KeyCode::Numpad4 => 0x64,
        KeyCode::Numpad5 => 0x65,
        KeyCode::Numpad6 => 0x66,
        KeyCode::Numpad7 => 0x67,
        KeyCode::Numpad8 => 0x68,
        KeyCode::Numpad9 => 0x69,
        KeyCode::NumpadMultiply => 0x6A,
        KeyCode::NumpadAdd => 0x6B,
        KeyCode::NumpadSubtract => 0x6D,
        KeyCode::NumpadDecimal => 0x6E,
        KeyCode::NumpadDivide => 0x6F,
        _ => return None,
    };
    Some(vk)
}
