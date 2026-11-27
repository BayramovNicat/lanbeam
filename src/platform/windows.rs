use crate::platform::{CapturedFrame, InputInjector, Rect, ScreenCapturer};
use crate::protocol::MouseBtn;
use std::collections::HashSet;
use std::io;
use std::mem::{size_of, zeroed};
use windows::Win32::Foundation::{HMODULE, POINT, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter,
    IDXGIDevice, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, HDC, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MAPVK_VK_TO_VSC, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    MapVirtualKeyW, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, GetCursorInfo, GetSystemMetrics, SM_CXSCREEN, SM_CXVIRTUALSCREEN,
    SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};
use windows::core::Interface;

pub fn init_dpi_awareness() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

pub fn primary_screen_size() -> (u16, u16) {
    unsafe {
        let w = GetSystemMetrics(SM_CXSCREEN).max(640) as u16;
        let h = GetSystemMetrics(SM_CYSCREEN).max(480) as u16;
        (w, h)
    }
}

pub fn create_capturer() -> io::Result<Box<dyn ScreenCapturer>> {
    if let Ok(dxgi) = DxgiCapturer::new() {
        return Ok(Box::new(dxgi));
    }
    Ok(Box::new(GdiCapturer::new()))
}

pub struct DxgiCapturer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    staging: ID3D11Texture2D,
    width: u16,
    height: u16,
    bgra: Vec<u8>,
    raw_dirty: Vec<RECT>,
    dirty: Vec<Rect>,
    first_frame: bool,
}

impl DxgiCapturer {
    pub fn new() -> io::Result<Self> {
        unsafe {
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(win_err)?;

            let device = device.ok_or_else(|| io::Error::other("no D3D11 device"))?;
            let context = context.ok_or_else(|| io::Error::other("no D3D11 context"))?;
            let (duplication, staging, width, height) = init_duplication(&device)?;

            Ok(Self {
                device,
                context,
                duplication,
                staging,
                width,
                height,
                bgra: vec![0u8; width as usize * height as usize * 4],
                raw_dirty: vec![RECT::default(); 64],
                dirty: Vec::with_capacity(64),
                first_frame: true,
            })
        }
    }

    fn reinit(&mut self) -> io::Result<()> {
        unsafe {
            let (dup, staging, w, h) = init_duplication(&self.device)?;
            self.duplication = dup;
            self.staging = staging;
            if self.width != w || self.height != h {
                self.width = w;
                self.height = h;
                self.bgra.resize(w as usize * h as usize * 4, 0);
            }
            self.first_frame = true;
            Ok(())
        }
    }
}

unsafe fn init_duplication(
    device: &ID3D11Device,
) -> io::Result<(IDXGIOutputDuplication, ID3D11Texture2D, u16, u16)> {
    let dxgi_device: IDXGIDevice = device.cast().map_err(win_err)?;
    let adapter: IDXGIAdapter = unsafe { dxgi_device.GetAdapter().map_err(win_err)? };
    let output = unsafe { adapter.EnumOutputs(0).map_err(win_err)? };
    let output1: IDXGIOutput1 = output.cast().map_err(win_err)?;
    let duplication = unsafe { output1.DuplicateOutput(device).map_err(win_err)? };

    let desc = unsafe { duplication.GetDesc() };
    let width = desc.ModeDesc.Width as u16;
    let height = desc.ModeDesc.Height as u16;

    let tex_desc = D3D11_TEXTURE2D_DESC {
        Width: width as u32,
        Height: height as u32,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };

    let mut staging: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(&tex_desc, None, Some(&mut staging))
            .map_err(win_err)?;
    }
    let staging = staging.ok_or_else(|| io::Error::other("failed to create staging texture"))?;
    Ok((duplication, staging, width, height))
}

impl ScreenCapturer for DxgiCapturer {
    fn screen_size(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    fn acquire_frame(&mut self, timeout_ms: u32) -> io::Result<Option<CapturedFrame<'_>>> {
        unsafe {
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            let res = self
                .duplication
                .AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource);

            if let Err(err) = res {
                let code = err.code();
                if code == DXGI_ERROR_WAIT_TIMEOUT {
                    return Ok(None);
                }
                if code == DXGI_ERROR_ACCESS_LOST {
                    let _ = self.reinit();
                    return Ok(None);
                }
                return Err(win_err(err));
            }

            let Some(resource) = resource else {
                let _ = self.duplication.ReleaseFrame();
                return Ok(None);
            };

            let src_tex: ID3D11Texture2D = match resource.cast() {
                Ok(t) => t,
                Err(e) => {
                    let _ = self.duplication.ReleaseFrame();
                    return Err(win_err(e));
                }
            };

            self.dirty.clear();
            let mut copy_full = self.first_frame;
            if !copy_full && frame_info.TotalMetadataBufferSize > 0 {
                let needed_rects =
                    (frame_info.TotalMetadataBufferSize as usize) / size_of::<RECT>();
                if self.raw_dirty.len() < needed_rects {
                    self.raw_dirty.resize(needed_rects, RECT::default());
                }
                let mut required_bytes = 0u32;
                let buf_bytes = (self.raw_dirty.len() * size_of::<RECT>()) as u32;
                if self
                    .duplication
                    .GetFrameDirtyRects(buf_bytes, self.raw_dirty.as_mut_ptr(), &mut required_bytes)
                    .is_ok()
                {
                    let count = (required_bytes as usize) / size_of::<RECT>();
                    for r in &self.raw_dirty[..count] {
                        if r.right > r.left && r.bottom > r.top {
                            self.dirty.push(Rect {
                                left: r.left,
                                top: r.top,
                                right: r.right,
                                bottom: r.bottom,
                            });
                        }
                    }
                }
            }

            if self.dirty.is_empty() {
                if frame_info.AccumulatedFrames == 0 && !self.first_frame {
                    let _ = self.duplication.ReleaseFrame();
                    return Ok(None);
                }
                copy_full = true;
                self.dirty.push(Rect {
                    left: 0,
                    top: 0,
                    right: self.width as i32,
                    bottom: self.height as i32,
                });
            }

            if copy_full {
                self.context.CopyResource(&self.staging, &src_tex);
            } else {
                for r in &self.dirty {
                    let src_box = D3D11_BOX {
                        left: r.left.max(0) as u32,
                        top: r.top.max(0) as u32,
                        front: 0,
                        right: (r.right.min(self.width as i32)) as u32,
                        bottom: (r.bottom.min(self.height as i32)) as u32,
                        back: 1,
                    };
                    self.context.CopySubresourceRegion(
                        &self.staging,
                        0,
                        src_box.left,
                        src_box.top,
                        0,
                        &src_tex,
                        0,
                        Some(&src_box),
                    );
                }
            }

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            let map_res = self
                .context
                .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped));
            if let Err(e) = map_res {
                let _ = self.duplication.ReleaseFrame();
                return Err(win_err(e));
            }

            let dst_stride = self.width as usize * 4;
            let src_stride = mapped.RowPitch as usize;
            let src_ptr = mapped.pData as *const u8;

            if copy_full {
                for y in 0..self.height as usize {
                    let src_row = std::slice::from_raw_parts(src_ptr.add(y * src_stride), dst_stride);
                    let dst_row = &mut self.bgra[y * dst_stride..(y + 1) * dst_stride];
                    dst_row.copy_from_slice(src_row);
                }
            } else {
                for r in &self.dirty {
                    let x0 = (r.left.max(0) as usize).min(self.width as usize);
                    let x1 = (r.right.max(0) as usize).min(self.width as usize);
                    let y0 = (r.top.max(0) as usize).min(self.height as usize);
                    let y1 = (r.bottom.max(0) as usize).min(self.height as usize);
                    let byte_w = (x1 - x0) * 4;
                    if byte_w == 0 {
                        continue;
                    }
                    for y in y0..y1 {
                        let src_row = std::slice::from_raw_parts(
                            src_ptr.add(y * src_stride + x0 * 4),
                            byte_w,
                        );
                        let dst_off = y * dst_stride + x0 * 4;
                        self.bgra[dst_off..dst_off + byte_w].copy_from_slice(src_row);
                    }
                }
            }

            self.context.Unmap(&self.staging, 0);
            let _ = self.duplication.ReleaseFrame();
            self.first_frame = false;

            let (cursor_x, cursor_y, cursor_visible) = query_cursor(self.width, self.height);

            Ok(Some(CapturedFrame {
                width: self.width,
                height: self.height,
                stride_bytes: dst_stride,
                bgra: &self.bgra,
                dirty_rects: &self.dirty,
                cursor_x,
                cursor_y,
                cursor_visible,
            }))
        }
    }
}

pub struct GdiCapturer {
    width: u16,
    height: u16,
    bgra: Vec<u8>,
    dirty: Vec<Rect>,
}

impl GdiCapturer {
    pub fn new() -> Self {
        let (width, height) = primary_screen_size();
        Self {
            width,
            height,
            bgra: vec![0u8; width as usize * height as usize * 4],
            dirty: vec![Rect {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            }],
        }
    }
}

impl ScreenCapturer for GdiCapturer {
    fn screen_size(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    fn acquire_frame(&mut self, _timeout_ms: u32) -> io::Result<Option<CapturedFrame<'_>>> {
        unsafe {
            let (w, h) = primary_screen_size();
            if w != self.width || h != self.height {
                self.width = w;
                self.height = h;
                self.bgra.resize(w as usize * h as usize * 4, 0);
                self.dirty[0] = Rect {
                    left: 0,
                    top: 0,
                    right: w as i32,
                    bottom: h as i32,
                };
            }

            let screen_dc = GetDC(None);
            let mem_dc: HDC = CreateCompatibleDC(Some(screen_dc));
            let bmp = CreateCompatibleBitmap(screen_dc, w as i32, h as i32);
            let old = SelectObject(mem_dc, bmp.into());

            let _ = BitBlt(mem_dc, 0, 0, w as i32, h as i32, Some(screen_dc), 0, 0, SRCCOPY);

            let mut bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32), // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..zeroed()
                },
                ..zeroed()
            };

            GetDIBits(
                mem_dc,
                bmp,
                0,
                h as u32,
                Some(self.bgra.as_mut_ptr() as *mut _),
                &mut bmi,
                DIB_RGB_COLORS,
            );

            SelectObject(mem_dc, old);
            let _ = DeleteObject(bmp.into());
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);

            let (cursor_x, cursor_y, cursor_visible) = query_cursor(self.width, self.height);

            Ok(Some(CapturedFrame {
                width: self.width,
                height: self.height,
                stride_bytes: self.width as usize * 4,
                bgra: &self.bgra,
                dirty_rects: &self.dirty,
                cursor_x,
                cursor_y,
                cursor_visible,
            }))
        }
    }
}

fn query_cursor(width: u16, height: u16) -> (u16, u16, bool) {
    unsafe {
        let mut ci = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..zeroed()
        };
        if GetCursorInfo(&mut ci).is_ok() {
            let visible = (ci.flags.0 & CURSOR_SHOWING.0) != 0;
            let cx = ci.ptScreenPos.x.clamp(0, width.saturating_sub(1) as i32) as u16;
            let cy = ci.ptScreenPos.y.clamp(0, height.saturating_sub(1) as i32) as u16;
            return (cx, cy, visible);
        }
    }
    (0, 0, false)
}

pub struct WindowsInputInjector {
    held_vks: HashSet<u16>,
    held_btns: u8,
}

impl WindowsInputInjector {
    pub fn new() -> Self {
        Self {
            held_vks: HashSet::new(),
            held_btns: 0,
        }
    }
}

impl InputInjector for WindowsInputInjector {
    fn move_mouse(&mut self, x: u16, y: u16, screen_w: u16, screen_h: u16) {
        unsafe {
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);

            let abs_x = if screen_w > 1 {
                ((x as i64 - vx as i64) * 65535) / vw as i64
            } else {
                0
            };
            let abs_y = if screen_h > 1 {
                ((y as i64 - vy as i64) * 65535) / vh as i64
            } else {
                0
            };

            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: abs_x.clamp(0, 65535) as i32,
                        dy: abs_y.clamp(0, 65535) as i32,
                        mouseData: 0,
                        dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            SendInput(&[input], size_of::<INPUT>() as i32);
        }
    }

    fn mouse_button(&mut self, button: MouseBtn, pressed: bool) {
        let bit = 1u8 << (button as u8);
        if pressed {
            self.held_btns |= bit;
        } else {
            self.held_btns &= !bit;
        }

        let (flags, data) = match (button, pressed) {
            (MouseBtn::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
            (MouseBtn::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
            (MouseBtn::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (MouseBtn::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
            (MouseBtn::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (MouseBtn::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
            (MouseBtn::Back, true) => (MOUSEEVENTF_XDOWN, 1),
            (MouseBtn::Back, false) => (MOUSEEVENTF_XUP, 1),
            (MouseBtn::Forward, true) => (MOUSEEVENTF_XDOWN, 2),
            (MouseBtn::Forward, false) => (MOUSEEVENTF_XUP, 2),
        };

        unsafe {
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: data,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            SendInput(&[input], size_of::<INPUT>() as i32);
        }
    }

    fn mouse_wheel(&mut self, delta_x: i16, delta_y: i16) {
        unsafe {
            if delta_y != 0 {
                let input = INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx: 0,
                            dy: 0,
                            mouseData: delta_y as i32 as u32,
                            dwFlags: MOUSEEVENTF_WHEEL,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                };
                SendInput(&[input], size_of::<INPUT>() as i32);
            }
            if delta_x != 0 {
                let input = INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx: 0,
                            dy: 0,
                            mouseData: delta_x as i32 as u32,
                            dwFlags: MOUSEEVENTF_HWHEEL,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                };
                SendInput(&[input], size_of::<INPUT>() as i32);
            }
        }
    }

    fn key_event(&mut self, vk: u16, pressed: bool) {
        if pressed {
            self.held_vks.insert(vk);
        } else {
            self.held_vks.remove(&vk);
        }
        send_vk(vk, pressed);
    }

    fn release_all(&mut self) {
        let vks: Vec<u16> = self.held_vks.drain().collect();
        for vk in vks {
            send_vk(vk, false);
        }
        let btns = self.held_btns;
        self.held_btns = 0;
        for (i, btn) in [
            MouseBtn::Left,
            MouseBtn::Right,
            MouseBtn::Middle,
            MouseBtn::Back,
            MouseBtn::Forward,
        ]
        .into_iter()
        .enumerate()
        {
            if (btns & (1 << i)) != 0 {
                self.mouse_button(btn, false);
            }
        }
    }
}

fn send_vk(vk: u16, pressed: bool) {
    unsafe {
        let scan = MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) as u16;
        let mut flags = if pressed {
            Default::default()
        } else {
            KEYEVENTF_KEYUP
        };
        if scan != 0 {
            flags |= KEYEVENTF_SCANCODE;
        }
        if is_extended_vk(vk) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    wScan: scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        SendInput(&[input], size_of::<INPUT>() as i32);
    }
}

fn is_extended_vk(vk: u16) -> bool {
    matches!(
        vk,
        0x21..=0x28 // PageUp..Down
            | 0x2C..=0x2E // PrintScreen, Insert, Delete
            | 0x5B..=0x5C // LWin, RWin
            | 0x6F // NumpadDivide
            | 0x90 // NumLock
            | 0xA3 // RControl
            | 0xA5 // RMenu
    )
}

fn win_err(e: windows::core::Error) -> io::Error {
    io::Error::other(e.to_string())
}
