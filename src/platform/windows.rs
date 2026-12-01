use crate::codec::apply_move_rects_bgra;
use crate::platform::{CapturedFrame, ClipboardPayload, InputInjector, Rect, ScreenCapturer};
use crate::protocol::{
    ClipboardFormat, MAX_CLIPBOARD_BYTES, MouseBtn, MoveRect, decode_clipboard_image,
    encode_clipboard_image,
};
use std::collections::HashSet;
use std::io;
use std::mem::{size_of, zeroed};
use windows::Win32::Foundation::{HANDLE, HGLOBAL, HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    DXGI_OUTDUPL_MOVE_RECT, IDXGIAdapter, IDXGIDevice, IDXGIOutput1, IDXGIOutputDuplication,
    IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{
    BI_BITFIELDS, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleBitmap,
    CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, HDC, ReleaseDC,
    SRCCOPY, SelectObject,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, MapVirtualKeyW, SendInput,
    VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, GetSystemMetrics, HWND_MESSAGE, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WINDOW_EX_STYLE, WINDOW_STYLE,
};
use windows::core::{Interface, w};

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
    raw_moves: Vec<DXGI_OUTDUPL_MOVE_RECT>,
    moves: Vec<MoveRect>,
    raw_dirty: Vec<RECT>,
    dirty: Vec<Rect>,
    first_frame: bool,
    blank_skips: u8,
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
                raw_moves: vec![DXGI_OUTDUPL_MOVE_RECT::default(); 64],
                moves: Vec::with_capacity(64),
                raw_dirty: vec![RECT::default(); 64],
                dirty: Vec::with_capacity(64),
                first_frame: true,
                blank_skips: 0,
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
            self.blank_skips = 0;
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

            if self.first_frame && frame_info.LastPresentTime == 0 && self.blank_skips < 3 {
                self.blank_skips += 1;
                let _ = self.duplication.ReleaseFrame();
                return Ok(None);
            }

            let src_tex: ID3D11Texture2D = match resource.cast() {
                Ok(t) => t,
                Err(e) => {
                    let _ = self.duplication.ReleaseFrame();
                    return Err(win_err(e));
                }
            };

            self.dirty.clear();
            self.moves.clear();
            let mut copy_full = self.first_frame;
            if !copy_full && frame_info.TotalMetadataBufferSize > 0 {
                let needed_moves = (frame_info.TotalMetadataBufferSize as usize)
                    / size_of::<DXGI_OUTDUPL_MOVE_RECT>();
                if self.raw_moves.len() < needed_moves {
                    self.raw_moves
                        .resize(needed_moves, DXGI_OUTDUPL_MOVE_RECT::default());
                }
                let mut move_bytes = 0u32;
                let move_buf_bytes =
                    (self.raw_moves.len() * size_of::<DXGI_OUTDUPL_MOVE_RECT>()) as u32;
                let move_ok = self
                    .duplication
                    .GetFrameMoveRects(move_buf_bytes, self.raw_moves.as_mut_ptr(), &mut move_bytes)
                    .is_ok();

                if move_ok {
                    let count = (move_bytes as usize) / size_of::<DXGI_OUTDUPL_MOVE_RECT>();
                    let sw = self.width as i32;
                    let sh = self.height as i32;
                    for m in &self.raw_moves[..count] {
                        let mw = m.DestinationRect.right - m.DestinationRect.left;
                        let mh = m.DestinationRect.bottom - m.DestinationRect.top;
                        let sx = m.SourcePoint.x;
                        let sy = m.SourcePoint.y;
                        let dx = m.DestinationRect.left;
                        let dy = m.DestinationRect.top;
                        if mw > 0
                            && mh > 0
                            && sx >= 0
                            && sy >= 0
                            && dx >= 0
                            && dy >= 0
                            && sx + mw <= sw
                            && sy + mh <= sh
                            && dx + mw <= sw
                            && dy + mh <= sh
                        {
                            self.moves.push(MoveRect {
                                src_x: sx as u16,
                                src_y: sy as u16,
                                dst_x: dx as u16,
                                dst_y: dy as u16,
                                width: mw as u16,
                                height: mh as u16,
                            });
                        }
                    }
                }

                let needed_rects =
                    (frame_info.TotalMetadataBufferSize as usize) / size_of::<RECT>();
                if self.raw_dirty.len() < needed_rects {
                    self.raw_dirty.resize(needed_rects, RECT::default());
                }
                let mut required_bytes = 0u32;
                let buf_bytes = (self.raw_dirty.len() * size_of::<RECT>()) as u32;
                let dirty_ok = self
                    .duplication
                    .GetFrameDirtyRects(buf_bytes, self.raw_dirty.as_mut_ptr(), &mut required_bytes)
                    .is_ok();
                if dirty_ok {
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
                if !move_ok || !dirty_ok {
                    copy_full = true;
                    self.moves.clear();
                    self.dirty.clear();
                }
            }

            if !copy_full && self.dirty.is_empty() && self.moves.is_empty() {
                if frame_info.AccumulatedFrames == 0 && !self.first_frame {
                    let _ = self.duplication.ReleaseFrame();
                    return Ok(None);
                }
                copy_full = true;
            }
            if copy_full {
                self.moves.clear();
                self.dirty.clear();
                self.dirty.push(Rect {
                    left: 0,
                    top: 0,
                    right: self.width as i32,
                    bottom: self.height as i32,
                });
            }

            let dst_stride = self.width as usize * 4;
            if copy_full || !self.dirty.is_empty() {
                if copy_full {
                    self.context.CopyResource(&self.staging, &src_tex);
                } else {
                    for r in &self.dirty {
                        let left = r.left.max(0) as u32;
                        let top = r.top.max(0) as u32;
                        let right = r.right.min(self.width as i32).max(0) as u32;
                        let bottom = r.bottom.min(self.height as i32).max(0) as u32;
                        if right <= left || bottom <= top {
                            continue;
                        }
                        let src_box = D3D11_BOX {
                            left,
                            top,
                            front: 0,
                            right,
                            bottom,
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
                // GPU copy to staging completed during Map(); release desktop frame before CPU readback.
                let _ = self.duplication.ReleaseFrame();
                if let Err(e) = map_res {
                    return Err(win_err(e));
                }

                if !copy_full && !self.moves.is_empty() {
                    apply_move_rects_bgra(
                        &mut self.bgra,
                        dst_stride,
                        self.width,
                        self.height,
                        &self.moves,
                    );
                }

                let src_stride = mapped.RowPitch as usize;
                let src_ptr = mapped.pData as *const u8;

                if copy_full {
                    for y in 0..self.height as usize {
                        let src_row =
                            std::slice::from_raw_parts(src_ptr.add(y * src_stride), dst_stride);
                        let dst_row = &mut self.bgra[y * dst_stride..(y + 1) * dst_stride];
                        dst_row.copy_from_slice(src_row);
                    }
                } else {
                    for r in &self.dirty {
                        let x0 = (r.left.max(0) as usize).min(self.width as usize);
                        let x1 = (r.right.max(0) as usize).min(self.width as usize);
                        let y0 = (r.top.max(0) as usize).min(self.height as usize);
                        let y1 = (r.bottom.max(0) as usize).min(self.height as usize);
                        let byte_w = x1.saturating_sub(x0) * 4;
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
            } else {
                let _ = self.duplication.ReleaseFrame();
                if !self.moves.is_empty() {
                    apply_move_rects_bgra(
                        &mut self.bgra,
                        dst_stride,
                        self.width,
                        self.height,
                        &self.moves,
                    );
                }
            }

            self.first_frame = false;
            self.blank_skips = 0;

            Ok(Some(CapturedFrame {
                width: self.width,
                height: self.height,
                stride_bytes: dst_stride,
                bgra: &self.bgra,
                move_rects: &self.moves,
                dirty_rects: &self.dirty,
            }))
        }
    }

    fn last_frame(&self) -> Option<CapturedFrame<'_>> {
        if self.first_frame || self.bgra.is_empty() {
            return None;
        }
        Some(CapturedFrame {
            width: self.width,
            height: self.height,
            stride_bytes: self.width as usize * 4,
            bgra: &self.bgra,
            move_rects: &[],
            dirty_rects: &[],
        })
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

            Ok(Some(CapturedFrame {
                width: self.width,
                height: self.height,
                stride_bytes: self.width as usize * 4,
                bgra: &self.bgra,
                move_rects: &[],
                dirty_rects: &self.dirty,
            }))
        }
    }

    fn last_frame(&self) -> Option<CapturedFrame<'_>> {
        if self.bgra.is_empty() {
            return None;
        }
        Some(CapturedFrame {
            width: self.width,
            height: self.height,
            stride_bytes: self.width as usize * 4,
            bgra: &self.bgra,
            move_rects: &[],
            dirty_rects: &[],
        })
    }
}

pub struct WindowsInputInjector {
    held_vks: HashSet<u16>,
    held_btns: u8,
    cached_dims: (u16, u16),
    vscreen: (i32, i32, i32, i32),
}

impl WindowsInputInjector {
    pub fn new() -> Self {
        Self {
            held_vks: HashSet::new(),
            held_btns: 0,
            cached_dims: (0, 0),
            vscreen: (0, 0, 1, 1),
        }
    }
}

impl InputInjector for WindowsInputInjector {
    fn move_mouse(&mut self, x: u16, y: u16, screen_w: u16, screen_h: u16) {
        unsafe {
            if self.cached_dims != (screen_w, screen_h) {
                let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
                let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
                let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
                let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
                self.vscreen = (vx, vy, vw, vh);
                self.cached_dims = (screen_w, screen_h);
            }
            let (vx, vy, vw, vh) = self.vscreen;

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
        // Send virtual-key code directly (without KEYEVENTF_SCANCODE) so shortcuts like
        // Ctrl+A / Ctrl+C / Ctrl+V / Win+Shift+S work reliably across keyboard layouts,
        // while still populating wScan for apps that inspect hardware scan codes.
        let scan = if vk == 0x2C {
            // MapVirtualKeyW(VK_SNAPSHOT) returns 0x54 (SysRq); extended 0x37 is PrintScreen.
            0x37
        } else {
            MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) as u16
        };
        let mut flags = if pressed {
            Default::default()
        } else {
            KEYEVENTF_KEYUP
        };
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

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;

fn clipboard_owner_hwnd() -> Option<HWND> {
    thread_local! {
        static CLIP_HWND: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    }
    CLIP_HWND.with(|cell| {
        let raw = cell.get();
        if raw != 0 {
            return Some(HWND(raw as *mut _));
        }
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
            .ok()?
        };
        cell.set(hwnd.0 as isize);
        Some(hwnd)
    })
}

fn open_clipboard_with_retry() -> bool {
    let hwnd = clipboard_owner_hwnd();
    for _ in 0..5 {
        if unsafe { OpenClipboard(hwnd) }.is_ok() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    false
}

pub fn clipboard_change_count() -> u64 {
    unsafe { GetClipboardSequenceNumber() as u64 }
}

pub fn read_clipboard() -> Option<ClipboardPayload> {
    unsafe {
        let has_dib = IsClipboardFormatAvailable(CF_DIB).is_ok();
        let has_text = IsClipboardFormatAvailable(CF_UNICODETEXT).is_ok();
        if !has_dib && !has_text {
            return None;
        }
        if !open_clipboard_with_retry() {
            return None;
        }
        let result = if has_dib {
            read_dib_locked().or_else(|| if has_text { read_text_locked() } else { None })
        } else {
            read_text_locked()
        };
        let _ = CloseClipboard();
        result
    }
}

unsafe fn read_text_locked() -> Option<ClipboardPayload> {
    let handle = unsafe { GetClipboardData(CF_UNICODETEXT).ok()? };
    let hmem = HGLOBAL(handle.0);
    let size = unsafe { GlobalSize(hmem) };
    if size < 2 || size > MAX_CLIPBOARD_BYTES * 2 {
        return None;
    }
    let ptr = unsafe { GlobalLock(hmem) } as *const u16;
    if ptr.is_null() {
        return None;
    }
    let max_u16 = size / 2;
    let slice = unsafe { std::slice::from_raw_parts(ptr, max_u16) };
    let len = slice.iter().position(|&c| c == 0).unwrap_or(max_u16);
    let text = String::from_utf16_lossy(&slice[..len]);
    let _ = unsafe { GlobalUnlock(hmem) };
    let bytes = text.into_bytes();
    if bytes.is_empty() || bytes.len() > MAX_CLIPBOARD_BYTES {
        return None;
    }
    Some(ClipboardPayload {
        format: ClipboardFormat::Text,
        data: bytes,
    })
}

unsafe fn read_dib_locked() -> Option<ClipboardPayload> {
    let handle = unsafe { GetClipboardData(CF_DIB).ok()? };
    let hmem = HGLOBAL(handle.0);
    let size = unsafe { GlobalSize(hmem) };
    if size < size_of::<BITMAPINFOHEADER>() {
        return None;
    }
    let ptr = unsafe { GlobalLock(hmem) } as *const u8;
    if ptr.is_null() {
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr, size) };
    let mut hdr: BITMAPINFOHEADER = unsafe { zeroed() };
    unsafe {
        std::ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            &mut hdr as *mut BITMAPINFOHEADER as *mut u8,
            size_of::<BITMAPINFOHEADER>(),
        );
    }

    let width = hdr.biWidth;
    let height = hdr.biHeight.abs();
    let bottom_up = hdr.biHeight > 0;
    let bpp = hdr.biBitCount;
    let comp = hdr.biCompression;
    let hdr_size = hdr.biSize as usize;

    let out = if width > 0
        && height > 0
        && width <= 8192
        && height <= 8192
        && (bpp == 32 || bpp == 24)
        && (comp == BI_RGB.0 || comp == BI_BITFIELDS.0)
        && hdr_size >= size_of::<BITMAPINFOHEADER>()
    {
        let mask_extra = if hdr_size == size_of::<BITMAPINFOHEADER>() && comp == BI_BITFIELDS.0 {
            12usize
        } else {
            0usize
        };
        let pixel_off = hdr_size + mask_extra;
        let w = width as usize;
        let h = height as usize;
        let src_stride = if bpp == 32 { w * 4 } else { (w * 3 + 3) & !3 };
        let needed = pixel_off.saturating_add(src_stride.saturating_mul(h));
        if needed <= bytes.len() {
            let pixels = &bytes[pixel_off..];
            let mut bgra = vec![0u8; w * h * 4];
            let mut any_nonzero_alpha = false;
            for dst_y in 0..h {
                let src_y = if bottom_up { h - 1 - dst_y } else { dst_y };
                let src_row = &pixels[src_y * src_stride..src_y * src_stride + src_stride];
                let dst_row = &mut bgra[dst_y * w * 4..(dst_y + 1) * w * 4];
                if bpp == 32 {
                    dst_row.copy_from_slice(&src_row[..w * 4]);
                    if !any_nonzero_alpha {
                        any_nonzero_alpha = dst_row.as_chunks::<4>().0.iter().any(|p| p[3] != 0);
                    }
                } else {
                    any_nonzero_alpha = true;
                    for x in 0..w {
                        dst_row[x * 4] = src_row[x * 3];
                        dst_row[x * 4 + 1] = src_row[x * 3 + 1];
                        dst_row[x * 4 + 2] = src_row[x * 3 + 2];
                        dst_row[x * 4 + 3] = 255;
                    }
                }
            }
            // Many Windows apps (e.g. Paint) leave alpha=0 in 32-bit CF_DIB.
            if bpp == 32 && !any_nonzero_alpha {
                for p in bgra.as_chunks_mut::<4>().0 {
                    p[3] = 255;
                }
            }
            encode_clipboard_image(width as u32, height as u32, &bgra).map(|data| ClipboardPayload {
                format: ClipboardFormat::ImageBgraLz4,
                data,
            })
        } else {
            None
        }
    } else {
        None
    };

    let _ = unsafe { GlobalUnlock(hmem) };
    out
}

pub fn write_clipboard(payload: &ClipboardPayload) -> bool {
    match payload.format {
        ClipboardFormat::Text => {
            let Ok(text) = std::str::from_utf8(&payload.data) else {
                return false;
            };
            let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
            let byte_len = utf16.len() * 2;
            unsafe {
                if !open_clipboard_with_retry() {
                    return false;
                }
                let _ = EmptyClipboard();
                let ok = if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, byte_len) {
                    let dst = GlobalLock(hmem) as *mut u16;
                    if !dst.is_null() {
                        std::ptr::copy_nonoverlapping(utf16.as_ptr(), dst, utf16.len());
                        let _ = GlobalUnlock(hmem);
                        SetClipboardData(CF_UNICODETEXT, Some(HANDLE(hmem.0))).is_ok()
                    } else {
                        false
                    }
                } else {
                    false
                };
                let _ = CloseClipboard();
                ok
            }
        }
        ClipboardFormat::ImageBgraLz4 => {
            let Some((w, h, bgra)) = decode_clipboard_image(&payload.data) else {
                return false;
            };
            let w_usize = w as usize;
            let h_usize = h as usize;
            let hdr_size = size_of::<BITMAPINFOHEADER>();
            let pixel_bytes = w_usize * h_usize * 4;
            let total = hdr_size + pixel_bytes;

            let hdr = BITMAPINFOHEADER {
                biSize: hdr_size as u32,
                biWidth: w as i32,
                biHeight: h as i32, // bottom-up DIB for maximum Windows app compatibility
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                biSizeImage: pixel_bytes as u32,
                ..unsafe { zeroed() }
            };

            unsafe {
                if !open_clipboard_with_retry() {
                    return false;
                }
                let _ = EmptyClipboard();
                let ok = if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, total) {
                    let dst = GlobalLock(hmem) as *mut u8;
                    if !dst.is_null() {
                        std::ptr::copy_nonoverlapping(
                            &hdr as *const BITMAPINFOHEADER as *const u8,
                            dst,
                            hdr_size,
                        );
                        let row_bytes = w_usize * 4;
                        let px_dst = dst.add(hdr_size);
                        for y in 0..h_usize {
                            let src_off = (h_usize - 1 - y) * row_bytes;
                            std::ptr::copy_nonoverlapping(
                                bgra.as_ptr().add(src_off),
                                px_dst.add(y * row_bytes),
                                row_bytes,
                            );
                        }
                        let _ = GlobalUnlock(hmem);
                        SetClipboardData(CF_DIB, Some(HANDLE(hmem.0))).is_ok()
                    } else {
                        false
                    }
                } else {
                    false
                };
                let _ = CloseClipboard();
                ok
            }
        }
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
