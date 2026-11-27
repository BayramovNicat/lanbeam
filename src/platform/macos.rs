use crate::platform::{ClipboardPayload, RemoteShortcut};
use crate::protocol::{
    ClipboardFormat, MAX_CLIPBOARD_BYTES, decode_clipboard_image, encode_clipboard_image,
};
use block2::RcBlock;
use objc2::AnyThread;
use objc2_app_kit::{
    NSBitmapFormat, NSBitmapImageFileType, NSBitmapImageRep, NSCalibratedRGBColorSpace, NSEvent,
    NSEventMask, NSEventModifierFlags, NSPasteboard, NSPasteboardTypePNG, NSPasteboardTypeString,
    NSPasteboardTypeTIFF,
};
use objc2_foundation::{NSDictionary, NSString};
use std::cell::Cell;
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

pub fn clipboard_change_count() -> u64 {
    let pb = NSPasteboard::generalPasteboard();
    pb.changeCount() as u64
}

pub fn read_clipboard() -> Option<ClipboardPayload> {
    let pb = NSPasteboard::generalPasteboard();

    // Check image formats first (copied screenshots/images sometimes also attach a filename string).
    let img_data = unsafe {
        pb.dataForType(NSPasteboardTypePNG)
            .or_else(|| pb.dataForType(NSPasteboardTypeTIFF))
    };
    if let Some(data) = img_data
        && let Some(rep) = NSBitmapImageRep::imageRepWithData(&data)
        && let Some(payload) = bitmap_rep_to_payload(&rep)
    {
        return Some(payload);
    }

    // Fallback to plain UTF-8 text.
    let text = unsafe { pb.stringForType(NSPasteboardTypeString) }?.to_string();
    let bytes = text.into_bytes();
    if bytes.is_empty() || bytes.len() > MAX_CLIPBOARD_BYTES {
        return None;
    }
    Some(ClipboardPayload {
        format: ClipboardFormat::Text,
        data: bytes,
    })
}

fn bitmap_rep_to_payload(rep: &NSBitmapImageRep) -> Option<ClipboardPayload> {
    let w = rep.pixelsWide();
    let h = rep.pixelsHigh();
    if w <= 0 || h <= 0 || w > 8192 || h > 8192 {
        return None;
    }
    let w_usize = w as usize;
    let h_usize = h as usize;
    let spp = rep.samplesPerPixel();
    let bpp = rep.bitsPerPixel();
    let bpr = rep.bytesPerRow() as usize;
    let fmt = rep.bitmapFormat();
    let ptr = rep.bitmapData();

    // Fast path for standard 8-bit interleaved RGB/RGBA/ARGB/BGR/BGRA bitmap reps.
    if !ptr.is_null()
        && !rep.isPlanar()
        && (spp == 3 || spp == 4)
        && (bpp == 24 || bpp == 32)
        && bpr >= w_usize * (bpp as usize / 8)
    {
        let alpha_first = fmt.contains(NSBitmapFormat::AlphaFirst);
        let bytes_per_px = (bpp / 8) as usize;
        let src = unsafe { std::slice::from_raw_parts(ptr, bpr * h_usize) };
        let mut bgra = vec![0u8; w_usize * h_usize * 4];
        for y in 0..h_usize {
            let src_row = &src[y * bpr..y * bpr + w_usize * bytes_per_px];
            let dst_row = &mut bgra[y * w_usize * 4..(y + 1) * w_usize * 4];
            for x in 0..w_usize {
                let s = &src_row[x * bytes_per_px..];
                let d = &mut dst_row[x * 4..x * 4 + 4];
                if bytes_per_px == 3 {
                    // RGB -> BGRA
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = 255;
                } else if alpha_first {
                    // ARGB -> BGRA
                    d[0] = s[3];
                    d[1] = s[2];
                    d[2] = s[1];
                    d[3] = s[0];
                } else {
                    // RGBA -> BGRA
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = s[3];
                }
            }
        }
        return encode_clipboard_image(w as u32, h as u32, &bgra).map(|data| ClipboardPayload {
            format: ClipboardFormat::ImageBgraLz4,
            data,
        });
    }

    None
}

pub fn write_clipboard(payload: &ClipboardPayload) -> bool {
    let pb = NSPasteboard::generalPasteboard();
    match payload.format {
        ClipboardFormat::Text => {
            let Ok(text) = std::str::from_utf8(&payload.data) else {
                return false;
            };
            pb.clearContents();
            let ns_str = NSString::from_str(text);
            unsafe { pb.setString_forType(&ns_str, NSPasteboardTypeString) }
        }
        ClipboardFormat::ImageBgraLz4 => {
            let Some((w, h, bgra)) = decode_clipboard_image(&payload.data) else {
                return false;
            };
            let w_usize = w as usize;
            let h_usize = h as usize;
            let rep = unsafe {
                NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
                    NSBitmapImageRep::alloc(),
                    ptr::null_mut(),
                    w as isize,
                    h as isize,
                    8,
                    4,
                    true,
                    false,
                    NSCalibratedRGBColorSpace,
                    (w_usize * 4) as isize,
                    32,
                )
            };
            let Some(rep) = rep else {
                return false;
            };
            let dst_ptr = rep.bitmapData();
            if dst_ptr.is_null() {
                return false;
            }
            let dst = unsafe { std::slice::from_raw_parts_mut(dst_ptr, w_usize * h_usize * 4) };
            // BGRA -> RGBA
            for (s, d) in bgra.as_chunks::<4>().0.iter().zip(dst.as_chunks_mut::<4>().0.iter_mut()) {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = s[3];
            }
            let props = NSDictionary::new();
            let png = unsafe {
                rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &props)
            };
            let Some(png) = png else {
                return false;
            };
            pb.clearContents();
            unsafe { pb.setData_forType(Some(&png), NSPasteboardTypePNG) }
        }
    }
}

// ---------------------------------------------------------------------------
// Global macOS shortcut interceptor (CGEventTap) for Cmd+Shift+4 / Cmd+Shift+3
// Active ONLY while the LanBeam viewer window is connected and focused.
// Gracefully no-ops if macOS Accessibility permission has not been granted.
// ---------------------------------------------------------------------------

type CFMachPortRef = *mut c_void;
type CFRunLoopSourceRef = *mut c_void;
type CFRunLoopRef = *mut c_void;
type CFStringRef = *const c_void;
type CGEventTapProxy = *mut c_void;
type CGEventRef = *mut c_void;

type CGEventTapCallBack = extern "C" fn(
    proxy: CGEventTapProxy,
    event_type: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef;

const K_CG_SESSION_EVENT_TAP: u32 = 1;
const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
const K_CG_EVENT_TAP_OPTION_DEFAULT: u32 = 0;
const K_CG_EVENT_KEY_DOWN: u32 = 10;
const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;
const K_CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;

const FLAG_SHIFT: u64 = 0x0002_0000;
const FLAG_CONTROL: u64 = 0x0004_0000;
const FLAG_ALTERNATE: u64 = 0x0008_0000;
const FLAG_COMMAND: u64 = 0x0010_0000;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: CGEventTapCallBack,
        user_info: *mut c_void,
    ) -> CFMachPortRef;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
    fn CGEventGetFlags(event: CGEventRef) -> u64;
    fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopCommonModes: CFStringRef;
    fn CFMachPortCreateRunLoopSource(
        allocator: *const c_void,
        port: CFMachPortRef,
        order: isize,
    ) -> CFRunLoopSourceRef;
    fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    fn CFRunLoopRun();
    fn CFRelease(cf: *const c_void);
}

struct TapContext {
    active: Arc<AtomicBool>,
    tap_port: CFMachPortRef,
    on_shortcut: Box<dyn Fn(RemoteShortcut) + Send>,
}

extern "C" fn event_tap_callback(
    _proxy: CGEventTapProxy,
    event_type: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef {
    if user_info.is_null() {
        return event;
    }
    let ctx = unsafe { &*(user_info as *const TapContext) };

    if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT
        || event_type == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT
    {
        if !ctx.tap_port.is_null() {
            unsafe { CGEventTapEnable(ctx.tap_port, true) };
        }
        return event;
    }

    if event_type == K_CG_EVENT_KEY_DOWN && ctx.active.load(Ordering::Relaxed) {
        let flags = unsafe { CGEventGetFlags(event) };
        let has_cmd = (flags & FLAG_COMMAND) != 0;
        let has_shift = (flags & FLAG_SHIFT) != 0;
        let has_ctrl = (flags & FLAG_CONTROL) != 0;
        let has_alt = (flags & FLAG_ALTERNATE) != 0;

        if has_cmd && has_shift && !has_ctrl && !has_alt {
            let keycode = unsafe { CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) };
            match keycode {
                21 => {
                    // Cmd+Shift+4 -> Windows Snipping Tool (Win+Shift+S)
                    (ctx.on_shortcut)(RemoteShortcut::WinSnip);
                    return ptr::null_mut();
                }
                20 => {
                    // Cmd+Shift+3 -> Windows PrintScreen
                    (ctx.on_shortcut)(RemoteShortcut::PrintScreen);
                    return ptr::null_mut();
                }
                _ => {}
            }
        }
    }

    event
}

pub fn start_shortcut_tap<F>(active: Arc<AtomicBool>, on_shortcut: F)
where
    F: Fn(RemoteShortcut) + Send + 'static,
{
    let _ = thread::Builder::new()
        .name("macos-shortcut-tap".into())
        .spawn(move || {
            let ctx = Box::new(TapContext {
                active,
                tap_port: ptr::null_mut(),
                on_shortcut: Box::new(on_shortcut),
            });
            let ctx_ptr = Box::into_raw(ctx);
            let mask = 1u64 << K_CG_EVENT_KEY_DOWN;
            let tap = unsafe {
                CGEventTapCreate(
                    K_CG_SESSION_EVENT_TAP,
                    K_CG_HEAD_INSERT_EVENT_TAP,
                    K_CG_EVENT_TAP_OPTION_DEFAULT,
                    mask,
                    event_tap_callback,
                    ctx_ptr as *mut c_void,
                )
            };
            if tap.is_null() {
                // Accessibility permission not granted; clean up and fall back gracefully.
                unsafe {
                    drop(Box::from_raw(ctx_ptr));
                }
                return;
            }
            unsafe {
                (*ctx_ptr).tap_port = tap;
                let source = CFMachPortCreateRunLoopSource(ptr::null(), tap, 0);
                if !source.is_null() {
                    let rl = CFRunLoopGetCurrent();
                    CFRunLoopAddSource(rl, source, kCFRunLoopCommonModes);
                    CGEventTapEnable(tap, true);
                    CFRunLoopRun();
                    CFRelease(source);
                }
                CFRelease(tap);
                drop(Box::from_raw(ctx_ptr));
            }
        });
}

/// Installs a zero-permission local AppKit event monitor for Caps Lock (`flagsChanged`).
/// `winit` drops CapsLock on macOS because `flagsChanged` for keyCode 0x39 doesn't map
/// to a standard modifier in `winit`'s `key_to_modifier`. Must be called on the main thread.
pub fn install_caps_lock_monitor<F>(active: Arc<AtomicBool>, on_shortcut: F)
where
    F: Fn(RemoteShortcut) + 'static,
{
    let initial_caps = NSEvent::modifierFlags_class().contains(NSEventModifierFlags::CapsLock);
    let last_caps = Cell::new(initial_caps);
    let block = RcBlock::new(move |event_ptr: NonNull<NSEvent>| -> *mut NSEvent {
        let event = unsafe { event_ptr.as_ref() };
        let caps_now = event.modifierFlags().contains(NSEventModifierFlags::CapsLock);
        let prev = last_caps.replace(caps_now);
        if caps_now != prev && active.load(Ordering::Relaxed) {
            on_shortcut(RemoteShortcut::CapsLockToggle);
        }
        event_ptr.as_ptr()
    });
    if let Some(monitor) =
        unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::FlagsChanged, &block) }
    {
        std::mem::forget(monitor);
    }
}
