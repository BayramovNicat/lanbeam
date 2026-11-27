#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod codec;
mod discovery;
mod host;
mod platform;
mod protocol;
mod ui_draw;
mod viewer;

use discovery::{DiscoveryService, PeerInfo};
use host::{HostService, HostStatus};
use protocol::{MouseBtn, STREAM_PORT};
use softbuffer::{Context, Surface};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use ui_draw::{
    UiRect, blit_scaled_xrgb, compute_viewport, draw_border, draw_cursor_overlay, draw_text,
    fill_rect,
};
use viewer::ViewerSession;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, NamedKey, PhysicalKey};
use winit::window::{Window, WindowId};

#[derive(Debug, Clone, Copy)]
enum AppEvent {
    Wake,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HitAction {
    ToggleShare,
    ScanPeers,
    ConnectPeer(usize),
    FocusManualInput,
    ConnectManual,
    Disconnect,
    ToggleCmdCtrl,
    ToggleFit,
}

struct HitBox {
    rect: UiRect,
    action: HitAction,
}

struct App {
    proxy: EventLoopProxy<AppEvent>,
    demo_share: bool,
    port: u16,
    hostname: String,
    local_ip: Ipv4Addr,
    can_share: bool,

    window: Option<Arc<Window>>,
    surface: Option<Surface<Arc<Window>, Arc<Window>>>,

    discovery: Option<DiscoveryService>,
    host: Option<HostService>,
    viewer: Option<ViewerSession>,

    peers: Vec<PeerInfo>,
    manual_addr: String,
    manual_focused: bool,
    status_error: Option<String>,

    // Viewer state
    map_cmd_to_ctrl: bool,
    fit_to_window: bool,
    toolbar_visible: bool,
    force_full_redraw: bool,
    cursor_win_pos: (i32, i32),
    hovered_action: Option<HitAction>,
    hit_boxes: Vec<HitBox>,
}

impl App {
    fn new(proxy: EventLoopProxy<AppEvent>, demo_share: bool, port: u16) -> Self {
        let hostname = platform::local_hostname();
        let local_ip = platform::local_ipv4();
        let can_share = platform::can_share_screen(demo_share);
        let session_id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1)
            ^ (std::process::id() as u64).wrapping_shl(32);

        let screen_size = platform::primary_screen_size();
        let wake_proxy = proxy.clone();
        let discovery = DiscoveryService::start(
            session_id,
            port,
            hostname.clone(),
            screen_size,
            move || {
                let _ = wake_proxy.send_event(AppEvent::Wake);
            },
        );

        Self {
            proxy,
            demo_share,
            port,
            hostname,
            local_ip,
            can_share,
            window: None,
            surface: None,
            discovery: Some(discovery),
            host: None,
            viewer: None,
            peers: Vec::new(),
            manual_addr: String::new(),
            manual_focused: false,
            status_error: None,
            map_cmd_to_ctrl: cfg!(target_os = "macos"),
            fit_to_window: true,
            toolbar_visible: false,
            force_full_redraw: true,
            cursor_win_pos: (0, 0),
            hovered_action: None,
            hit_boxes: Vec::new(),
        }
    }

    fn toggle_sharing(&mut self) {
        if self.host.is_some() {
            self.host = None;
            if let Some(d) = &self.discovery {
                d.set_sharing(false);
            }
            self.status_error = None;
        } else {
            let demo = self.demo_share;
            let wake = self.proxy.clone();
            match HostService::start(
                self.port,
                self.hostname.clone(),
                move || platform::create_capturer(demo),
                move || platform::create_injector(demo),
                move || {
                    let _ = wake.send_event(AppEvent::Wake);
                },
            ) {
                Ok(h) => {
                    self.host = Some(h);
                    if let Some(d) = &self.discovery {
                        d.set_sharing(true);
                    }
                    self.status_error = None;
                }
                Err(e) => {
                    self.status_error = Some(format!("Share failed: {e}"));
                }
            }
        }
        self.force_full_redraw = true;
        self.request_redraw();
    }

    fn connect_to(&mut self, addr: SocketAddr) {
        self.viewer = None;
        self.status_error = None;
        let wake = self.proxy.clone();
        match ViewerSession::connect(addr, move || {
            let _ = wake.send_event(AppEvent::Wake);
        }) {
            Ok(session) => {
                if let (Some(win), Ok(fb)) = (&self.window, session.fb.lock()) {
                    win.set_title(&format!("mac-win - {} ({}x{})", fb.hostname, fb.width, fb.height));
                }
                self.viewer = Some(session);
                self.toolbar_visible = false;
                self.force_full_redraw = true;
            }
            Err(e) => {
                self.status_error = Some(format!("Connect failed ({addr}): {e}"));
            }
        }
        self.request_redraw();
    }

    fn disconnect_viewer(&mut self) {
        self.viewer = None;
        self.toolbar_visible = false;
        self.force_full_redraw = true;
        if let Some(win) = &self.window {
            win.set_title("mac-win");
        }
        self.request_redraw();
    }

    fn connect_manual(&mut self) {
        let raw = self.manual_addr.trim();
        if raw.is_empty() {
            self.status_error = Some("Enter an IP address first".to_string());
            self.force_full_redraw = true;
            self.request_redraw();
            return;
        }
        let parsed: Option<SocketAddr> = if let Ok(sa) = raw.parse::<SocketAddr>() {
            Some(sa)
        } else if let Ok(ip) = raw.parse::<IpAddr>() {
            Some(SocketAddr::new(ip, self.port))
        } else {
            None
        };
        if let Some(addr) = parsed {
            self.connect_to(addr);
        } else {
            self.status_error = Some(format!("Invalid address: {raw}"));
            self.force_full_redraw = true;
            self.request_redraw();
        }
    }

    fn request_redraw(&self) {
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    fn render(&mut self) {
        let Some(size) = self.window.as_ref().map(|w| w.inner_size()) else {
            return;
        };
        let (Some(nw), Some(nh)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
            return;
        };
        let Some(mut surface) = self.surface.take() else {
            return;
        };
        if surface.resize(nw, nh).is_ok()
            && let Ok(mut buffer) = surface.buffer_mut()
        {
            let win_w = size.width as usize;
            let win_h = size.height as usize;

            if self.viewer.is_some() {
                self.render_viewer(&mut buffer, win_w, win_h);
            } else {
                self.render_lobby(&mut buffer, win_w, win_h);
            }

            let _ = buffer.present();
            self.force_full_redraw = false;
        }
        self.surface = Some(surface);
    }

    fn render_lobby(&mut self, buf: &mut [u32], win_w: usize, win_h: usize) {
        self.hit_boxes.clear();
        if let Some(d) = &self.discovery {
            self.peers = d.peers_snapshot();
        }

        // Background
        buf.fill(0x0012_161F);

        // Header bar
        fill_rect(buf, win_w, win_h, UiRect { x: 0, y: 0, w: win_w as i32, h: 64 }, 0x001B_2230);
        draw_text(buf, win_w, win_h, 24, 16, "MAC-WIN", 0x00F1_F5F9, 2);
        let subtitle = format!("{}  ({}:{})", self.hostname, self.local_ip, self.port);
        draw_text(buf, win_w, win_h, 24, 42, &subtitle, 0x0094_A3B8, 1);

        let mut y = 84;
        let card_w = (win_w as i32 - 48).max(280);

        // Share Section (Windows or --demo-share)
        if self.can_share {
            let sharing = self.host.is_some();
            let card_rect = UiRect { x: 24, y, w: card_w, h: 78 };
            fill_rect(buf, win_w, win_h, card_rect, 0x001A_212E);
            draw_border(buf, win_w, win_h, card_rect, 0x002B_3649);

            let btn_rect = UiRect { x: 40, y: y + 19, w: 170, h: 40 };
            let btn_color = if sharing {
                if self.hovered_action == Some(HitAction::ToggleShare) { 0x00DC_2626 } else { 0x00B9_1C1C }
            } else if self.hovered_action == Some(HitAction::ToggleShare) {
                0x0025_63EB
            } else {
                0x001D_4ED8
            };
            fill_rect(buf, win_w, win_h, btn_rect, btn_color);
            let btn_label = if sharing { "Stop Sharing" } else { "Start Sharing" };
            draw_text(buf, win_w, win_h, btn_rect.x + 28, btn_rect.y + 16, btn_label, 0x00FF_FFFF, 1);
            self.hit_boxes.push(HitBox { rect: btn_rect, action: HitAction::ToggleShare });

            let status_txt = match self.host.as_ref().map(|h| h.status()) {
                None | Some(HostStatus::Stopped) => "Standby (0% CPU until connected)".to_string(),
                Some(HostStatus::Listening) => "Sharing on LAN - waiting for Mac...".to_string(),
                Some(HostStatus::Streaming { viewer_addr, fps, kbps }) => {
                    format!("Live: {viewer_addr} | {fps} fps | {kbps} kbps")
                }
                Some(HostStatus::Error(e)) => format!("Error: {e}"),
            };
            draw_text(buf, win_w, win_h, 230, y + 35, &status_txt, 0x00CB_D5E1, 1);
            y += 96;
        }

        // Discovered Devices Header
        draw_text(buf, win_w, win_h, 24, y + 6, "DISCOVERED DEVICES", 0x0094_A3B8, 1);
        let scan_rect = UiRect { x: win_w as i32 - 110, y, w: 86, h: 24 };
        let scan_col = if self.hovered_action == Some(HitAction::ScanPeers) { 0x0033_4155 } else { 0x0024_2F40 };
        fill_rect(buf, win_w, win_h, scan_rect, scan_col);
        draw_text(buf, win_w, win_h, scan_rect.x + 26, scan_rect.y + 8, "Scan", 0x00E2_E8F0, 1);
        self.hit_boxes.push(HitBox { rect: scan_rect, action: HitAction::ScanPeers });
        y += 34;

        if self.peers.is_empty() {
            let empty_rect = UiRect { x: 24, y, w: card_w, h: 56 };
            fill_rect(buf, win_w, win_h, empty_rect, 0x0017_1D28);
            draw_border(buf, win_w, win_h, empty_rect, 0x0024_2E3F);
            draw_text(
                buf,
                win_w,
                win_h,
                40,
                y + 24,
                "Searching LAN... Click Start Sharing on Windows PC",
                0x0064_748B,
                1,
            );
            y += 72;
        } else {
            for (idx, peer) in self.peers.iter().enumerate().take(5) {
                let row_rect = UiRect { x: 24, y, w: card_w, h: 54 };
                let hovered = self.hovered_action == Some(HitAction::ConnectPeer(idx));
                fill_rect(buf, win_w, win_h, row_rect, if hovered { 0x0022_2D3F } else { 0x001A_212E });
                draw_border(buf, win_w, win_h, row_rect, 0x002B_3649);

                draw_text(buf, win_w, win_h, 40, y + 14, &peer.hostname, 0x00F8_FAFC, 1);
                let info = format!("{}:{}  ({}x{})", peer.ip, peer.port, peer.width, peer.height);
                draw_text(buf, win_w, win_h, 40, y + 32, &info, 0x0094_A3B8, 1);

                let c_rect = UiRect { x: 24 + card_w - 110, y: y + 11, w: 94, h: 32 };
                fill_rect(buf, win_w, win_h, c_rect, if hovered { 0x0016_A34A } else { 0x0015_803D });
                draw_text(buf, win_w, win_h, c_rect.x + 18, c_rect.y + 12, "Connect", 0x00FF_FFFF, 1);

                self.hit_boxes.push(HitBox {
                    rect: row_rect,
                    action: HitAction::ConnectPeer(idx),
                });
                y += 62;
            }
            y += 8;
        }

        // Manual IP:Port Fallback
        draw_text(buf, win_w, win_h, 24, y + 4, "DIRECT IP CONNECT", 0x0094_A3B8, 1);
        y += 22;
        let input_w = (card_w - 116).max(140);
        let input_rect = UiRect { x: 24, y, w: input_w, h: 36 };
        fill_rect(buf, win_w, win_h, input_rect, 0x000D_1117);
        draw_border(
            buf,
            win_w,
            win_h,
            input_rect,
            if self.manual_focused { 0x003B_82F6 } else { 0x0033_4155 },
        );
        let display_ip = if self.manual_addr.is_empty() && !self.manual_focused {
            "e.g. 192.168.1.50"
        } else {
            &self.manual_addr
        };
        let ip_col = if self.manual_addr.is_empty() && !self.manual_focused {
            0x0047_5569
        } else {
            0x00F1_F5F9
        };
        draw_text(buf, win_w, win_h, input_rect.x + 12, input_rect.y + 14, display_ip, ip_col, 1);
        self.hit_boxes.push(HitBox {
            rect: input_rect,
            action: HitAction::FocusManualInput,
        });

        let go_rect = UiRect { x: 24 + input_w + 10, y, w: 106, h: 36 };
        let go_col = if self.hovered_action == Some(HitAction::ConnectManual) { 0x0025_63EB } else { 0x001D_4ED8 };
        fill_rect(buf, win_w, win_h, go_rect, go_col);
        draw_text(buf, win_w, win_h, go_rect.x + 24, go_rect.y + 14, "Connect", 0x00FF_FFFF, 1);
        self.hit_boxes.push(HitBox {
            rect: go_rect,
            action: HitAction::ConnectManual,
        });

        if let Some(err) = &self.status_error {
            draw_text(buf, win_w, win_h, 24, y + 48, err, 0x00F8_7171, 1);
        }
    }

    fn render_viewer(&mut self, buf: &mut [u32], win_w: usize, win_h: usize) {
        self.hit_boxes.clear();
        let Some(viewer) = &self.viewer else {
            return;
        };

        let (src_w, src_h, dirty, cx, cy, cvis, fps, kbps, hostname, disconnected_err) = {
            let Ok(mut fb) = viewer.fb.lock() else {
                return;
            };
            let dirty = if self.force_full_redraw || self.toolbar_visible {
                fb.dirty = None;
                None
            } else {
                fb.dirty.take()
            };
            let disc = if !fb.connected {
                Some(fb.error.clone().unwrap_or_else(|| "Disconnected".to_string()))
            } else {
                None
            };

            let vp = compute_viewport(win_w, win_h, fb.width as usize, fb.height as usize, self.fit_to_window);
            if dirty.is_none() {
                buf.fill(0x000A_0D12);
            }
            blit_scaled_xrgb(
                buf,
                win_w,
                win_h,
                &fb.pixels,
                fb.width as usize,
                fb.height as usize,
                vp,
                dirty,
            );
            (
                fb.width as usize,
                fb.height as usize,
                dirty,
                fb.cursor_x,
                fb.cursor_y,
                fb.cursor_visible,
                fb.fps,
                fb.kbps,
                fb.hostname.clone(),
                disc,
            )
        };

        if let Some(err) = disconnected_err {
            self.status_error = Some(err);
            self.disconnect_viewer();
            return;
        }

        let _ = dirty;
        if cvis && src_w > 0 && src_h > 0 {
            let vp = compute_viewport(win_w, win_h, src_w, src_h, self.fit_to_window);
            let wx = vp.x + ((cx as i64 * vp.w as i64) / src_w as i64) as i32;
            let wy = vp.y + ((cy as i64 * vp.h as i64) / src_h as i64) as i32;
            draw_cursor_overlay(buf, win_w, win_h, wx, wy);
        }

        if self.toolbar_visible {
            let bar = UiRect { x: 0, y: 0, w: win_w as i32, h: 34 };
            fill_rect(buf, win_w, win_h, bar, 0x0016_1B26);
            draw_border(buf, win_w, win_h, bar, 0x002B_3649);

            let disc_btn = UiRect { x: 10, y: 5, w: 96, h: 24 };
            fill_rect(buf, win_w, win_h, disc_btn, 0x00B9_1C1C);
            draw_text(buf, win_w, win_h, disc_btn.x + 8, disc_btn.y + 8, "Disconnect", 0x00FF_FFFF, 1);
            self.hit_boxes.push(HitBox { rect: disc_btn, action: HitAction::Disconnect });

            let cmd_btn = UiRect { x: 114, y: 5, w: 124, h: 24 };
            fill_rect(buf, win_w, win_h, cmd_btn, if self.map_cmd_to_ctrl { 0x001D_4ED8 } else { 0x0033_4155 });
            let cmd_lbl = if self.map_cmd_to_ctrl { "Cmd->Ctrl: ON" } else { "Cmd->Ctrl: OFF" };
            draw_text(buf, win_w, win_h, cmd_btn.x + 8, cmd_btn.y + 8, cmd_lbl, 0x00FF_FFFF, 1);
            self.hit_boxes.push(HitBox { rect: cmd_btn, action: HitAction::ToggleCmdCtrl });

            let fit_btn = UiRect { x: 246, y: 5, w: 68, h: 24 };
            fill_rect(buf, win_w, win_h, fit_btn, 0x0033_4155);
            let fit_lbl = if self.fit_to_window { "Fit" } else { "1:1" };
            draw_text(buf, win_w, win_h, fit_btn.x + 20, fit_btn.y + 8, fit_lbl, 0x00FF_FFFF, 1);
            self.hit_boxes.push(HitBox { rect: fit_btn, action: HitAction::ToggleFit });

            let stats = format!("{hostname} | {src_w}x{src_h} | {fps} fps | {kbps} kbps");
            draw_text(buf, win_w, win_h, 328, 13, &stats, 0x00CB_D5E1, 1);
        }
    }

    fn window_to_remote_xy(&self, wx: f64, wy: f64) -> Option<(u16, u16)> {
        let win = self.window.as_ref()?;
        let viewer = self.viewer.as_ref()?;
        let size = win.inner_size();
        let fb = viewer.fb.lock().ok()?;
        let vp = compute_viewport(
            size.width as usize,
            size.height as usize,
            fb.width as usize,
            fb.height as usize,
            self.fit_to_window,
        );
        if vp.w <= 0 || vp.h <= 0 || fb.width == 0 || fb.height == 0 {
            return None;
        }
        let rx = (((wx as i32 - vp.x) as f64 / vp.w as f64) * fb.width as f64)
            .clamp(0.0, (fb.width - 1) as f64) as u16;
        let ry = (((wy as i32 - vp.y) as f64 / vp.h as f64) * fb.height as f64)
            .clamp(0.0, (fb.height - 1) as f64) as u16;
        Some((rx, ry))
    }

    fn handle_hit(&mut self, action: HitAction) {
        match action {
            HitAction::ToggleShare => self.toggle_sharing(),
            HitAction::ScanPeers => {
                if let Some(d) = &self.discovery {
                    d.trigger_probe();
                }
            }
            HitAction::ConnectPeer(idx) => {
                if let Some(p) = self.peers.get(idx).cloned() {
                    self.connect_to(SocketAddr::new(IpAddr::V4(p.ip), p.port));
                }
            }
            HitAction::FocusManualInput => {
                self.manual_focused = true;
                self.force_full_redraw = true;
                self.request_redraw();
            }
            HitAction::ConnectManual => self.connect_manual(),
            HitAction::Disconnect => self.disconnect_viewer(),
            HitAction::ToggleCmdCtrl => {
                self.map_cmd_to_ctrl = !self.map_cmd_to_ctrl;
                self.force_full_redraw = true;
                self.request_redraw();
            }
            HitAction::ToggleFit => {
                self.fit_to_window = !self.fit_to_window;
                self.force_full_redraw = true;
                self.request_redraw();
            }
        }
    }
}

impl ApplicationHandler<AppEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title("mac-win")
            .with_inner_size(LogicalSize::new(680.0, 480.0));
        if let Ok(win) = event_loop.create_window(attrs) {
            let win = Arc::new(win);
            if let Ok(ctx) = Context::new(win.clone())
                && let Ok(surf) = Surface::new(&ctx, win.clone())
            {
                self.window = Some(win);
                self.surface = Some(surf);
            }
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, _event: AppEvent) {
        self.request_redraw();
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(_) => {
                self.force_full_redraw = true;
                self.request_redraw();
            }
            WindowEvent::RedrawRequested => self.render(),
            WindowEvent::CursorMoved { position, .. } => {
                let px = position.x as i32;
                let py = position.y as i32;
                self.cursor_win_pos = (px, py);

                if self.viewer.is_some() {
                    let show = if self.toolbar_visible { py <= 36 } else { py <= 6 };
                    if show != self.toolbar_visible {
                        self.toolbar_visible = show;
                        self.force_full_redraw = true;
                        self.request_redraw();
                    }
                    if !self.toolbar_visible
                        && let Some((rx, ry)) = self.window_to_remote_xy(position.x, position.y)
                        && let Some(v) = &self.viewer
                    {
                        v.send_mouse_move(rx, ry);
                    }
                } else {
                    let next_hover = self
                        .hit_boxes
                        .iter()
                        .find(|b| b.rect.contains(px, py))
                        .map(|b| b.action);
                    if next_hover != self.hovered_action {
                        self.hovered_action = next_hover;
                        self.request_redraw();
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let (px, py) = self.cursor_win_pos;
                if state == ElementState::Pressed {
                    if let Some(hit) = self.hit_boxes.iter().find(|b| b.rect.contains(px, py)) {
                        let action = hit.action;
                        self.handle_hit(action);
                        return;
                    }
                    if self.viewer.is_none() && self.manual_focused {
                        self.manual_focused = false;
                        self.request_redraw();
                    }
                }

                if let Some(v) = &self.viewer
                    && !self.toolbar_visible
                {
                    let btn = match button {
                        MouseButton::Left => Some(MouseBtn::Left),
                        MouseButton::Right => Some(MouseBtn::Right),
                        MouseButton::Middle => Some(MouseBtn::Middle),
                        MouseButton::Back => Some(MouseBtn::Back),
                        MouseButton::Forward => Some(MouseBtn::Forward),
                        MouseButton::Other(_) => None,
                    };
                    if let Some(b) = btn {
                        v.send_mouse_button(b, state == ElementState::Pressed);
                    }
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if let Some(v) = &self.viewer
                    && !self.toolbar_visible
                {
                    let (dx, dy) = match delta {
                        MouseScrollDelta::LineDelta(x, y) => ((x * 120.0) as i16, (y * 120.0) as i16),
                        MouseScrollDelta::PixelDelta(pos) => (pos.x as i16, pos.y as i16),
                    };
                    if dx != 0 || dy != 0 {
                        v.send_mouse_wheel(dx, dy);
                    }
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if self.viewer.is_some() {
                    if let PhysicalKey::Code(code) = event.physical_key
                        && let Some(vk) = platform::keycode_to_vk(code, self.map_cmd_to_ctrl)
                        && let Some(v) = &self.viewer
                    {
                        v.send_key(vk, event.state == ElementState::Pressed);
                    }
                } else if self.manual_focused && event.state == ElementState::Pressed {
                    match &event.logical_key {
                        Key::Named(NamedKey::Backspace) => {
                            self.manual_addr.pop();
                            self.request_redraw();
                        }
                        Key::Named(NamedKey::Enter) => {
                            self.connect_manual();
                        }
                        Key::Character(s) => {
                            for c in s.chars() {
                                if (c.is_ascii_digit() || c == '.' || c == ':')
                                    && self.manual_addr.len() < 24
                                {
                                    self.manual_addr.push(c);
                                }
                            }
                            self.request_redraw();
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
}

fn main() {
    platform::init_process();
    let args: Vec<String> = std::env::args().collect();
    let demo_share = args.iter().any(|a| a == "--demo-share");
    let mut port = STREAM_PORT;
    if let Some(pos) = args.iter().position(|a| a == "--port")
        && let Some(p) = args.get(pos + 1).and_then(|s| s.parse::<u16>().ok())
    {
        port = p;
    }

    let event_loop = EventLoop::<AppEvent>::with_user_event().build().unwrap();
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = event_loop.create_proxy();
    let mut app = App::new(proxy, demo_share, port);
    let _ = event_loop.run_app(&mut app);
}
