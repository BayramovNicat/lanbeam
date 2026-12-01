#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod bench;
mod codec;
mod discovery;
mod host;
#[cfg(target_os = "macos")]
mod metal_presenter;
mod platform;
mod protocol;
mod ui_draw;
#[cfg(target_os = "macos")]
mod video_decoder;
mod viewer;

use discovery::{DiscoveryService, PeerInfo};
use host::{HostService, HostStatus};
use platform::RemoteShortcut;
use protocol::{MouseBtn, STREAM_PORT};
#[cfg(not(target_os = "macos"))]
use softbuffer::{Context, Surface};
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
#[cfg(not(target_os = "macos"))]
use std::num::NonZeroU32;
use std::sync::Arc;
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
#[cfg(not(target_os = "macos"))]
use ui_draw::{blit_scaled_xrgb, fill_letterbox};
use ui_draw::{
    UiRect, compute_viewport, draw_rounded_border, draw_text, fill_circle, fill_rect,
    fill_rounded_rect, text_width,
};
use viewer::ViewerSession;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
#[cfg(target_os = "macos")]
use winit::platform::macos::EventLoopBuilderExtMacOS;
use winit::window::{CursorIcon, Icon, Window, WindowId};

const WINDOW_ICON_RGBA: &[u8] = include_bytes!("../assets/icon_64.rgba");

#[derive(Debug, Clone, Copy)]
enum AppEvent {
    ViewerFrame,
    DiscoveryUpdate,
    HostStatus,
    #[cfg(target_os = "macos")]
    RemoteShortcut(RemoteShortcut),
    #[cfg(target_os = "windows")]
    TrayRestore,
    #[cfg(target_os = "windows")]
    TrayQuit,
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
    SendWinSnip,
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
    #[cfg(target_os = "macos")]
    metal: Option<metal_presenter::MetalPresenter>,
    #[cfg(target_os = "macos")]
    lobby_buf: Vec<u32>,
    #[cfg(target_os = "macos")]
    toolbar_buf: Vec<u32>,
    #[cfg(not(target_os = "macos"))]
    surface: Option<Surface<Arc<Window>, Arc<Window>>>,
    #[cfg(not(target_os = "macos"))]
    surface_size: Option<(u32, u32)>,
    occluded: bool,
    #[cfg(target_os = "windows")]
    tray_icon: Option<tray_icon::TrayIcon>,

    discovery: Option<DiscoveryService>,
    host: Option<HostService>,
    viewer: Option<ViewerSession>,

    peers: Vec<PeerInfo>,
    manual_addr: String,
    manual_focused: bool,
    status_error: Option<String>,
    modifiers: ModifiersState,

    // Viewer state
    map_cmd_to_ctrl: bool,
    fit_to_window: bool,
    toolbar_visible: bool,
    force_full_redraw: bool,
    window_focused: bool,
    held_remote_vks: HashSet<u16>,
    last_clip_seq: u64,
    #[cfg(target_os = "macos")]
    shortcut_tap_active: Arc<AtomicBool>,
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
                let _ = wake_proxy.send_event(AppEvent::DiscoveryUpdate);
            },
        );

        #[cfg(target_os = "macos")]
        let shortcut_tap_active = {
            let active = Arc::new(AtomicBool::new(false));
            let sc_proxy = proxy.clone();
            platform::start_shortcut_tap(Arc::clone(&active), move |sc| {
                let _ = sc_proxy.send_event(AppEvent::RemoteShortcut(sc));
            });
            active
        };

        Self {
            proxy,
            demo_share,
            port,
            hostname,
            local_ip,
            can_share,
            window: None,
            #[cfg(target_os = "macos")]
            metal: None,
            #[cfg(target_os = "macos")]
            lobby_buf: Vec::new(),
            #[cfg(target_os = "macos")]
            toolbar_buf: Vec::new(),
            #[cfg(not(target_os = "macos"))]
            surface: None,
            #[cfg(not(target_os = "macos"))]
            surface_size: None,
            occluded: false,
            #[cfg(target_os = "windows")]
            tray_icon: None,
            discovery: Some(discovery),
            host: None,
            viewer: None,
            peers: Vec::new(),
            manual_addr: String::new(),
            manual_focused: false,
            status_error: None,
            modifiers: ModifiersState::empty(),
            map_cmd_to_ctrl: cfg!(target_os = "macos"),
            fit_to_window: true,
            toolbar_visible: false,
            force_full_redraw: true,
            window_focused: true,
            held_remote_vks: HashSet::new(),
            last_clip_seq: platform::clipboard_change_count(),
            #[cfg(target_os = "macos")]
            shortcut_tap_active,
            cursor_win_pos: (0, 0),
            hovered_action: None,
            hit_boxes: Vec::new(),
        }
    }

    fn update_shortcut_tap_active(&self) {
        #[cfg(target_os = "macos")]
        self.shortcut_tap_active
            .store(self.viewer.is_some() && self.window_focused, Ordering::Relaxed);
    }

    fn release_all_remote_keys(&mut self) {
        if let Some(v) = &self.viewer {
            for vk in self.held_remote_vks.drain() {
                v.send_key(vk, false);
            }
        } else {
            self.held_remote_vks.clear();
        }
    }

    fn send_remote_shortcut(&mut self, shortcut: RemoteShortcut) {
        self.release_all_remote_keys();
        let Some(v) = &self.viewer else {
            return;
        };
        match shortcut {
            RemoteShortcut::WinSnip => {
                // Win + Shift + S (Windows 10/11 Snipping Tool)
                v.send_key(0x5B, true);
                v.send_key(0xA0, true);
                v.send_key(0x53, true);
                v.send_key(0x53, false);
                v.send_key(0xA0, false);
                v.send_key(0x5B, false);
            }
            RemoteShortcut::PrintScreen => {
                // PrintScreen (VK_SNAPSHOT)
                v.send_key(0x2C, true);
                v.send_key(0x2C, false);
            }
            RemoteShortcut::CapsLockToggle => {
                // Caps Lock (VK_CAPITAL)
                v.send_key(0x14, true);
                v.send_key(0x14, false);
            }
        }
    }

    fn sync_local_clipboard_to_remote(&mut self, force: bool) {
        let Some(v) = &self.viewer else {
            return;
        };
        let seq = platform::clipboard_change_count();
        if !force && (seq == 0 || seq == self.last_clip_seq) {
            return;
        }
        self.last_clip_seq = seq;
        if let Some(payload) = platform::read_clipboard() {
            v.send_clipboard(payload.format, payload.data);
        }
    }

    fn apply_incoming_clipboard(&mut self) {
        let pending = self.viewer.as_ref().and_then(|v| {
            v.fb.lock().ok().and_then(|mut fb| fb.pending_clipboard.take())
        });
        if let Some(payload) = pending
            && platform::write_clipboard(&payload)
        {
            self.last_clip_seq = platform::clipboard_change_count();
        }
    }

    fn ui_scale(&self) -> i32 {
        self.window
            .as_ref()
            .map(|w| w.scale_factor().round().clamp(1.0, 3.0) as i32)
            .unwrap_or(1)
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
                    let _ = wake.send_event(AppEvent::HostStatus);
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
        self.release_all_remote_keys();
        self.viewer = None;
        self.status_error = None;
        let wake = self.proxy.clone();
        match ViewerSession::connect(addr, move || {
            let _ = wake.send_event(AppEvent::ViewerFrame);
        }) {
            Ok(session) => {
                session.set_occluded(self.occluded);
                if let (Some(win), Ok(fb)) = (&self.window, session.fb.lock()) {
                    win.set_title(&format!("LanBeam - {} ({}x{})", fb.hostname, fb.width, fb.height));
                    win.set_cursor(CursorIcon::Default);
                }
                self.viewer = Some(session);
                if let Some(d) = &self.discovery {
                    d.set_paused(true);
                }
                self.toolbar_visible = false;
                self.force_full_redraw = true;
                self.update_shortcut_tap_active();
                self.sync_local_clipboard_to_remote(true);
            }
            Err(e) => {
                if let Some(d) = &self.discovery {
                    d.set_paused(false);
                }
                self.status_error = Some(format!("Connect failed ({addr}): {e}"));
                self.update_shortcut_tap_active();
            }
        }
        self.request_redraw();
    }

    fn disconnect_viewer(&mut self) {
        self.release_all_remote_keys();
        self.viewer = None;
        if let Some(d) = &self.discovery {
            d.set_paused(false);
        }
        self.toolbar_visible = false;
        self.force_full_redraw = true;
        self.update_shortcut_tap_active();
        if let Some(win) = &self.window {
            win.set_title("LanBeam");
            win.set_cursor(CursorIcon::Default);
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

    #[cfg(target_os = "windows")]
    fn hide_to_tray(&mut self) {
        if self.tray_icon.is_none() {
            let menu = tray_icon::menu::Menu::new();
            let show_item = tray_icon::menu::MenuItem::with_id("show", "Show LanBeam", true, None);
            let quit_item = tray_icon::menu::MenuItem::with_id("quit", "Quit", true, None);
            let _ = menu.append(&show_item);
            let _ = menu.append(&quit_item);

            let mut builder = tray_icon::TrayIconBuilder::new()
                .with_tooltip("LanBeam")
                .with_menu(Box::new(menu))
                .with_menu_on_left_click(false);
            if let Ok(icon) = tray_icon::Icon::from_rgba(WINDOW_ICON_RGBA.to_vec(), 64, 64) {
                builder = builder.with_icon(icon);
            }
            self.tray_icon = builder.build().ok();
        }
        if let Some(win) = &self.window {
            win.set_visible(false);
        }
        self.occluded = true;
        if let Some(v) = &self.viewer {
            v.set_occluded(true);
        }
    }

    #[cfg(target_os = "windows")]
    fn restore_from_tray(&mut self) {
        if let Some(win) = &self.window {
            win.set_visible(true);
            win.set_minimized(false);
            win.focus_window();
        }
        self.tray_icon = None;
        self.occluded = false;
        if let Some(v) = &self.viewer {
            v.set_occluded(false);
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.surface_size = None;
        }
        self.force_full_redraw = true;
        self.request_redraw();
    }

    fn render(&mut self) {
        if self.occluded {
            return;
        }
        let Some(size) = self.window.as_ref().map(|w| w.inner_size()) else {
            return;
        };
        if size.width == 0 || size.height == 0 {
            return;
        }
        let win_w = size.width as usize;
        let win_h = size.height as usize;

        #[cfg(target_os = "macos")]
        {
            let Some(mut metal) = self.metal.take() else {
                return;
            };
            if self.viewer.is_some() {
                self.render_viewer_metal(&mut metal, win_w, win_h);
            } else {
                self.lobby_buf.resize(win_w * win_h, 0);
                let mut tmp = std::mem::take(&mut self.lobby_buf);
                self.render_lobby(&mut tmp, win_w, win_h);
                metal.present_lobby(&tmp, size.width, size.height);
                self.lobby_buf = tmp;
            }
            self.force_full_redraw = false;
            self.metal = Some(metal);
        }

        #[cfg(not(target_os = "macos"))]
        {
            let (Some(nw), Some(nh)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
                return;
            };
            let Some(mut surface) = self.surface.take() else {
                return;
            };
            let dims = (size.width, size.height);
            let resize_ok = if self.surface_size != Some(dims) {
                if surface.resize(nw, nh).is_ok() {
                    self.surface_size = Some(dims);
                    true
                } else {
                    false
                }
            } else {
                true
            };
            if resize_ok
                && let Ok(mut buffer) = surface.buffer_mut()
            {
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
    }

    fn render_lobby(&mut self, buf: &mut [u32], win_w: usize, win_h: usize) {
        self.hit_boxes.clear();
        if let Some(d) = &self.discovery {
            self.peers = d.peers_snapshot();
        }

        let s = self.ui_scale();
        let pad = 24 * s;
        let card_w = (win_w as i32 - pad * 2).max(280 * s);

        // Background
        buf.fill(0x000D_1117);

        // Top Header
        let header_h = 74 * s;
        fill_rect(buf, win_w, win_h, UiRect { x: 0, y: 0, w: win_w as i32, h: header_h }, 0x0015_1B24);
        fill_rect(buf, win_w, win_h, UiRect { x: 0, y: header_h - s, w: win_w as i32, h: s }, 0x0024_2E3D);

        draw_text(buf, win_w, win_h, pad, 16 * s, "LANBEAM", 0x00F8_FAFC, 2 * s);
        let sub_scale = (s + 1) / 2 + s / 2; // 1 on 1x, 2 on 2x
        let subtitle = format!("{}  |  {}:{}", self.hostname, self.local_ip, self.port);
        draw_text(buf, win_w, win_h, pad, 44 * s, &subtitle, 0x008B_9BB4, sub_scale.max(s));

        // Status pill on right of header
        let (pill_txt, pill_bg, pill_dot) = if self.host.is_some() {
            ("SHARING", 0x0014_3324, 0x0022_C55E)
        } else {
            ("READY", 0x001E_293B, 0x0038_BDF8)
        };
        let pill_w = text_width(pill_txt, s) + 34 * s;
        let pill_rect = UiRect {
            x: win_w as i32 - pad - pill_w,
            y: 23 * s,
            w: pill_w,
            h: 28 * s,
        };
        fill_rounded_rect(buf, win_w, win_h, pill_rect, 14 * s, pill_bg);
        fill_circle(buf, win_w, win_h, pill_rect.x + 14 * s, pill_rect.y + 14 * s, 4 * s, pill_dot);
        draw_text(buf, win_w, win_h, pill_rect.x + 24 * s, pill_rect.y + 10 * s, pill_txt, 0x00E2_E8F0, s);

        let mut y = header_h + 20 * s;

        // Share Card (Windows or --demo-share)
        if self.can_share {
            let sharing = self.host.is_some();
            let card_h = 84 * s;
            let card_rect = UiRect { x: pad, y, w: card_w, h: card_h };
            draw_rounded_border(buf, win_w, win_h, card_rect, 10 * s, s, 0x0026_3244, 0x0016_1D27);

            let btn_w = 166 * s;
            let btn_h = 42 * s;
            let btn_rect = UiRect { x: pad + 16 * s, y: y + 21 * s, w: btn_w, h: btn_h };
            let hovered = self.hovered_action == Some(HitAction::ToggleShare);
            let btn_color = if sharing {
                if hovered { 0x00EF_4444 } else { 0x00DC_2626 }
            } else if hovered {
                0x003B_82F6
            } else {
                0x0025_63EB
            };
            fill_rounded_rect(buf, win_w, win_h, btn_rect, 8 * s, btn_color);
            let btn_label = if sharing { "Stop Sharing" } else { "Start Sharing" };
            let lbl_x = btn_rect.x + (btn_w - text_width(btn_label, s)) / 2;
            draw_text(buf, win_w, win_h, lbl_x, btn_rect.y + 17 * s, btn_label, 0x00FF_FFFF, s);
            self.hit_boxes.push(HitBox { rect: btn_rect, action: HitAction::ToggleShare });

            let status_txt = match self.host.as_ref().map(|h| h.status()) {
                None | Some(HostStatus::Stopped) => "Standby (0% CPU until connected)".to_string(),
                Some(HostStatus::Listening) => "Broadcasting on LAN - ready for Mac".to_string(),
                Some(HostStatus::Streaming { viewer_addr, fps, kbps }) => {
                    format!("Live: {viewer_addr} | {fps} fps | {kbps} kbps")
                }
                Some(HostStatus::Error(e)) => format!("Error: {e}"),
            };
            draw_text(buf, win_w, win_h, btn_rect.x + btn_w + 18 * s, y + 38 * s, &status_txt, 0x00CB_D5E1, s);
            y += card_h + 20 * s;
        }

        // Discovered Devices Section
        draw_text(buf, win_w, win_h, pad, y + 7 * s, "DISCOVERED DEVICES", 0x0094_A3B8, s);
        let scan_w = 88 * s;
        let scan_rect = UiRect { x: win_w as i32 - pad - scan_w, y, w: scan_w, h: 26 * s };
        let scan_col = if self.hovered_action == Some(HitAction::ScanPeers) { 0x0033_4155 } else { 0x001E_293B };
        draw_rounded_border(buf, win_w, win_h, scan_rect, 6 * s, s, 0x0033_4155, scan_col);
        let scan_lbl_x = scan_rect.x + (scan_w - text_width("Scan LAN", s)) / 2;
        draw_text(buf, win_w, win_h, scan_lbl_x, scan_rect.y + 9 * s, "Scan LAN", 0x00E2_E8F0, s);
        self.hit_boxes.push(HitBox { rect: scan_rect, action: HitAction::ScanPeers });
        y += 34 * s;

        if self.peers.is_empty() {
            let empty_h = 84 * s;
            let empty_rect = UiRect { x: pad, y, w: card_w, h: empty_h };
            draw_rounded_border(buf, win_w, win_h, empty_rect, 10 * s, s, 0x0021_2B3A, 0x0013_1821);
            draw_text(
                buf,
                win_w,
                win_h,
                pad + 20 * s,
                y + 24 * s,
                "Searching LAN for shared Windows PCs...",
                0x0094_A3B8,
                s,
            );
            draw_text(
                buf,
                win_w,
                win_h,
                pad + 20 * s,
                y + 48 * s,
                "Open lanbeam on Windows 10 and click Start Sharing.",
                0x0064_748B,
                s,
            );
            y += empty_h + 22 * s;
        } else {
            for (idx, peer) in self.peers.iter().enumerate().take(4) {
                let row_h = 64 * s;
                let row_rect = UiRect { x: pad, y, w: card_w, h: row_h };
                let hovered = self.hovered_action == Some(HitAction::ConnectPeer(idx));
                let bg = if hovered { 0x001E_293B } else { 0x0016_1D27 };
                let border = if hovered { 0x003B_82F6 } else { 0x0026_3244 };
                draw_rounded_border(buf, win_w, win_h, row_rect, 10 * s, s, border, bg);

                fill_circle(buf, win_w, win_h, pad + 20 * s, y + 32 * s, 5 * s, 0x0022_C55E);
                draw_text(buf, win_w, win_h, pad + 36 * s, y + 16 * s, &peer.hostname, 0x00F8_FAFC, s);
                let info = format!("{}:{}  |  {}x{}", peer.ip, peer.port, peer.width, peer.height);
                draw_text(buf, win_w, win_h, pad + 36 * s, y + 38 * s, &info, 0x008B_9BB4, s);

                let c_w = 100 * s;
                let c_rect = UiRect { x: pad + card_w - c_w - 14 * s, y: y + 15 * s, w: c_w, h: 34 * s };
                fill_rounded_rect(buf, win_w, win_h, c_rect, 7 * s, if hovered { 0x0016_A34A } else { 0x0015_803D });
                let cx = c_rect.x + (c_w - text_width("Connect", s)) / 2;
                draw_text(buf, win_w, win_h, cx, c_rect.y + 13 * s, "Connect", 0x00FF_FFFF, s);

                self.hit_boxes.push(HitBox {
                    rect: row_rect,
                    action: HitAction::ConnectPeer(idx),
                });
                y += row_h + 10 * s;
            }
            y += 12 * s;
        }

        // Direct IP Connect
        draw_text(buf, win_w, win_h, pad, y, "DIRECT IP CONNECT", 0x0094_A3B8, s);
        y += 20 * s;
        let go_w = 112 * s;
        let input_w = (card_w - go_w - 10 * s).max(160 * s);
        let input_h = 40 * s;
        let input_rect = UiRect { x: pad, y, w: input_w, h: input_h };
        let input_border = if self.manual_focused {
            0x003B_82F6
        } else if self.hovered_action == Some(HitAction::FocusManualInput) {
            0x0047_5569
        } else {
            0x0026_3244
        };
        draw_rounded_border(buf, win_w, win_h, input_rect, 8 * s, s, input_border, 0x000A_0E14);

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
        let txt_x = input_rect.x + 14 * s;
        let txt_y = input_rect.y + 16 * s;
        draw_text(buf, win_w, win_h, txt_x, txt_y, display_ip, ip_col, s);
        if self.manual_focused {
            let caret_x = txt_x + text_width(&self.manual_addr, s) + 2 * s;
            fill_rect(buf, win_w, win_h, UiRect { x: caret_x, y: input_rect.y + 11 * s, w: 2 * s, h: 18 * s }, 0x0060_A5FA);
        }
        self.hit_boxes.push(HitBox {
            rect: input_rect,
            action: HitAction::FocusManualInput,
        });

        let go_rect = UiRect { x: pad + input_w + 10 * s, y, w: go_w, h: input_h };
        let go_col = if self.hovered_action == Some(HitAction::ConnectManual) { 0x003B_82F6 } else { 0x0025_63EB };
        fill_rounded_rect(buf, win_w, win_h, go_rect, 8 * s, go_col);
        let go_x = go_rect.x + (go_w - text_width("Connect", s)) / 2;
        draw_text(buf, win_w, win_h, go_x, go_rect.y + 16 * s, "Connect", 0x00FF_FFFF, s);
        self.hit_boxes.push(HitBox {
            rect: go_rect,
            action: HitAction::ConnectManual,
        });

        if let Some(err) = &self.status_error {
            let err_y = y + input_h + 14 * s;
            let err_rect = UiRect { x: pad, y: err_y, w: card_w, h: 36 * s };
            draw_rounded_border(buf, win_w, win_h, err_rect, 8 * s, s, 0x007F_1D1D, 0x002A_1215);
            draw_text(buf, win_w, win_h, err_rect.x + 14 * s, err_rect.y + 14 * s, err, 0x00FC_A5A5, s);
        }
    }

    #[cfg(target_os = "macos")]
    fn render_viewer_metal(
        &mut self,
        metal: &mut metal_presenter::MetalPresenter,
        win_w: usize,
        win_h: usize,
    ) {
        self.hit_boxes.clear();
        let Some(viewer) = &self.viewer else {
            return;
        };

        let force_full = self.force_full_redraw;
        let (src_w, src_h, fps, kbps, hostname, disconnected_err, video_frame) = {
            let Ok(mut fb) = viewer.fb.lock() else {
                return;
            };
            let disc = if !fb.connected {
                Some(fb.error.clone().unwrap_or_else(|| "Disconnected".to_string()))
            } else {
                None
            };
            let dirty = fb.dirty.take();
            let video_frame = if disc.is_none() && fb.video_active {
                fb.latest_video.clone()
            } else {
                None
            };
            if disc.is_none() && video_frame.is_none() {
                metal.upload_remote_dirty(
                    &fb.pixels,
                    fb.width as u32,
                    fb.height as u32,
                    dirty,
                    force_full,
                );
            }
            (
                fb.width as usize,
                fb.height as usize,
                fb.fps,
                fb.kbps,
                fb.hostname.clone(),
                disc,
                video_frame,
            )
        };

        if let Some(err) = disconnected_err {
            self.status_error = Some(err);
            self.disconnect_viewer();
            return;
        }

        let vp = compute_viewport(win_w, win_h, src_w, src_h, self.fit_to_window);
        let toolbar = if self.toolbar_visible {
            let s = self.ui_scale();
            let bar_h = (40 * s).min(win_h as i32).max(1) as usize;
            let hit_bar_y = (win_h as i32 - bar_h as i32).max(0);
            self.toolbar_buf.resize(win_w * bar_h, 0);
            draw_viewer_toolbar(
                &mut self.toolbar_buf,
                win_w,
                bar_h,
                0,
                hit_bar_y,
                s,
                self.map_cmd_to_ctrl,
                self.fit_to_window,
                src_w,
                src_h,
                fps,
                kbps,
                &hostname,
                &mut self.hit_boxes,
            );
            Some((self.toolbar_buf.as_slice(), win_w as u32, bar_h as u32))
        } else {
            None
        };

        if let Some(vf) = &video_frame {
            metal.present_viewer_nv12(vf, win_w as u32, win_h as u32, vp, toolbar);
        } else {
            metal.present_viewer(win_w as u32, win_h as u32, vp, toolbar);
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn render_viewer(&mut self, buf: &mut [u32], win_w: usize, win_h: usize) {
        self.hit_boxes.clear();
        let Some(viewer) = &self.viewer else {
            return;
        };

        let (src_w, src_h, fps, kbps, hostname, disconnected_err) = {
            let Ok(mut fb) = viewer.fb.lock() else {
                return;
            };
            fb.dirty = None;
            let disc = if !fb.connected {
                Some(fb.error.clone().unwrap_or_else(|| "Disconnected".to_string()))
            } else {
                None
            };

            let vp = compute_viewport(win_w, win_h, fb.width as usize, fb.height as usize, self.fit_to_window);
            let bg = 0x000A_0D12;
            fill_letterbox(buf, win_w, win_h, vp, bg);
            blit_scaled_xrgb(
                buf,
                win_w,
                win_h,
                &fb.pixels,
                fb.width as usize,
                fb.height as usize,
                vp,
                None,
            );
            (
                fb.width as usize,
                fb.height as usize,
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

        if self.toolbar_visible {
            let s = self.ui_scale();
            let bar_h = 40 * s;
            let bar_y = (win_h as i32 - bar_h).max(0);
            draw_viewer_toolbar(
                buf,
                win_w,
                win_h,
                bar_y,
                bar_y,
                s,
                self.map_cmd_to_ctrl,
                self.fit_to_window,
                src_w,
                src_h,
                fps,
                kbps,
                &hostname,
                &mut self.hit_boxes,
            );
        }
    }

    fn window_to_remote_xy(&self, wx: f64, wy: f64) -> Option<(u16, u16)> {
        let win = self.window.as_ref()?;
        let viewer = self.viewer.as_ref()?;
        let size = win.inner_size();
        let (fb_w, fb_h) = viewer.screen_size();
        let vp = compute_viewport(
            size.width as usize,
            size.height as usize,
            fb_w as usize,
            fb_h as usize,
            self.fit_to_window,
        );
        if vp.w <= 0 || vp.h <= 0 || fb_w == 0 || fb_h == 0 {
            return None;
        }
        let rx = (((wx as i32 - vp.x) as f64 / vp.w as f64) * fb_w as f64)
            .clamp(0.0, (fb_w - 1) as f64) as u16;
        let ry = (((wy as i32 - vp.y) as f64 / vp.h as f64) * fb_h as f64)
            .clamp(0.0, (fb_h - 1) as f64) as u16;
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
                self.release_all_remote_keys();
                self.map_cmd_to_ctrl = !self.map_cmd_to_ctrl;
                self.force_full_redraw = true;
                self.request_redraw();
            }
            HitAction::ToggleFit => {
                self.fit_to_window = !self.fit_to_window;
                self.force_full_redraw = true;
                self.request_redraw();
            }
            HitAction::SendWinSnip => {
                self.toolbar_visible = false;
                self.force_full_redraw = true;
                self.send_remote_shortcut(RemoteShortcut::WinSnip);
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
        let mut attrs = Window::default_attributes()
            .with_title("LanBeam")
            .with_inner_size(LogicalSize::new(560.0, 440.0))
            .with_min_inner_size(LogicalSize::new(460.0, 360.0));
        if let Ok(icon) = Icon::from_rgba(WINDOW_ICON_RGBA.to_vec(), 64, 64) {
            attrs = attrs.with_window_icon(Some(icon));
        }
        if let Ok(win) = event_loop.create_window(attrs) {
            let win = Arc::new(win);
            #[cfg(target_os = "macos")]
            if let Ok(presenter) = metal_presenter::MetalPresenter::new(&win) {
                self.window = Some(win);
                self.metal = Some(presenter);
                let caps_proxy = self.proxy.clone();
                platform::install_caps_lock_monitor(
                    Arc::clone(&self.shortcut_tap_active),
                    move |sc| {
                        let _ = caps_proxy.send_event(AppEvent::RemoteShortcut(sc));
                    },
                );
            }
            #[cfg(not(target_os = "macos"))]
            if let Ok(ctx) = Context::new(win.clone())
                && let Ok(surf) = Surface::new(&ctx, win.clone())
            {
                self.window = Some(win);
                self.surface = Some(surf);
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: AppEvent) {
        let _ = event_loop;
        #[cfg(target_os = "windows")]
        match event {
            AppEvent::TrayRestore => {
                self.restore_from_tray();
                return;
            }
            AppEvent::TrayQuit => {
                self.tray_icon = None;
                event_loop.exit();
                return;
            }
            _ => {}
        }
        #[cfg(target_os = "macos")]
        if let AppEvent::RemoteShortcut(sc) = event {
            if self.viewer.is_some() && self.window_focused {
                self.send_remote_shortcut(sc);
            }
            return;
        }
        if matches!(event, AppEvent::ViewerFrame) {
            self.apply_incoming_clipboard();
        }
        if self.occluded {
            return;
        }
        match event {
            AppEvent::ViewerFrame => {
                if self.viewer.is_some() {
                    self.request_redraw();
                }
            }
            AppEvent::DiscoveryUpdate | AppEvent::HostStatus => {
                if self.viewer.is_none() {
                    self.request_redraw();
                }
            }
            #[cfg(target_os = "macos")]
            AppEvent::RemoteShortcut(_) => {}
            #[cfg(target_os = "windows")]
            AppEvent::TrayRestore | AppEvent::TrayQuit => {}
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                #[cfg(target_os = "windows")]
                {
                    self.tray_icon = None;
                }
                event_loop.exit();
            }
            WindowEvent::Occluded(occluded) => {
                self.occluded = occluded;
                if let Some(v) = &self.viewer {
                    v.set_occluded(occluded);
                }
                if !occluded {
                    self.force_full_redraw = true;
                    self.request_redraw();
                }
            }
            WindowEvent::Resized(size) => {
                #[cfg(target_os = "windows")]
                if size.width == 0
                    && size.height == 0
                    && self
                        .window
                        .as_ref()
                        .and_then(|w| w.is_minimized())
                        .unwrap_or(false)
                {
                    self.hide_to_tray();
                    return;
                }
                #[cfg(target_os = "macos")]
                if let (Some(metal), Some(win)) = (&mut self.metal, &self.window) {
                    metal.resize(size.width, size.height, win.scale_factor());
                }
                #[cfg(not(target_os = "macos"))]
                {
                    let _ = size;
                    self.surface_size = None;
                }
                self.force_full_redraw = true;
                if !self.occluded {
                    self.request_redraw();
                }
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                #[cfg(target_os = "macos")]
                if let (Some(metal), Some(win)) = (&mut self.metal, &self.window) {
                    let size = win.inner_size();
                    metal.resize(size.width, size.height, win.scale_factor());
                }
                #[cfg(not(target_os = "macos"))]
                {
                    self.surface_size = None;
                }
                self.force_full_redraw = true;
                if !self.occluded {
                    self.request_redraw();
                }
            }
            WindowEvent::ModifiersChanged(mods) => {
                self.modifiers = mods.state();
                if self.viewer.is_some() {
                    let ctrl_wanted = self.modifiers.control_key()
                        || (self.map_cmd_to_ctrl && self.modifiers.super_key());
                    if !ctrl_wanted {
                        for vk in [0xA2u16, 0xA3u16] {
                            if self.held_remote_vks.remove(&vk)
                                && let Some(v) = &self.viewer
                            {
                                v.send_key(vk, false);
                            }
                        }
                    }
                }
            }
            WindowEvent::Focused(focused) => {
                self.window_focused = focused;
                self.update_shortcut_tap_active();
                if !focused {
                    self.release_all_remote_keys();
                } else if self.viewer.is_some() {
                    self.sync_local_clipboard_to_remote(false);
                }
            }
            WindowEvent::RedrawRequested => self.render(),
            WindowEvent::CursorMoved { position, .. } => {
                let px = position.x as i32;
                let py = position.y as i32;
                self.cursor_win_pos = (px, py);

                if self.viewer.is_some() {
                    let s = self.ui_scale();
                    let win_h = self
                        .window
                        .as_ref()
                        .map(|w| w.inner_size().height as i32)
                        .unwrap_or(0);
                    let show = if self.toolbar_visible {
                        py >= win_h - 42 * s
                    } else {
                        win_h > 0 && py >= win_h - 8 * s
                    };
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
                        if let Some(win) = &self.window {
                            let cursor = match next_hover {
                                Some(HitAction::FocusManualInput) => CursorIcon::Text,
                                Some(_) => CursorIcon::Pointer,
                                None => CursorIcon::Default,
                            };
                            win.set_cursor(cursor);
                        }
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
                    if let PhysicalKey::Code(code) = event.physical_key {
                        let pressed = event.state == ElementState::Pressed;
                        // Fallback shortcut translation if macOS system screenshot shortcuts are disabled.
                        if pressed
                            && self.modifiers.super_key()
                            && self.modifiers.shift_key()
                            && !self.modifiers.control_key()
                            && !self.modifiers.alt_key()
                        {
                            match code {
                                KeyCode::Digit4 => {
                                    self.send_remote_shortcut(RemoteShortcut::WinSnip);
                                    return;
                                }
                                KeyCode::Digit3 => {
                                    self.send_remote_shortcut(RemoteShortcut::PrintScreen);
                                    return;
                                }
                                _ => {}
                            }
                        }
                        // Ensure Mac clipboard (text or image) is pushed to Windows right before Ctrl+V.
                        if pressed
                            && code == KeyCode::KeyV
                            && (self.modifiers.super_key() || self.modifiers.control_key())
                        {
                            self.sync_local_clipboard_to_remote(false);
                        }
                        if let Some(vk) = platform::keycode_to_vk(code, self.map_cmd_to_ctrl) {
                            // If Cmd->Ctrl is active and Cmd is held, guarantee VK_LCONTROL is down
                            // before forwarding the shortcut key (guards against missed flagsChanged).
                            if pressed
                                && self.map_cmd_to_ctrl
                                && self.modifiers.super_key()
                                && vk != 0xA2
                                && vk != 0xA3
                                && !self.held_remote_vks.contains(&0xA2)
                                && !self.held_remote_vks.contains(&0xA3)
                                && let Some(v) = &self.viewer
                            {
                                self.held_remote_vks.insert(0xA2);
                                v.send_key(0xA2, true);
                            }
                            if pressed {
                                self.held_remote_vks.insert(vk);
                            } else {
                                self.held_remote_vks.remove(&vk);
                            }
                            if let Some(v) = &self.viewer {
                                v.send_key(vk, pressed);
                            }
                        }
                    }
                } else if event.state == ElementState::Pressed {
                    #[cfg(target_os = "macos")]
                    if self.modifiers.super_key()
                        && matches!(&event.logical_key, Key::Character(c) if c.eq_ignore_ascii_case("q"))
                    {
                        event_loop.exit();
                        return;
                    }
                    if !self.manual_focused {
                        return;
                    }
                    let paste = (self.modifiers.super_key() || self.modifiers.control_key())
                        && matches!(&event.logical_key, Key::Character(c) if c.eq_ignore_ascii_case("v"));
                    if paste {
                        if let Some(clip) = read_clipboard_ip() {
                            self.manual_addr = clip;
                            self.request_redraw();
                        }
                        return;
                    }
                    match &event.logical_key {
                        Key::Named(NamedKey::Backspace) => {
                            self.manual_addr.pop();
                            self.request_redraw();
                        }
                        Key::Named(NamedKey::Escape) => {
                            self.manual_addr.clear();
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

#[allow(clippy::too_many_arguments)]
fn draw_viewer_toolbar(
    buf: &mut [u32],
    buf_w: usize,
    buf_h: usize,
    draw_y: i32,
    hit_y: i32,
    s: i32,
    map_cmd_to_ctrl: bool,
    fit_to_window: bool,
    src_w: usize,
    src_h: usize,
    fps: u16,
    kbps: u32,
    hostname: &str,
    hit_boxes: &mut Vec<HitBox>,
) {
    let bar_h = 40 * s;
    fill_rect(buf, buf_w, buf_h, UiRect { x: 0, y: draw_y, w: buf_w as i32, h: bar_h }, 0x0015_1B24);
    fill_rect(buf, buf_w, buf_h, UiRect { x: 0, y: draw_y, w: buf_w as i32, h: s }, 0x0026_3244);

    let disc_draw = UiRect { x: 10 * s, y: draw_y + 6 * s, w: 104 * s, h: 28 * s };
    fill_rounded_rect(buf, buf_w, buf_h, disc_draw, 6 * s, 0x00DC_2626);
    draw_text(buf, buf_w, buf_h, disc_draw.x + 12 * s, disc_draw.y + 10 * s, "Disconnect", 0x00FF_FFFF, s);
    hit_boxes.push(HitBox {
        rect: UiRect { x: disc_draw.x, y: hit_y + 6 * s, w: disc_draw.w, h: disc_draw.h },
        action: HitAction::Disconnect,
    });

    let cmd_draw = UiRect { x: 122 * s, y: draw_y + 6 * s, w: 128 * s, h: 28 * s };
    fill_rounded_rect(buf, buf_w, buf_h, cmd_draw, 6 * s, if map_cmd_to_ctrl { 0x0025_63EB } else { 0x0033_4155 });
    let cmd_lbl = if map_cmd_to_ctrl { "Cmd->Ctrl: ON" } else { "Cmd->Ctrl: OFF" };
    draw_text(buf, buf_w, buf_h, cmd_draw.x + 10 * s, cmd_draw.y + 10 * s, cmd_lbl, 0x00FF_FFFF, s);
    hit_boxes.push(HitBox {
        rect: UiRect { x: cmd_draw.x, y: hit_y + 6 * s, w: cmd_draw.w, h: cmd_draw.h },
        action: HitAction::ToggleCmdCtrl,
    });

    let fit_draw = UiRect { x: 258 * s, y: draw_y + 6 * s, w: 68 * s, h: 28 * s };
    fill_rounded_rect(buf, buf_w, buf_h, fit_draw, 6 * s, 0x0033_4155);
    let fit_lbl = if fit_to_window { "Fit" } else { "1:1" };
    let fx = fit_draw.x + (fit_draw.w - text_width(fit_lbl, s)) / 2;
    draw_text(buf, buf_w, buf_h, fx, fit_draw.y + 10 * s, fit_lbl, 0x00FF_FFFF, s);
    hit_boxes.push(HitBox {
        rect: UiRect { x: fit_draw.x, y: hit_y + 6 * s, w: fit_draw.w, h: fit_draw.h },
        action: HitAction::ToggleFit,
    });

    let snip_draw = UiRect { x: 334 * s, y: draw_y + 6 * s, w: 64 * s, h: 28 * s };
    fill_rounded_rect(buf, buf_w, buf_h, snip_draw, 6 * s, 0x0033_4155);
    let sx = snip_draw.x + (snip_draw.w - text_width("Snip", s)) / 2;
    draw_text(buf, buf_w, buf_h, sx, snip_draw.y + 10 * s, "Snip", 0x00FF_FFFF, s);
    hit_boxes.push(HitBox {
        rect: UiRect { x: snip_draw.x, y: hit_y + 6 * s, w: snip_draw.w, h: snip_draw.h },
        action: HitAction::SendWinSnip,
    });

    let stats = format!("{hostname} | {src_w}x{src_h} | {fps} fps | {kbps} kbps");
    draw_text(buf, buf_w, buf_h, 412 * s, draw_y + 16 * s, &stats, 0x0094_A3B8, s);
}

fn read_clipboard_ip() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("pbpaste").output().ok()?;
        let s: String = String::from_utf8_lossy(&out.stdout)
            .trim()
            .chars()
            .filter(|c| c.is_ascii_digit() || *c == '.' || *c == ':')
            .take(24)
            .collect();
        if s.is_empty() { None } else { Some(s) }
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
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

    if args.iter().any(|a| a == "--bench-local") {
        bench::run_local_bench();
        return;
    }

    if let Some(pos) = args.iter().position(|a| a == "--bench") {
        let Some(raw) = args.get(pos + 1) else {
            eprintln!("Usage: lanbeam --bench <ip[:port]> [--seconds N]");
            std::process::exit(2);
        };
        let addr: SocketAddr = if let Ok(sa) = raw.parse::<SocketAddr>() {
            sa
        } else if let Ok(ip) = raw.parse::<IpAddr>() {
            SocketAddr::new(ip, port)
        } else {
            eprintln!("Invalid benchmark address: {raw}");
            std::process::exit(2);
        };
        let seconds = args
            .iter()
            .position(|a| a == "--seconds")
            .and_then(|i| args.get(i + 1))
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(10);
        if let Err(e) = bench::run_live_bench(addr, seconds) {
            eprintln!("Benchmark failed: {e}");
            std::process::exit(1);
        }
        return;
    }

    let mut event_loop_builder = EventLoop::<AppEvent>::with_user_event();
    #[cfg(target_os = "macos")]
    event_loop_builder.with_default_menu(false);
    let event_loop = event_loop_builder.build().unwrap();
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = event_loop.create_proxy();
    #[cfg(target_os = "windows")]
    {
        let tray_proxy = proxy.clone();
        tray_icon::TrayIconEvent::set_event_handler(Some(move |event| match event {
            tray_icon::TrayIconEvent::Click {
                button: tray_icon::MouseButton::Left,
                button_state: tray_icon::MouseButtonState::Up,
                ..
            }
            | tray_icon::TrayIconEvent::DoubleClick {
                button: tray_icon::MouseButton::Left,
                ..
            } => {
                let _ = tray_proxy.send_event(AppEvent::TrayRestore);
            }
            _ => {}
        }));
        let menu_proxy = proxy.clone();
        tray_icon::menu::MenuEvent::set_event_handler(Some(Arc::new(move |event| {
            match event.id.as_ref() {
                "show" => {
                    let _ = menu_proxy.send_event(AppEvent::TrayRestore);
                }
                "quit" => {
                    let _ = menu_proxy.send_event(AppEvent::TrayQuit);
                }
                _ => {}
            }
        })));
    }
    let mut app = App::new(proxy, demo_share, port);
    let _ = event_loop.run_app(&mut app);
}
