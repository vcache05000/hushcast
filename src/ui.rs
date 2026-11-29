use crate::audio::jitter::JitterMode;
use crate::auth::pairing::{DeviceSummary, PairingUiState};
use crate::config::{list_local_ips, set_start_with_windows, AppConfig, CodecKind};
use crate::engine::{EngineCommand, EngineSnapshot, EngineStatus, HushcastEngine};
use crate::logs::LogBuffer;
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, FontData, FontDefinitions, FontFamily,
    FontId, Layout, Margin, Mesh, Pos2, Rect, RichText, Sense, Shape, Stroke, StrokeKind, TextStyle,
    Vec2,
};
use qrcode::{EcLevel, QrCode};
use std::collections::HashSet;
use std::net::IpAddr;
use std::sync::mpsc as std_mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon as TrayIconData, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

#[cfg(windows)]
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetWindowLongPtrW, PeekMessageW, SetForegroundWindow, SetWindowLongPtrW,
    SetWindowPos, ShowWindow, TranslateMessage, GWL_EXSTYLE, MSG, PM_REMOVE, SWP_FRAMECHANGED,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE, SW_RESTORE,
    SW_SHOWNA, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
};

// ---------------------------------------------------------------------------
// Palette (taken from Hushcast-desktop-mockup.html)
// ---------------------------------------------------------------------------
const BG: Color32 = Color32::from_rgb(0x15, 0x18, 0x31);
const HEADER: Color32 = Color32::from_rgb(0x11, 0x14, 0x2a);
const CARD: Color32 = Color32::from_rgb(0x1a, 0x1e, 0x3c);
const FIELD: Color32 = Color32::from_rgb(0x0d, 0x10, 0x1e);
const PILL: Color32 = Color32::from_rgb(0x1d, 0x21, 0x42);
const LINE: Color32 = Color32::from_rgb(0x26, 0x2a, 0x4d);
const LINE2: Color32 = Color32::from_rgb(0x2d, 0x31, 0x56);
const LINE3: Color32 = Color32::from_rgb(0x3a, 0x40, 0x6e);
const INK: Color32 = Color32::from_rgb(0xec, 0xee, 0xfc);
const DIM: Color32 = Color32::from_rgb(0x8b, 0x90, 0xb8);
const DIM2: Color32 = Color32::from_rgb(0xa4, 0xa9, 0xcc);
const ACCENT: Color32 = Color32::from_rgb(0x9a, 0xa8, 0xff);
const OK: Color32 = Color32::from_rgb(0x5f, 0xd4, 0xa0);
const WARN: Color32 = Color32::from_rgb(0xf0, 0xb8, 0x66);
const PINK: Color32 = Color32::from_rgb(0xff, 0x8f, 0xa3);
const PINK_DARK: Color32 = Color32::from_rgb(0x7a, 0x3a, 0x52);
const TOGGLE_OFF: Color32 = Color32::from_rgb(0x33, 0x38, 0x63);
const DISABLED: Color32 = Color32::from_rgb(0x66, 0x6b, 0x92);
const MUTED_BG: Color32 = Color32::from_rgb(0x3a, 0x24, 0x38);
const DEVICE_CIRCLE: Color32 = Color32::from_rgb(0x22, 0x27, 0x58);
const ACTIVE_NAV: Color32 = Color32::from_rgb(0x2d, 0x31, 0x56);

const CONTENT_MAX: f32 = 400.0;
const SIDE_PAD: f32 = 16.0;
const MAX_VOLUME: f32 = 150.0;

// ---------------------------------------------------------------------------
// Fonts: Manrope (bundled) + Consolas when available
// ---------------------------------------------------------------------------
const FONT_REG: &str = "manrope-regular";
const FONT_MED: &str = "manrope-medium";
const FONT_SEMI: &str = "manrope-semibold";
const FONT_BOLD: &str = "manrope-bold";
const FONT_XBOLD: &str = "manrope-extrabold";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Weight {
    Regular,
    Medium,
    SemiBold,
    Bold,
    ExtraBold,
}

fn font(size: f32, weight: Weight) -> FontId {
    let family = match weight {
        Weight::Regular => FontFamily::Proportional,
        Weight::Medium => FontFamily::Name("manrope-medium".into()),
        Weight::SemiBold => FontFamily::Name("manrope-semibold".into()),
        Weight::Bold => FontFamily::Name("manrope-bold".into()),
        Weight::ExtraBold => FontFamily::Name("manrope-extrabold".into()),
    };
    FontId::new(size, family)
}

fn text(value: impl Into<String>, size: f32, weight: Weight, color: Color32) -> RichText {
    RichText::new(value).font(font(size, weight)).color(color)
}

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    for (name, bytes) in [
        (FONT_REG, &include_bytes!("../assets/fonts/Manrope-Regular.ttf")[..]),
        (FONT_MED, &include_bytes!("../assets/fonts/Manrope-Medium.ttf")[..]),
        (FONT_SEMI, &include_bytes!("../assets/fonts/Manrope-SemiBold.ttf")[..]),
        (FONT_BOLD, &include_bytes!("../assets/fonts/Manrope-Bold.ttf")[..]),
        (FONT_XBOLD, &include_bytes!("../assets/fonts/Manrope-ExtraBold.ttf")[..]),
    ] {
        fonts
            .font_data
            .insert(name.to_owned(), Arc::new(FontData::from_static(bytes)));
    }

    let default_fallbacks = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();

    for (family, primary) in [
        ("manrope-medium", FONT_MED),
        ("manrope-semibold", FONT_SEMI),
        ("manrope-bold", FONT_BOLD),
        ("manrope-extrabold", FONT_XBOLD),
    ] {
        let mut list = Vec::with_capacity(default_fallbacks.len() + 2);
        list.push(primary.to_owned());
        list.push(FONT_REG.to_owned());
        list.extend(default_fallbacks.iter().cloned());
        fonts
            .families
            .insert(FontFamily::Name(family.into()), list);
    }

    if let Some(list) = fonts.families.get_mut(&FontFamily::Proportional) {
        list.insert(0, FONT_REG.to_owned());
    }

    // Prefer Consolas for the log panel (mockup uses it); fall back to Hack.
    let windir = std::env::var_os("WINDIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("C:\\Windows"));
    if let Ok(bytes) = std::fs::read(windir.join("Fonts").join("consola.ttf")) {
        fonts.font_data.insert(
            "consolas".to_owned(),
            Arc::new(FontData::from_owned(bytes)),
        );
        if let Some(list) = fonts.families.get_mut(&FontFamily::Monospace) {
            list.insert(0, "consolas".to_owned());
        }
    }

    ctx.set_fonts(fonts);
}

// ---------------------------------------------------------------------------
// App state
// ---------------------------------------------------------------------------
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Screen {
    Home,
    Settings,
    Logs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrayVisual {
    Gray,
    Green,
    Blue,
    Amber,
    Red,
}

enum TrayAction {
    ToggleWindow,
    ToggleStream,
    ToggleMute,
    SetBufferMode(Option<JitterMode>),
    PairNewPhone,
    OpenWindow,
    ExitApp,
}

struct TrayHandle {
    tx: std_mpsc::Sender<TrayCommand>,
}

impl TrayHandle {
    fn send(&self, cmd: TrayCommand) {
        let _ = self.tx.send(cmd);
    }
}

enum TrayCommand {
    SetVisual(TrayVisual),
    SetTooltip(String),
    SetToggleText(String),
    SetMuteText(String),
    Exit,
}

struct SettingsDraft {
    port_str: String,
    ca_port_str: String,
    max_clients: usize,
    capture_buffer_ms_str: String,
    disconnect_hold_str: String,
    bind_choice: Option<IpAddr>,
    start_with_windows: bool,
    start_minimized: bool,
    close_to_tray: bool,
    auto_start_streaming: bool,
    error: Option<String>,
    needs_restart: bool,
}

impl SettingsDraft {
    fn from_cfg(cfg: &AppConfig) -> Self {
        Self {
            port_str: cfg.port.to_string(),
            ca_port_str: cfg.ca_port.unwrap_or(8080).to_string(),
            max_clients: cfg.max_clients.clamp(1, 8),
            capture_buffer_ms_str: cfg.capture_buffer_ms.to_string(),
            disconnect_hold_str: cfg.disconnect_hold_secs.to_string(),
            bind_choice: if cfg.bind_explicit { Some(cfg.bind_ip) } else { None },
            start_with_windows: cfg.start_with_windows,
            start_minimized: cfg.start_minimized,
            close_to_tray: cfg.close_to_tray,
            auto_start_streaming: cfg.auto_start_streaming,
            error: None,
            needs_restart: false,
        }
    }
}

pub fn run_gui(cfg: AppConfig, engine: HushcastEngine, logs: LogBuffer) -> eframe::Result<()> {
    let start_minimized = cfg.start_minimized;
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([420.0, 820.0])
        .with_min_inner_size([380.0, 640.0])
        // Keep the window technically visible so eframe keeps processing tray actions.
        // "Hidden to tray" moves it far off-screen and removes its taskbar button.
        .with_visible(true)
        .with_icon(app_icon())
        .with_title("Hushcast");
    if start_minimized {
        viewport = viewport.with_position([-32000.0, -32000.0]);
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "Hushcast",
        options,
        Box::new(move |cc| {
            configure_style(&cc.egui_ctx);
            Ok(Box::new(HushcastApp::new(cc, cfg, engine, logs)))
        }),
    )
}

fn configure_style(ctx: &egui::Context) {
    install_fonts(ctx);

    // egui otherwise follows the OS light/dark preference and would overwrite our style.
    ctx.set_theme(egui::ThemePreference::Dark);

    let mut style = (*ctx.style()).clone();
    style.visuals = egui::Visuals::dark();
    style.visuals.panel_fill = BG;
    style.visuals.window_fill = CARD;
    style.visuals.extreme_bg_color = FIELD;
    style.visuals.window_stroke = Stroke::new(1.0_f32, LINE);
    style.visuals.window_corner_radius = CornerRadius::same(18);
    style.visuals.menu_corner_radius = CornerRadius::same(12);
    style.visuals.override_text_color = Some(INK);

    style.visuals.widgets.noninteractive.bg_fill = CARD;
    style.visuals.widgets.noninteractive.weak_bg_fill = CARD;
    style.visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, INK);
    style.visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, LINE);
    style.visuals.widgets.noninteractive.corner_radius = CornerRadius::same(9);

    style.visuals.widgets.inactive.bg_fill = FIELD;
    style.visuals.widgets.inactive.weak_bg_fill = FIELD;
    style.visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, LINE);
    style.visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, INK);
    style.visuals.widgets.inactive.corner_radius = CornerRadius::same(9);

    style.visuals.widgets.hovered.bg_fill = DEVICE_CIRCLE;
    style.visuals.widgets.hovered.weak_bg_fill = DEVICE_CIRCLE;
    style.visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, LINE3);
    style.visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, INK);
    style.visuals.widgets.hovered.corner_radius = CornerRadius::same(9);

    style.visuals.widgets.active.bg_fill = Color32::from_rgb(0x2d, 0x33, 0x5c);
    style.visuals.widgets.active.weak_bg_fill = Color32::from_rgb(0x2d, 0x33, 0x5c);
    style.visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, LINE3);
    style.visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, INK);
    style.visuals.widgets.active.corner_radius = CornerRadius::same(9);

    style.visuals.selection.bg_fill = ACCENT.gamma_multiply(0.35);
    style.visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT);

    style.spacing.item_spacing = Vec2::new(8.0, 8.0);
    style.spacing.button_padding = Vec2::new(10.0, 6.0);
    style.spacing.interact_size = Vec2::new(40.0, 32.0);
    style.spacing.scroll.bar_width = 6.0;

    style.text_styles.insert(TextStyle::Body, font(13.0, Weight::Regular));
    style.text_styles.insert(TextStyle::Button, font(13.0, Weight::SemiBold));
    style.text_styles.insert(TextStyle::Small, font(11.0, Weight::Regular));
    style.text_styles.insert(TextStyle::Heading, font(20.0, Weight::ExtraBold));
    style.text_styles.insert(
        TextStyle::Monospace,
        FontId::new(12.0, FontFamily::Monospace),
    );

    ctx.set_style(style);
}

// ---------------------------------------------------------------------------
// Main app
// ---------------------------------------------------------------------------
struct HushcastApp {
    cfg: AppConfig,
    engine: HushcastEngine,
    snap: Arc<EngineSnapshot>,
    screen: Screen,
    hidden_to_tray: bool,
    last_window_pos: Option<egui::Pos2>,
    // While starting minimized, keep re-applying the off-screen position and
    // taskbar removal so winit/shell startup timing cannot undo it.
    tray_sync_until: Option<Instant>,
    exiting: bool,

    // Pairing panel
    pairing_open: bool,
    ca_expanded: bool,
    ca_started_at: Option<Instant>,
    pair_notice: Option<(String, Instant)>,
    capture_excluded: bool,

    // Devices
    confirm_forget_id: Option<String>,
    confirm_forget_all: bool,
    confirm_reset_settings: bool,
    device_details_open: HashSet<String>,

    // Logs
    logs: LogBuffer,
    log_query: String,
    log_follow: bool,
    log_notice: Option<(String, Instant)>,

    // Settings
    draft: SettingsDraft,
    local_ips: Vec<IpAddr>,

    // Tray
    tray: Option<TrayHandle>,
    tray_rx: std_mpsc::Receiver<TrayAction>,
    last_tray_visual: Option<TrayVisual>,
    last_tray_tooltip: String,
    last_tray_toggle_text: String,
    last_tray_mute_text: String,
    hwnd: Option<isize>,
}

impl HushcastApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        mut cfg: AppConfig,
        engine: HushcastEngine,
        logs: LogBuffer,
    ) -> Self {
        let snap = engine.snapshot();
        let hwnd = extract_hwnd(cc);
        let start_minimized = cfg.start_minimized;
        if let Some(hwnd) = hwnd {
            set_dark_titlebar(hwnd);
        }
        let (tray_tx, tray_rx) = std_mpsc::channel();
        let tray = build_tray(&cc.egui_ctx, tray_tx);

        // Lock mode was removed from the desktop UI; keep phones free to change modes.
        if cfg.lock_buffer_mode {
            cfg.lock_buffer_mode = false;
            let _ = cfg.save();
            engine.send(EngineCommand::SetLockBufferMode(false));
        }

        // Background wake thread so UI updates at ~10 Hz even while open or tray-active.
        let ctx_wake = cc.egui_ctx.clone();
        let mut snap_rx = engine.subscribe();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build();
            if let Ok(rt) = rt {
                rt.block_on(async move {
                    while snap_rx.changed().await.is_ok() {
                        ctx_wake.request_repaint();
                    }
                });
            }
        });

        let draft = SettingsDraft::from_cfg(&cfg);
        let local_ips = list_local_ips();

        Self {
            cfg,
            engine,
            snap,
            screen: Screen::Home,
            hidden_to_tray: start_minimized,
            last_window_pos: None,
            tray_sync_until: if start_minimized {
                Some(Instant::now() + std::time::Duration::from_secs(3))
            } else {
                None
            },
            exiting: false,
            pairing_open: false,
            ca_expanded: false,
            ca_started_at: None,
            pair_notice: None,
            capture_excluded: false,
            confirm_forget_id: None,
            confirm_forget_all: false,
            confirm_reset_settings: false,
            device_details_open: HashSet::new(),
            logs,
            log_query: String::new(),
            log_follow: true,
            log_notice: None,
            draft,
            local_ips,
            tray: Some(tray),
            tray_rx,
            last_tray_visual: None,
            last_tray_tooltip: String::new(),
            last_tray_toggle_text: String::new(),
            last_tray_mute_text: String::new(),
            hwnd,
        }
    }

    fn set_tray_hidden(&mut self, ctx: &egui::Context, hidden: bool) {
        if hidden == self.hidden_to_tray {
            return;
        }
        if hidden {
            if let Some(rect) = ctx.input(|i| i.viewport().outer_rect) {
                if rect.min.x > -10_000.0 {
                    self.last_window_pos = Some(rect.min);
                }
            }
            if let Some(hwnd) = self.hwnd {
                // Move off-screen; the window stays alive so the tray keeps working.
                // Also drop its taskbar button so it looks closed.
                move_window_offscreen(hwnd);
                set_taskbar_visible(hwnd, false);
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
                    -32_000.0, -32_000.0,
                )));
            }
        } else {
            let pos = self.last_window_pos.unwrap_or_else(|| {
                let monitor = ctx
                    .input(|i| i.viewport().monitor_size)
                    .unwrap_or(egui::vec2(1920.0, 1080.0));
                let size = ctx
                    .input(|i| i.viewport().outer_rect.map(|r| r.size()))
                    .unwrap_or(egui::vec2(420.0, 820.0));
                egui::pos2(
                    ((monitor.x - size.x) * 0.5).max(0.0),
                    ((monitor.y - size.y) * 0.35).max(0.0),
                )
            });
            if let Some(hwnd) = self.hwnd {
                // Re-add the taskbar button before bringing the window back.
                set_taskbar_visible(hwnd, true);
                move_window_to(hwnd, pos);
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(pos));
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
        }
        self.hidden_to_tray = hidden;
        ctx.request_repaint();
    }

    fn open_pairing_panel(&mut self) {
        self.pairing_open = true;
        self.engine.send(EngineCommand::OpenPairing);
        self.set_capture_exclusion(true);
    }

    fn close_pairing_panel(&mut self) {
        self.pairing_open = false;
        self.ca_expanded = false;
        self.ca_started_at = None;
        self.engine.send(EngineCommand::StopCaSetup);
        self.engine.send(EngineCommand::ClosePairing);
        self.set_capture_exclusion(false);
    }

    fn set_capture_exclusion(&mut self, exclude: bool) {
        if self.capture_excluded == exclude {
            return;
        }
        if let Some(hwnd) = self.hwnd {
            set_window_capture_excluded(hwnd, exclude);
            self.capture_excluded = exclude;
        }
    }

    fn set_default_buffer_mode(&mut self, mode: Option<JitterMode>) {
        self.cfg.default_buffer_mode = mode;
        if mode.is_none() && self.cfg.lock_buffer_mode {
            self.cfg.lock_buffer_mode = false;
            self.engine.send(EngineCommand::SetLockBufferMode(false));
        }
        let _ = self.cfg.save();
        self.engine.send(EngineCommand::SetDefaultBufferMode(mode));
    }

    fn pick_buffer_mode(&mut self, mode: JitterMode) {
        self.cfg.default_buffer_mode = Some(mode);
        self.cfg.lock_buffer_mode = false;
        let _ = self.cfg.save();
        self.engine.send(EngineCommand::SetDefaultBufferMode(Some(mode)));
        self.engine.send(EngineCommand::SetLockBufferMode(false));
        self.engine.send(EngineCommand::ApplyBufferMode(mode));
    }

    fn pick_codec(&mut self, codec: CodecKind) {
        if self.cfg.codec == codec {
            return;
        }
        self.cfg.codec = codec;
        let _ = self.cfg.save();
        self.engine.send(EngineCommand::SetPreferredCodec(codec));
        self.engine.send(EngineCommand::ApplyCodecNow);
    }

    fn toggle_stream(&mut self) {
        if matches!(self.snap.status, EngineStatus::Stopped | EngineStatus::Error { .. }) {
            self.engine.send(EngineCommand::StartStreaming(self.cfg.clone()));
        } else {
            self.engine.send(EngineCommand::StopStreaming);
        }
    }

    fn process_tray_actions(&mut self, ctx: &egui::Context) {
        while let Ok(action) = self.tray_rx.try_recv() {
            match action {
                TrayAction::ToggleWindow => {
                    self.set_tray_hidden(ctx, !self.hidden_to_tray);
                }
                TrayAction::ToggleStream => self.toggle_stream(),
                TrayAction::ToggleMute => {
                    self.cfg.muted = !self.cfg.muted;
                    let _ = self.cfg.save();
                    self.engine.send(EngineCommand::SetMuted(self.cfg.muted));
                }
                TrayAction::SetBufferMode(mode) => {
                    self.set_default_buffer_mode(mode);
                    if let Some(mode) = mode {
                        self.engine.send(EngineCommand::ApplyBufferMode(mode));
                    }
                }
                TrayAction::PairNewPhone => {
                    self.screen = Screen::Settings;
                    self.set_tray_hidden(ctx, false);
                    self.open_pairing_panel();
                }
                TrayAction::OpenWindow => {
                    self.set_tray_hidden(ctx, false);
                }
                TrayAction::ExitApp => {
                    self.exiting = true;
                    self.set_capture_exclusion(false);
                    self.engine.send(EngineCommand::Shutdown);
                    if let Some(tray) = self.tray.take() {
                        tray.send(TrayCommand::Exit);
                    }
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
    }

    fn update_tray_state(&mut self) {
        let visual = match &self.snap.status {
            EngineStatus::Stopped => TrayVisual::Gray,
            EngineStatus::Error { .. } => TrayVisual::Red,
            EngineStatus::Starting => TrayVisual::Green,
            EngineStatus::Running => {
                if self.snap.silence_secs >= 3.0 {
                    TrayVisual::Amber
                } else {
                    TrayVisual::Green
                }
            }
            EngineStatus::Streaming(_) => {
                if self.snap.silence_secs >= 3.0 {
                    TrayVisual::Amber
                } else {
                    TrayVisual::Blue
                }
            }
        };
        let tooltip = format!(
            "Hushcast — {} ({} phone{})",
            status_text(&self.snap.status),
            self.snap.active_clients,
            if self.snap.active_clients == 1 { "" } else { "s" }
        );
        let toggle_text = if matches!(self.snap.status, EngineStatus::Stopped | EngineStatus::Error { .. })
        {
            "Start streaming"
        } else {
            "Stop streaming"
        };
        let mute_text = if self.cfg.muted { "Unmute" } else { "Mute" };

        if let Some(tray) = &self.tray {
            if self.last_tray_visual != Some(visual) {
                self.last_tray_visual = Some(visual);
                tray.send(TrayCommand::SetVisual(visual));
            }
            if self.last_tray_tooltip != tooltip {
                self.last_tray_tooltip = tooltip.clone();
                tray.send(TrayCommand::SetTooltip(tooltip));
            }
            if self.last_tray_toggle_text != toggle_text {
                self.last_tray_toggle_text = toggle_text.to_string();
                tray.send(TrayCommand::SetToggleText(toggle_text.to_string()));
            }
            if self.last_tray_mute_text != mute_text {
                self.last_tray_mute_text = mute_text.to_string();
                tray.send(TrayCommand::SetMuteText(mute_text.to_string()));
            }
        }
    }
}

impl eframe::App for HushcastApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.snap = self.engine.snapshot();
        self.process_tray_actions(ctx);

        // Starting minimized: winit may still position/show the window after
        // creation, so keep the window off-screen and its taskbar button gone
        // for a short startup window.
        if let Some(until) = self.tray_sync_until {
            if Instant::now() < until {
                if let Some(hwnd) = self.hwnd {
                    if self.hidden_to_tray {
                        move_window_offscreen(hwnd);
                        set_taskbar_visible(hwnd, false);
                    }
                }
                ctx.request_repaint_after(std::time::Duration::from_millis(150));
            } else {
                self.tray_sync_until = None;
            }
        }

        if ctx.input(|i| i.viewport().close_requested()) && !self.exiting {
            if self.cfg.close_to_tray {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.set_tray_hidden(ctx, true);
            } else {
                self.exiting = true;
                self.set_capture_exclusion(false);
                self.engine.send(EngineCommand::Shutdown);
                if let Some(tray) = self.tray.take() {
                    tray.send(TrayCommand::Exit);
                }
            }
        }

        let now = Instant::now();

        // Auto-stop CA server after 10 minutes
        if let Some(started) = self.ca_started_at {
            if started.elapsed().as_secs() >= 600 {
                self.ca_expanded = false;
                self.ca_started_at = None;
                self.engine.send(EngineCommand::StopCaSetup);
            }
        }

        // Auto-close pairing panel when paired
        if self.pairing_open {
            if let PairingUiState::Paired { name } = &self.snap.pairing_ui {
                let msg = format!("Paired: {name}");
                self.pair_notice = Some((msg, now));
                self.close_pairing_panel();
            }
        }

        self.update_tray_state();

        if self.screen != Screen::Logs {
            self.render_header(ctx);
            self.render_nav(ctx);
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG))
            .show(ctx, |ui| match self.screen {
                Screen::Home => self.render_home(ctx, ui),
                Screen::Settings => self.render_settings(ui),
                Screen::Logs => self.render_logs(ctx, ui),
            });

        if self.pairing_open {
            self.render_pairing_modal(ctx);
        }
        self.render_confirmations(ctx);

        if self.screen == Screen::Home && stream_is_live(&self.snap.status) {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
    }
}

// ---------------------------------------------------------------------------
// Header + bottom navigation
// ---------------------------------------------------------------------------
impl HushcastApp {
    fn render_header(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("header")
            .exact_height(54.0)
            .frame(egui::Frame::new().fill(HEADER))
            .show(ctx, |ui| {
                let rect = ui.max_rect();
                ui.painter()
                    .hline(rect.x_range(), rect.bottom() - 0.5, Stroke::new(1.0_f32, LINE));

                // 12 px top + 30 px content + 12 px bottom inside the 54 px header.
                ui.add_space(12.0);
                content_row(ui, 30.0, |ui| {
                    logo(ui, 30.0);
                    ui.add_space(9.0);
                    ui.label(text("Hushcast", 16.0, Weight::ExtraBold, INK));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        status_pill(
                            ui,
                            &self.snap.status,
                            self.snap.active_clients,
                            self.snap.max_clients,
                        );
                    });
                });
            });
    }

    fn render_nav(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("nav")
            .exact_height(56.0)
            .frame(egui::Frame::new().fill(HEADER))
            .show(ctx, |ui| {
                let rect = ui.max_rect();
                ui.painter()
                    .hline(rect.x_range(), rect.top() + 0.5, Stroke::new(1.0_f32, LINE));

                content_row(ui, 56.0, |ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    let half = ui.available_width() * 0.5;
                    if nav_item(ui, half, "Home", NavIcon::Home, self.screen == Screen::Home) {
                        self.screen = Screen::Home;
                    }
                    if nav_item(
                        ui,
                        half,
                        "Settings",
                        NavIcon::Settings,
                        self.screen == Screen::Settings,
                    ) {
                        self.screen = Screen::Settings;
                    }
                });
            });
    }

    // -----------------------------------------------------------------------
    // Home
    // -----------------------------------------------------------------------
    fn render_home(&mut self, _ctx: &egui::Context, ui: &mut egui::Ui) {
        let central_h = ui.available_height();

        // Match the client page's broad, very subtle green wash.
        let full = ui.max_rect();
        radial_glow(
            ui.painter(),
            Pos2::new(full.center().x, full.top() + full.height() * 0.30),
            480.0,
            400.0,
            Color32::from_rgba_unmultiplied(95, 212, 160, 6),
            0.70,
        );

        content_column(ui, |ui| {
            // Center the orb/hint/card group like the phone client.
            let top = ((central_h - 513.0) * 0.5).max(12.0);
            ui.add_space(top);

            let running = stream_is_live(&self.snap.status);
            ui.vertical_centered(|ui| {
                if orb_stage(ui, running) {
                    self.toggle_stream();
                }
            });
            ui.add_space(26.0);
            ui.vertical_centered(|ui| {
                ui.label(text(
                    if running { "Click to stop" } else { "Click to start" },
                    14.0,
                    Weight::Medium,
                    DIM,
                ));
            });
            ui.add_space(24.0);

            if let EngineStatus::Error { code, message } = &self.snap.status {
                let code = code.clone();
                let message = message.clone();
                let mut open_settings = false;
                card(ui, |ui| {
                    ui.label(text(format!("[{code}] {message}"), 12.0, Weight::Regular, PINK));
                    ui.add_space(6.0);
                    if outline_button(ui, "Open Settings", 130.0, 30.0, INK, LINE3, true) {
                        open_settings = true;
                    }
                });
                if open_settings {
                    self.screen = Screen::Settings;
                }
                ui.add_space(12.0);
            }

            card(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 12.0);

                self.home_volume(ui);
                self.home_buffer(ui);
                self.home_codec(ui);
            });

            ui.add_space(20.0);
        });
    }

    fn home_volume(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(text("Volume", 12.0, Weight::Regular, DIM));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let label = if self.cfg.muted {
                    "Muted".to_string()
                } else {
                    format!("{}%", self.cfg.volume_pct)
                };
                ui.label(text(label, 12.0, Weight::Bold, INK));
            });
        });

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            if mute_button(ui, self.cfg.muted) {
                self.cfg.muted = !self.cfg.muted;
                let _ = self.cfg.save();
                self.engine.send(EngineCommand::SetMuted(self.cfg.muted));
            }
            let resp = volume_slider(ui, &mut self.cfg.volume_pct, self.cfg.muted);
            if resp.changed() {
                if self.cfg.muted {
                    self.cfg.muted = false;
                    self.engine.send(EngineCommand::SetMuted(false));
                }
                self.engine.send(EngineCommand::SetVolume(self.cfg.volume_pct));
            }
            if resp.drag_stopped() || resp.clicked() {
                let _ = self.cfg.save();
            }
        });
    }

    fn home_buffer(&mut self, ui: &mut egui::Ui) {
        ui.vertical(|ui| {
            ui.label(text("Buffer", 12.0, Weight::Regular, DIM));
            ui.add_space(2.0);

            let selected = self
                .snap
                .client_buffer_mode
                .or(self.cfg.default_buffer_mode)
                .unwrap_or(JitterMode::Auto);
            let gap = 6.0;
            let chip_w = (ui.available_width() - gap * 3.0) / 4.0;
            let mut picked: Option<JitterMode> = None;

            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for chip in MODE_CHIPS {
                    if mode_chip(
                        ui,
                        chip_w,
                        42.0,
                        chip.name,
                        chip.sub,
                        selected == chip.mode,
                    ) {
                        picked = Some(chip.mode);
                    }
                }
            });

            if let Some(mode) = picked {
                self.pick_buffer_mode(mode);
            }
        });
    }

    fn home_codec(&mut self, ui: &mut egui::Ui) {
        ui.vertical(|ui| {
            ui.label(text("Codec", 12.0, Weight::Regular, DIM));
            ui.add_space(2.0);

            let gap = 6.0;
            let chip_w = (ui.available_width() - gap) / 2.0;
            let mut picked: Option<CodecKind> = None;

            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                if codec_chip(
                    ui,
                    chip_w,
                    32.0,
                    "Opus",
                    self.cfg.codec == CodecKind::Opus,
                ) {
                    picked = Some(CodecKind::Opus);
                }
                if codec_chip(
                    ui,
                    chip_w,
                    32.0,
                    "PCM",
                    self.cfg.codec == CodecKind::Pcm,
                ) {
                    picked = Some(CodecKind::Pcm);
                }
            });

            if let Some(codec) = picked {
                self.pick_codec(codec);
            }
        });
    }

    // -----------------------------------------------------------------------
    // Settings
    // -----------------------------------------------------------------------
    fn render_settings(&mut self, ui: &mut egui::Ui) {
        // The scroll area must live directly in the panel so its viewport height is bounded.
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let avail = ui.available_width();
                let width = (avail - SIDE_PAD * 2.0).min(CONTENT_MAX);
                let pad = ((avail - width) * 0.5).max(0.0);

                ui.horizontal(|ui| {
                    ui.add_space(pad);
                    ui.vertical(|ui| {
                        ui.set_width(width);
                        ui.add_space(16.0);
                        self.settings_phones(ui);
                        separator(ui);
                        self.settings_audio(ui);
                        separator(ui);
                        self.settings_general(ui);
                        separator(ui);
                        self.settings_network(ui);

                        ui.add_space(16.0);

                        if let Some(err) = &self.draft.error {
                            ui.label(text(err.clone(), 12.0, Weight::Regular, PINK));
                            ui.add_space(8.0);
                        }

                        if accent_button(ui, "Apply settings", 38.0) {
                            self.apply_settings();
                        }

                        ui.add_space(6.0);
                        section_line(ui);
                        if link_row(ui, "View logs", true, INK) {
                            self.screen = Screen::Logs;
                        }
                        if link_row(ui, "Open config folder", true, INK) {
                            let _ = std::process::Command::new("explorer")
                                .arg(&self.cfg.config_dir)
                                .spawn();
                        }
                        if link_row(ui, "Reset settings", false, PINK) {
                            self.confirm_reset_settings = true;
                        }

                        ui.add_space(20.0);
                    });
                });
            });
    }

    fn settings_phones(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(text("Phones", 12.0, Weight::Regular, DIM));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(text(
                    format!(
                        "{} of {} slots in use",
                        self.snap.active_clients, self.snap.max_clients
                    ),
                    12.0,
                    Weight::Regular,
                    DIM,
                ));
            });
        });
        ui.add_space(8.0);

        if accent_button(ui, "Pair new phone", 38.0) {
            self.open_pairing_panel();
        }

        if let Some((msg, at)) = &self.pair_notice {
            if at.elapsed().as_secs() < 6 {
                ui.add_space(6.0);
                ui.label(text(msg.clone(), 12.0, Weight::Regular, OK));
            }
        }

        ui.add_space(6.0);

        if self.snap.devices.is_empty() {
            ui.label(text("No phones paired yet.", 12.0, Weight::Regular, DIM));
            ui.add_space(8.0);
        }

        let devices = self.snap.devices.clone();
        for d in devices.iter() {
            let is_open = self.device_details_open.contains(&d.client_id);
            if device_row(ui, d, is_open) {
                if is_open {
                    self.device_details_open.remove(&d.client_id);
                } else {
                    self.device_details_open.insert(d.client_id.clone());
                }
            }

            if is_open {
                let mut disconnect = false;
                let mut forget = false;
                device_details(ui, d, &mut disconnect, &mut forget);
                if disconnect {
                    self.engine
                        .send(EngineCommand::DisconnectDevice(d.client_id.clone()));
                }
                if forget {
                    self.confirm_forget_id = Some(d.client_id.clone());
                }
                ui.add_space(8.0);
            }
            section_line(ui);
            ui.add_space(6.0);
        }

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let any_active = self.snap.devices.iter().any(|d| d.active);
            if text_action(ui, "Disconnect all", any_active, DISABLED) {
                self.engine.send(EngineCommand::DisconnectAll);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if !self.snap.devices.is_empty() && text_action(ui, "Forget all", true, PINK) {
                    self.confirm_forget_all = true;
                }
            });
        });
    }

    fn settings_audio(&mut self, ui: &mut egui::Ui) {
        section_label(ui, "Audio");
        ui.add_space(8.0);

        ui.label(text("Output device", 13.0, Weight::SemiBold, INK));
        ui.add_space(5.0);

        let current_label = self
            .cfg
            .device
            .clone()
            .unwrap_or_else(|| format!("Default (follows Windows) — {}", self.snap.active_device_name));
        let current_label = truncate_chars(&current_label, 46);
        let full_width = ui.available_width();
        ui.scope(|ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
            egui::ComboBox::from_id_salt("settings_device")
                .selected_text(text(current_label, 13.0, Weight::Regular, INK))
                .width(full_width)
                .show_ui(ui, |ui| {
                    self.engine.send(EngineCommand::RefreshDevices);
                    let is_default = self.cfg.device.is_none();
                    if ui
                        .selectable_label(
                            is_default,
                            text("Default (follows Windows)", 13.0, Weight::Regular, INK),
                        )
                        .clicked()
                    {
                        self.cfg.device = None;
                        let _ = self.cfg.save();
                        self.engine.send(EngineCommand::SetDevice(None));
                    }
                    for d in self.snap.available_devices.iter() {
                        let sel = self.cfg.device.as_deref() == Some(d.name.as_str());
                        if ui
                            .selectable_label(
                                sel,
                                text(
                                    format!("{} ({} Hz)", d.name, d.sample_rate),
                                    13.0,
                                    Weight::Regular,
                                    INK,
                                ),
                            )
                            .clicked()
                        {
                            self.cfg.device = Some(d.name.clone());
                            let _ = self.cfg.save();
                            self.engine
                                .send(EngineCommand::SetDevice(Some(d.name.clone())));
                        }
                    }
                });
        });

        if let Some(sel) = &self.cfg.device {
            if !self.snap.available_devices.iter().any(|d| &d.name == sel) {
                ui.add_space(4.0);
                ui.label(text(
                    format!("Selected device '{sel}' is unavailable."),
                    11.5,
                    Weight::Regular,
                    WARN,
                ));
            }
        }

        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(text("Capture buffer (ms)", 13.0, Weight::SemiBold, INK));
                ui.label(text(
                    "Restart streaming to apply",
                    11.0,
                    Weight::Medium,
                    WARN,
                ));
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if field_u16(ui, &mut self.draft.capture_buffer_ms_str, 80.0) {
                    self.draft.needs_restart = true;
                }
            });
        });

        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.label(text("Disconnect hold (s)", 13.0, Weight::SemiBold, INK));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if field_u16(ui, &mut self.draft.disconnect_hold_str, 80.0) {
                    if let Ok(v) = self.draft.disconnect_hold_str.trim().parse::<u64>() {
                        self.cfg.disconnect_hold_secs = v;
                        let _ = self.cfg.save();
                    }
                }
            });
        });
    }

    fn settings_general(&mut self, ui: &mut egui::Ui) {
        section_label(ui, "General");
        ui.add_space(4.0);

        let mut boot = self.draft.start_with_windows;
        if toggle_row(ui, "Start with Windows", &mut boot) {
            match set_start_with_windows(boot) {
                Ok(()) => {
                    self.draft.start_with_windows = boot;
                    self.cfg.start_with_windows = boot;
                    let _ = self.cfg.save();
                }
                Err(e) => {
                    self.draft.error = Some(format!("Startup registry update failed: {e}"));
                }
            }
        }

        let mut minimized = self.draft.start_minimized;
        if toggle_row(ui, "Start minimized to tray", &mut minimized) {
            self.draft.start_minimized = minimized;
            self.cfg.start_minimized = minimized;
            let _ = self.cfg.save();
        }

        let mut tray = self.draft.close_to_tray;
        if toggle_row(ui, "Close button hides to tray", &mut tray) {
            self.draft.close_to_tray = tray;
            self.cfg.close_to_tray = tray;
            let _ = self.cfg.save();
        }

        let mut auto = self.draft.auto_start_streaming;
        if toggle_row(ui, "Start streaming when the app opens", &mut auto) {
            self.draft.auto_start_streaming = auto;
            self.cfg.auto_start_streaming = auto;
            let _ = self.cfg.save();
        }
    }

    fn settings_network(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(text("Network", 12.0, Weight::Regular, DIM));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(text(
                    "Restart streaming to apply",
                    11.0,
                    Weight::Medium,
                    WARN,
                ));
            });
        });
        ui.add_space(8.0);

        ui.horizontal(|ui| {
            ui.label(text("Port (1024–65535)", 13.0, Weight::SemiBold, INK));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if field_text(ui, &mut self.draft.port_str, 80.0) {
                    self.draft.needs_restart = true;
                }
            });
        });

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(text("Interface", 13.0, Weight::SemiBold, INK));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let label = self
                    .draft
                    .bind_choice
                    .map(|ip| ip.to_string())
                    .unwrap_or_else(|| format!("Auto ({})", self.cfg.bind_ip));
                egui::ComboBox::from_id_salt("settings_iface")
                    .selected_text(text(label, 13.0, Weight::Regular, INK))
                    .width(200.0)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(
                                self.draft.bind_choice.is_none(),
                                text("Auto", 13.0, Weight::Regular, INK),
                            )
                            .clicked()
                        {
                            self.draft.bind_choice = None;
                            self.draft.needs_restart = true;
                        }
                        for ip in &self.local_ips {
                            if ui
                                .selectable_label(
                                    self.draft.bind_choice == Some(*ip),
                                    text(ip.to_string(), 13.0, Weight::Regular, INK),
                                )
                                .clicked()
                            {
                                self.draft.bind_choice = Some(*ip);
                                self.draft.needs_restart = true;
                            }
                        }
                    });
            });
        });

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(text("Max clients (1–8)", 13.0, Weight::SemiBold, INK));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if stepper(ui, &mut self.draft.max_clients, 1, 8) {
                    self.draft.needs_restart = true;
                }
            });
        });

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(text("Certificate download port", 13.0, Weight::SemiBold, INK));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if field_text(ui, &mut self.draft.ca_port_str, 80.0) {
                    self.draft.needs_restart = true;
                }
            });
        });
    }

    // -----------------------------------------------------------------------
    // Logs
    // -----------------------------------------------------------------------
    fn render_logs(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        self.logs.prune();
        let entries = self.logs.snapshot();
        let query = self.log_query.trim().to_lowercase();
        let shown: Vec<&crate::logs::LogEntry> = entries
            .iter()
            .filter(|e| {
                query.is_empty()
                    || e.message.to_lowercase().contains(&query)
                    || e.target.to_lowercase().contains(&query)
                    || e.level.as_str().to_lowercase().contains(&query)
            })
            .collect();
        let follow = self.log_follow;
        let panel_bottom = ui.max_rect().bottom();

        logs_column(ui, |ui| {
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if back_button(ui) {
                    self.screen = Screen::Settings;
                }
                ui.add_space(2.0);
                ui.label(text("Logs", 17.0, Weight::ExtraBold, INK));
            });

            ui.add_space(10.0);

            ui.horizontal(|ui| {
                let w = ui.available_width();
                let follow_w = 108.0;
                filter_field(ui, &mut self.log_query, (w - follow_w).max(120.0));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add_space(2.0);
                    toggle_switch(ui, &mut self.log_follow);
                    ui.label(text("Follow", 12.0, Weight::Regular, DIM));
                });
            });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if small_outline(ui, "Export", 62.0) {
                    match self.logs.export(&self.cfg.config_dir) {
                        Ok(path) => {
                            self.log_notice = Some((
                                format!("Logs exported to {}", path.display()),
                                Instant::now(),
                            ));
                        }
                        Err(e) => {
                            self.log_notice = Some((format!("Export failed: {e}"), Instant::now()));
                        }
                    }
                }
                if small_outline(ui, "Copy", 54.0) {
                    ctx.copy_text(self.logs.to_text());
                }
                if small_outline(ui, "Clear", 54.0) {
                    self.logs.clear();
                }
                if small_outline(ui, "Folder", 60.0) {
                    let dir = self.cfg.config_dir.join("logs");
                    let _ = std::fs::create_dir_all(&dir);
                    let _ = std::process::Command::new("explorer").arg(&dir).spawn();
                }
                if !query.is_empty() {
                    ui.label(text(
                        format!("{} match(es)", shown.len()),
                        11.0,
                        Weight::Regular,
                        DIM,
                    ));
                }
            });

            if let Some((msg, at)) = &self.log_notice {
                if at.elapsed().as_secs() < 8 {
                    ui.add_space(6.0);
                    ui.label(text(msg.clone(), 11.5, Weight::Regular, OK));
                }
            }

            ui.add_space(10.0);

            let height = (panel_bottom - ui.cursor().top() - 16.0).max(160.0);
            egui::Frame::new()
                .fill(FIELD)
                .corner_radius(CornerRadius::same(11))
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.set_min_height((height - 24.0).max(80.0));
                    egui::ScrollArea::vertical()
                        .stick_to_bottom(follow)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                            if shown.is_empty() {
                                ui.label(text(
                                    "No log lines in the last 10 minutes.",
                                    12.0,
                                    Weight::Regular,
                                    DIM,
                                ));
                            }
                            for entry in &shown {
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing.x = 8.0;
                                    ui.label(
                                        RichText::new(format!("[{}]", crate::logs::clock(entry.at)))
                                            .monospace()
                                            .size(12.0)
                                            .color(DIM),
                                    );
                                    ui.label(
                                        RichText::new(entry.level.as_str())
                                            .monospace()
                                            .size(12.0)
                                            .color(log_level_color(entry.level)),
                                    );
                                    ui.label(
                                        RichText::new(format!(
                                            "{}: {}",
                                            entry.target, entry.message
                                        ))
                                        .monospace()
                                        .size(12.0)
                                        .color(INK),
                                    );
                                });
                                ui.add_space(4.0);
                            }
                        });
                });
            ui.add_space(12.0);
        });
    }

    // -----------------------------------------------------------------------
    // Pairing modal
    // -----------------------------------------------------------------------
    fn render_pairing_modal(&mut self, ctx: &egui::Context) {
        egui::Window::new("Pair new phone")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .fixed_size(Vec2::new(380.0, 0.0))
            .show(ctx, |ui| {
                if self.snap.active_clients >= self.snap.max_clients {
                    ui.label(text(
                        format!(
                            "All {} slots are in use, a new phone cannot connect until you disconnect one.",
                            self.snap.max_clients
                        ),
                        12.0,
                        Weight::Regular,
                        WARN,
                    ));
                    ui.add_space(6.0);
                }

                ui.label(text(
                    "1. Phone on the same Wi-Fi (5 GHz works better)",
                    12.0,
                    Weight::Regular,
                    DIM,
                ));
                ui.add_space(6.0);
                ui.label(text(
                    "2. Open this URL in iPhone Safari:",
                    12.0,
                    Weight::Regular,
                    DIM,
                ));
                let primary_url = if self.snap.mdns_active {
                    self.snap.server_url.clone()
                } else {
                    self.snap.server_url_ip.clone()
                };
                let fallback_url = if self.snap.mdns_active {
                    Some(self.snap.server_url_ip.clone())
                } else {
                    None
                };
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&primary_url).monospace().color(ACCENT));
                    if ui.small_button("Copy").clicked() {
                        ctx.copy_text(primary_url.clone());
                    }
                });
                if let Some(fallback) = &fallback_url {
                    ui.label(text(
                        format!("If hushcast.local does not resolve: {fallback}"),
                        11.0,
                        Weight::Regular,
                        DIM,
                    ));
                }
                ui.add_space(8.0);
                ui.vertical_centered(|ui| {
                    draw_qr_code(ui, &primary_url, 128.0);
                });
                ui.add_space(10.0);

                match &self.snap.pairing_ui {
                    PairingUiState::Open {
                        pin,
                        remaining_secs,
                        attempts_left,
                    } => {
                        ui.label(text(
                            "3. Enter this 6-digit PIN on the iPhone:",
                            12.0,
                            Weight::Regular,
                            DIM,
                        ));
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(pin)
                                    .font(font(32.0, Weight::ExtraBold))
                                    .color(INK),
                            );
                            ui.add_space(14.0);
                            draw_countdown_ring(ui, *remaining_secs as f32 / 120.0, 36.0);
                            ui.vertical(|ui| {
                                ui.label(text(
                                    format!("{:02}:{:02}", remaining_secs / 60, remaining_secs % 60),
                                    13.0,
                                    Weight::SemiBold,
                                    INK,
                                ));
                                ui.label(text(
                                    format!("{attempts_left} attempts left"),
                                    11.0,
                                    Weight::Regular,
                                    DIM,
                                ));
                            });
                        });
                        ui.add_space(4.0);
                        let status_line = if *attempts_left < 5 {
                            format!("Wrong PIN ({attempts_left} left)")
                        } else {
                            "Waiting for the phone".to_string()
                        };
                        ui.label(text(
                            status_line,
                            12.0,
                            Weight::Regular,
                            if *attempts_left < 5 { WARN } else { OK },
                        ));
                    }
                    PairingUiState::Locked => {
                        ui.label(text(
                            "Too many wrong attempts, open pairing again.",
                            12.0,
                            Weight::Regular,
                            PINK,
                        ));
                        if outline_button(ui, "Generate new PIN", 160.0, 32.0, INK, LINE3, true) {
                            self.engine.send(EngineCommand::OpenPairing);
                        }
                    }
                    PairingUiState::Closed => {
                        ui.label(text(
                            "Pairing closed.",
                            12.0,
                            Weight::Regular,
                            DIM,
                        ));
                        if outline_button(ui, "Open pairing again", 170.0, 32.0, INK, LINE3, true) {
                            self.engine.send(EngineCommand::OpenPairing);
                        }
                    }
                    PairingUiState::Paired { name } => {
                        ui.label(text(
                            format!("Paired: {name}"),
                            12.0,
                            Weight::Regular,
                            OK,
                        ));
                    }
                }

                ui.add_space(10.0);
                let ca_header = egui::CollapsingHeader::new(text(
                    "First time? Install the certificate",
                    12.0,
                    Weight::SemiBold,
                    INK,
                ))
                .show(ui, |ui| {
                    let ca_port = self.cfg.ca_port.unwrap_or(8080);
                    if self.snap.ca_setup_url.is_none() {
                        self.engine.send(EngineCommand::StartCaSetup(ca_port));
                        self.ca_started_at = Some(Instant::now());
                    }
                    if let Some(url) = &self.snap.ca_setup_url {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(url).monospace().color(ACCENT));
                            if ui.small_button("Copy").clicked() {
                                ctx.copy_text(url.clone());
                            }
                        });
                    }
                    ui.label(
                        RichText::new(format!("SHA-256: {}", self.snap.ca_fingerprint_sha256))
                            .monospace()
                            .size(11.0)
                            .color(DIM),
                    );
                    ui.label(text(
                        "1) Download profile -> 2) Settings > Profile Downloaded -> 3) Settings > General > About > Certificate Trust Settings.",
                        11.5,
                        Weight::Regular,
                        DIM,
                    ));
                });
                let is_open = ca_header.fully_open();
                if self.ca_expanded && !is_open {
                    self.ca_started_at = None;
                    self.engine.send(EngineCommand::StopCaSetup);
                }
                self.ca_expanded = is_open;

                ui.add_space(12.0);
                if accent_button(ui, "Close pairing", 36.0) {
                    self.close_pairing_panel();
                }
            });
    }

    fn apply_settings(&mut self) {
        let port: u16 = match self.draft.port_str.trim().parse() {
            Ok(p) if p >= 1024 => p,
            _ => {
                self.draft.error = Some("Port must be between 1024 and 65535.".into());
                return;
            }
        };
        let ca_port: u16 = match self.draft.ca_port_str.trim().parse() {
            Ok(p) if p >= 1024 && p != port => p,
            _ => {
                self.draft.error = Some(
                    "Certificate port must be 1024–65535 and different from HTTPS port.".into(),
                );
                return;
            }
        };
        let cap_ms: u16 = match self.draft.capture_buffer_ms_str.trim().parse() {
            Ok(m) if (10..=200).contains(&m) => m,
            _ => {
                self.draft.error = Some("Capture buffer must be between 10 and 200 ms.".into());
                return;
            }
        };

        self.draft.error = None;
        self.cfg.port = port;
        self.cfg.ca_port = Some(ca_port);
        self.cfg.max_clients = self.draft.max_clients.clamp(1, 8);
        self.cfg.capture_buffer_ms = cap_ms;
        if let Some(ip) = self.draft.bind_choice {
            self.cfg.bind_ip = ip;
            self.cfg.bind_explicit = true;
        } else {
            self.cfg.bind_explicit = false;
            self.cfg.bind_ip = crate::config::detect_default_lan_ip()
                .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
        }

        if let Err(e) = self.cfg.save() {
            self.draft.error = Some(format!("Failed to save config: {e}"));
            return;
        }
        if self.draft.needs_restart {
            self.draft.needs_restart = false;
            if !matches!(self.snap.status, EngineStatus::Stopped) {
                self.engine.send(EngineCommand::StartStreaming(self.cfg.clone()));
            }
        }
    }

    fn render_confirmations(&mut self, ctx: &egui::Context) {
        if let Some(id) = self.confirm_forget_id.clone() {
            egui::Window::new("Forget device?")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.label(text(
                        "Revoke this phone? It will be disconnected and must pair again with a PIN.",
                        12.0,
                        Weight::Regular,
                        INK,
                    ));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if outline_button(ui, "Forget", 90.0, 32.0, PINK, PINK_DARK, true) {
                            self.engine.send(EngineCommand::RevokeDevice(id));
                            self.confirm_forget_id = None;
                        }
                        if outline_button(ui, "Cancel", 90.0, 32.0, INK, LINE3, true) {
                            self.confirm_forget_id = None;
                        }
                    });
                });
        }
        if self.confirm_forget_all {
            egui::Window::new("Forget all devices?")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.label(text(
                        "Revoke all paired phones and rotate the session key?",
                        12.0,
                        Weight::Regular,
                        INK,
                    ));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if outline_button(ui, "Forget all", 100.0, 32.0, PINK, PINK_DARK, true) {
                            self.engine.send(EngineCommand::RevokeAll);
                            self.confirm_forget_all = false;
                        }
                        if outline_button(ui, "Cancel", 90.0, 32.0, INK, LINE3, true) {
                            self.confirm_forget_all = false;
                        }
                    });
                });
        }
        if self.confirm_reset_settings {
            egui::Window::new("Reset settings?")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.label(text(
                        "Restore default settings? Paired phones and certificates are kept.",
                        12.0,
                        Weight::Regular,
                        INK,
                    ));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if outline_button(ui, "Reset", 90.0, 32.0, PINK, PINK_DARK, true) {
                            let _ = self.cfg.reset_to_defaults();
                            let _ = set_start_with_windows(false);
                            self.engine.send(EngineCommand::SetVolume(self.cfg.volume_pct));
                            self.engine.send(EngineCommand::SetMuted(self.cfg.muted));
                            self.engine
                                .send(EngineCommand::SetDefaultBufferMode(self.cfg.default_buffer_mode));
                            self.engine
                                .send(EngineCommand::SetLockBufferMode(self.cfg.lock_buffer_mode));
                            self.draft = SettingsDraft::from_cfg(&self.cfg);
                            self.confirm_reset_settings = false;
                        }
                        if outline_button(ui, "Cancel", 90.0, 32.0, INK, LINE3, true) {
                            self.confirm_reset_settings = false;
                        }
                    });
                });
        }
    }
}

// ---------------------------------------------------------------------------
// Custom widgets
// ---------------------------------------------------------------------------
fn content_column(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    let avail = ui.available_width();
    let width = (avail - SIDE_PAD * 2.0).min(CONTENT_MAX);
    let pad = ((avail - width) * 0.5).max(0.0);
    ui.horizontal(|ui| {
        ui.add_space(pad);
        ui.allocate_ui_with_layout(
            Vec2::new(width, ui.available_height()),
            Layout::top_down(Align::Min),
            add,
        );
    });
}

fn content_row(ui: &mut egui::Ui, height: f32, add: impl FnOnce(&mut egui::Ui)) {
    let avail = ui.available_width();
    let width = (avail - SIDE_PAD * 2.0).min(CONTENT_MAX);
    let pad = ((avail - width) * 0.5).max(0.0);
    ui.horizontal(|ui| {
        ui.add_space(pad);
        ui.allocate_ui_with_layout(
            Vec2::new(width, height),
            Layout::left_to_right(Align::Center),
            add,
        );
    });
}

fn logs_column(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    let avail = ui.available_width();
    let width = (avail - 44.0).min(CONTENT_MAX);
    let pad = ((avail - width) * 0.5).max(0.0);
    ui.horizontal(|ui| {
        ui.add_space(pad);
        ui.allocate_ui_with_layout(
            Vec2::new(width, ui.available_height()),
            Layout::top_down(Align::Min),
            add,
        );
    });
}

fn card(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, LINE))
        .corner_radius(CornerRadius::same(18))
        .inner_margin(Margin::same(14))
        .show(ui, add);
}

fn section_label(ui: &mut egui::Ui, label: &str) {
    ui.label(text(label, 12.0, Weight::Regular, DIM));
}

fn section_line(ui: &mut egui::Ui) {
    let rect = ui.available_rect_before_wrap();
    ui.painter().hline(
        rect.x_range(),
        rect.top() + 0.5,
        Stroke::new(1.0_f32, LINE),
    );
    ui.add_space(1.0);
}

fn separator(ui: &mut egui::Ui) {
    ui.add_space(12.0);
    section_line(ui);
    ui.add_space(12.0);
}

fn accent_button(ui: &mut egui::Ui, label: &str, height: f32) -> bool {
    let (rect, resp) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), height),
        Sense::click(),
    );
    let fill = if resp.hovered() {
        Color32::from_rgb(0xaa, 0xb6, 0xff)
    } else {
        ACCENT
    };
    ui.painter().rect_filled(rect, 11, fill);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        font(13.0, Weight::Bold),
        FIELD,
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.clicked()
}

fn outline_button(
    ui: &mut egui::Ui,
    label: &str,
    width: f32,
    height: f32,
    color: Color32,
    border: Color32,
    enabled: bool,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click());
    let hovered = resp.hovered() && enabled;
    if hovered {
        ui.painter().rect_filled(rect, 9, CARD);
    }
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(9),
        Stroke::new(1.0_f32, border),
        StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        font(12.0, Weight::SemiBold),
        if enabled { color } else { DISABLED },
    );
    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    enabled && resp.clicked()
}

fn small_outline(ui: &mut egui::Ui, label: &str, width: f32) -> bool {
    outline_button(ui, label, width, 28.0, INK, LINE, true)
}

fn text_action(ui: &mut egui::Ui, label: &str, enabled: bool, color: Color32) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(110.0, 26.0), Sense::click());
    let hovered = resp.hovered() && enabled;
    ui.painter().text(
        rect.left_center(),
        Align2::LEFT_CENTER,
        label,
        font(12.0, Weight::SemiBold),
        if enabled { color } else { DISABLED },
    );
    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    enabled && resp.clicked()
}

fn link_row(ui: &mut egui::Ui, label: &str, chevron: bool, color: Color32) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 36.0), Sense::click());
    if resp.hovered() {
        ui.painter().rect_filled(
            rect,
            CornerRadius::same(8),
            Color32::from_rgba_unmultiplied(255, 255, 255, 8),
        );
    }
    ui.painter().text(
        Pos2::new(rect.left(), rect.center().y),
        Align2::LEFT_CENTER,
        label,
        font(13.0, Weight::SemiBold),
        color,
    );
    if chevron {
        ui.painter().text(
            Pos2::new(rect.right() - 2.0, rect.center().y),
            Align2::RIGHT_CENTER,
            "›",
            font(16.0, Weight::Regular),
            DIM,
        );
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.clicked()
}

fn toggle_switch(ui: &mut egui::Ui, value: &mut bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(38.0, 22.0), Sense::click());
    let changed = resp.clicked();
    if changed {
        *value = !*value;
    }
    let bg = if *value { ACCENT } else { TOGGLE_OFF };
    ui.painter().rect_filled(rect, 11, bg);
    let knob_x = if *value {
        rect.right() - 11.0
    } else {
        rect.left() + 11.0
    };
    ui.painter()
        .circle_filled(Pos2::new(knob_x, rect.center().y), 8.0, Color32::WHITE);
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    changed
}

fn toggle_row(ui: &mut egui::Ui, label: &str, value: &mut bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), 36.0),
        Sense::click(),
    );
    if resp.hovered() {
        ui.painter().rect_filled(
            rect,
            CornerRadius::same(8),
            Color32::from_rgba_unmultiplied(255, 255, 255, 5),
        );
    }
    ui.painter().text(
        Pos2::new(rect.left(), rect.center().y),
        Align2::LEFT_CENTER,
        label,
        font(13.0, Weight::SemiBold),
        INK,
    );
    let sw = Rect::from_center_size(
        Pos2::new(rect.right() - 19.0, rect.center().y),
        Vec2::new(38.0, 22.0),
    );
    let bg = if *value { ACCENT } else { TOGGLE_OFF };
    ui.painter().rect_filled(sw, 11, bg);
    let knob_x = if *value {
        sw.right() - 11.0
    } else {
        sw.left() + 11.0
    };
    ui.painter()
        .circle_filled(Pos2::new(knob_x, sw.center().y), 8.0, Color32::WHITE);
    let changed = resp.clicked();
    if changed {
        *value = !*value;
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    changed
}

fn mute_button(ui: &mut egui::Ui, muted: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(34.0, 34.0), Sense::click());
    let bg = if muted { MUTED_BG } else { FIELD };
    let color = if muted { PINK } else { ACCENT };
    ui.painter().rect_filled(rect, 11, bg);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(11),
        Stroke::new(1.0_f32, LINE3),
        StrokeKind::Inside,
    );
    paint_icon(
        ui.painter(),
        if muted { Icon::VolumeMuted } else { Icon::Volume },
        rect.center(),
        color,
        16.0,
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.on_hover_text(if muted { "Unmute" } else { "Mute" })
        .clicked()
}

fn volume_slider(ui: &mut egui::Ui, value: &mut u8, muted: bool) -> egui::Response {
    let (rect, mut resp) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), 24.0),
        Sense::click_and_drag(),
    );

    if resp.clicked() || resp.dragged() {
        if let Some(pointer) = resp.interact_pointer_pos() {
            let left = rect.left() + 10.0;
            let right = rect.right() - 10.0;
            if right > left {
                let t = ((pointer.x - left) / (right - left)).clamp(0.0, 1.0);
                let new_value = (t * MAX_VOLUME).round() as u8;
                if new_value != *value {
                    *value = new_value;
                    resp.mark_changed();
                }
            }
        }
    }

    let frac = if muted {
        0.0
    } else {
        (*value as f32 / MAX_VOLUME).clamp(0.0, 1.0)
    };
    let track = Rect::from_min_max(
        Pos2::new(rect.left() + 10.0, rect.center().y - 5.0),
        Pos2::new(rect.right() - 10.0, rect.center().y + 5.0),
    );
    let p = ui.painter();
    p.rect_filled(track, 5, FIELD);
    if frac > 0.0 {
        let fill = Rect::from_min_max(
            track.min,
            Pos2::new(track.left() + track.width() * frac, track.bottom()),
        );
        p.rect_filled(fill, 5, ACCENT);
    }
    let thumb = Pos2::new(track.left() + track.width() * frac, rect.center().y);
    p.circle_filled(
        thumb,
        14.0,
        Color32::from_rgba_unmultiplied(154, 168, 255, 77),
    );
    p.circle_filled(thumb, 10.0, Color32::WHITE);

    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp
}

fn mode_chip(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    name: &str,
    sub: &str,
    selected: bool,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click());
    let border = if selected { ACCENT } else { LINE };
    let bg = if selected {
        Color32::from_rgba_unmultiplied(154, 168, 255, 46)
    } else if resp.hovered() {
        Color32::from_rgba_unmultiplied(255, 255, 255, 6)
    } else {
        Color32::TRANSPARENT
    };
    let text_color = if selected { INK } else { DIM };
    ui.painter().rect_filled(rect, 11, bg);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(11),
        Stroke::new(1.0_f32, border),
        StrokeKind::Inside,
    );
    ui.painter().text(
        Pos2::new(rect.center().x, rect.center().y - 7.0),
        Align2::CENTER_CENTER,
        name,
        font(12.0, Weight::SemiBold),
        text_color,
    );
    ui.painter().text(
        Pos2::new(rect.center().x, rect.center().y + 8.0),
        Align2::CENTER_CENTER,
        sub,
        font(10.5, Weight::Regular),
        text_color,
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.clicked()
}

fn codec_chip(ui: &mut egui::Ui, width: f32, height: f32, name: &str, selected: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click());
    let border = if selected { ACCENT } else { LINE };
    let bg = if selected {
        Color32::from_rgba_unmultiplied(154, 168, 255, 46)
    } else if resp.hovered() {
        Color32::from_rgba_unmultiplied(255, 255, 255, 6)
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().rect_filled(rect, 11, bg);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(11),
        Stroke::new(1.0_f32, border),
        StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        name,
        font(12.0, Weight::SemiBold),
        if selected { INK } else { DIM },
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.clicked()
}

fn stepper(ui: &mut egui::Ui, value: &mut usize, min: usize, max: usize) -> bool {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(90.0, 30.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, 9, FIELD);
    p.rect_stroke(
        rect,
        CornerRadius::same(9),
        Stroke::new(1.0_f32, LINE),
        StrokeKind::Inside,
    );

    let minus_rect =
        Rect::from_min_max(rect.min, Pos2::new(rect.left() + 30.0, rect.bottom()));
    let plus_rect =
        Rect::from_min_max(Pos2::new(rect.right() - 30.0, rect.top()), rect.max);
    let minus = ui.interact(minus_rect, ui.id().with("stepper_minus"), Sense::click());
    let plus = ui.interact(plus_rect, ui.id().with("stepper_plus"), Sense::click());

    p.text(
        minus_rect.center(),
        Align2::CENTER_CENTER,
        "−",
        font(15.0, Weight::Medium),
        ACCENT,
    );
    p.text(
        plus_rect.center(),
        Align2::CENTER_CENTER,
        "+",
        font(15.0, Weight::Medium),
        ACCENT,
    );
    p.text(
        rect.center(),
        Align2::CENTER_CENTER,
        value.to_string(),
        font(13.0, Weight::Regular),
        INK,
    );

    let mut changed = false;
    if minus.clicked() {
        *value = value.saturating_sub(1).max(min);
        changed = true;
    }
    if plus.clicked() {
        *value = (*value + 1).min(max);
        changed = true;
    }
    if (minus.hovered() || plus.hovered()) && !changed {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    changed
}

fn field_text(ui: &mut egui::Ui, value: &mut String, width: f32) -> bool {
    let resp = ui.add_sized(
        Vec2::new(width, 32.0),
        egui::TextEdit::singleline(value)
            .horizontal_align(Align::RIGHT)
            .font(font(13.0, Weight::Regular))
            .margin(Margin::symmetric(10, 7)),
    );
    resp.changed()
}

fn field_u16(ui: &mut egui::Ui, value: &mut String, width: f32) -> bool {
    field_text(ui, value, width)
}

fn filter_field(ui: &mut egui::Ui, value: &mut String, width: f32) -> bool {
    let resp = ui.add_sized(
        Vec2::new(width, 32.0),
        egui::TextEdit::singleline(value)
            .hint_text(text("Filter logs", 12.0, Weight::Regular, DISABLED))
            .font(font(12.0, Weight::Regular))
            .margin(Margin::symmetric(10, 7)),
    );
    resp.changed()
}

fn back_button(ui: &mut egui::Ui) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(36.0, 36.0), Sense::click());
    if resp.hovered() {
        ui.painter().rect_filled(
            rect,
            CornerRadius::same(9),
            Color32::from_rgba_unmultiplied(255, 255, 255, 8),
        );
    }
    paint_icon(ui.painter(), Icon::Back, rect.center(), INK, 18.0);
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.clicked()
}

fn device_row(ui: &mut egui::Ui, d: &DeviceSummary, open: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), 48.0),
        Sense::click(),
    );
    let p = ui.painter();
    if resp.hovered() {
        p.rect_filled(
            rect,
            CornerRadius::same(10),
            Color32::from_rgba_unmultiplied(255, 255, 255, 6),
        );
    }

    let icon_center = Pos2::new(rect.left() + 16.0, rect.center().y);
    p.circle_filled(icon_center, 16.0, DEVICE_CIRCLE);
    paint_icon(p, Icon::Phone, icon_center, DIM, 16.0);

    p.text(
        Pos2::new(rect.left() + 42.0, rect.top() + 17.0),
        Align2::LEFT_CENTER,
        &d.name,
        font(13.0, Weight::Bold),
        INK,
    );

    let status = if d.active { "Online" } else { "Offline" };
    p.circle_filled(
        Pos2::new(rect.left() + 45.0, rect.top() + 33.0),
        3.0,
        if d.active { OK } else { DISABLED },
    );
    p.text(
        Pos2::new(rect.left() + 52.0, rect.top() + 33.0),
        Align2::LEFT_CENTER,
        format!("{status} · paired {}", paired_text(d.paired_at_unix)),
        font(11.0, Weight::Regular),
        DIM,
    );

    p.text(
        Pos2::new(rect.right(), rect.center().y),
        Align2::RIGHT_CENTER,
        if open { "Hide" } else { "Details" },
        font(12.0, Weight::SemiBold),
        ACCENT,
    );

    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.clicked()
}

fn device_details(
    ui: &mut egui::Ui,
    d: &DeviceSummary,
    disconnect: &mut bool,
    forget: &mut bool,
) {
    ui.horizontal(|ui| {
        ui.add_space(42.0);
        let gap = 16.0;
        let col_w = ((ui.available_width() - gap) * 0.5).max(80.0);
        ui.vertical(|ui| {
            ui.set_width(col_w);
            ui.spacing_mut().item_spacing.y = 2.0;
            detail(ui, "IP", d.last_ip.as_deref().unwrap_or("n/a"));
            ui.add_space(8.0);
            detail(ui, "Mode", d.mode.as_deref().unwrap_or("n/a"));
        });
        ui.add_space(gap);
        ui.vertical(|ui| {
            ui.set_width(col_w);
            ui.spacing_mut().item_spacing.y = 2.0;
            detail(
                ui,
                "Last seen",
                &format_unix_ago(d.last_seen_unix),
            );
            ui.add_space(8.0);
            detail(ui, "Codec", d.codec.as_deref().unwrap_or("n/a"));
        });
    });

    ui.add_space(10.0);
    ui.horizontal(|ui| {
        ui.add_space(42.0);
        *disconnect |= outline_button(
            ui,
            "Disconnect",
            110.0,
            32.0,
            if d.active { INK } else { DISABLED },
            LINE,
            d.active,
        );
        ui.add_space(8.0);
        *forget |= outline_button(ui, "Forget", 76.0, 32.0, PINK, PINK_DARK, true);
    });
}

fn detail(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.label(text(label, 11.0, Weight::Regular, DIM));
    ui.label(text(value, 13.0, Weight::Bold, INK));
}

fn status_pill(ui: &mut egui::Ui, status: &EngineStatus, clients: usize, max: usize) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(150.0, 30.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, 15, PILL);
    p.rect_stroke(
        rect,
        CornerRadius::same(15),
        Stroke::new(1.0_f32, LINE2),
        StrokeKind::Inside,
    );

    let (label, color) = status_style(status);
    let cy = rect.center().y;
    p.circle_filled(
        Pos2::new(rect.left() + 16.0, cy),
        7.0,
        Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 40),
    );
    p.circle_filled(Pos2::new(rect.left() + 16.0, cy), 4.0, color);
    p.text(
        Pos2::new(rect.left() + 26.0, cy),
        Align2::LEFT_CENTER,
        label,
        font(12.0, Weight::Bold),
        color,
    );
    p.line_segment(
        [
            Pos2::new(rect.left() + 88.0, cy - 7.0),
            Pos2::new(rect.left() + 88.0, cy + 7.0),
        ],
        Stroke::new(1.0_f32, LINE3),
    );
    paint_icon(
        p,
        Icon::Phone,
        Pos2::new(rect.left() + 100.0, cy),
        DIM2,
        13.0,
    );
    p.text(
        Pos2::new(rect.left() + 111.0, cy),
        Align2::LEFT_CENTER,
        format!("{clients} / {max}"),
        font(12.0, Weight::SemiBold),
        DIM2,
    );
}

fn status_style(status: &EngineStatus) -> (&'static str, Color32) {
    match status {
        EngineStatus::Stopped => ("Stopped", DIM),
        EngineStatus::Starting => ("Starting", WARN),
        EngineStatus::Running | EngineStatus::Streaming(_) => ("Running", OK),
        EngineStatus::Error { .. } => ("Error", PINK),
    }
}

fn status_text(status: &EngineStatus) -> &'static str {
    status_style(status).0
}

fn stream_is_live(status: &EngineStatus) -> bool {
    matches!(
        status,
        EngineStatus::Starting | EngineStatus::Running | EngineStatus::Streaming(_)
    )
}

// ---------------------------------------------------------------------------
// Icons + chrome
// ---------------------------------------------------------------------------
#[derive(Clone, Copy)]
enum NavIcon {
    Home,
    Settings,
}

#[derive(Clone, Copy)]
enum Icon {
    Home,
    Settings,
    Phone,
    Back,
    Volume,
    VolumeMuted,
}

fn nav_item(ui: &mut egui::Ui, width: f32, label: &str, icon: NavIcon, active: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 56.0), Sense::click());
    let center_x = rect.center().x;
    let icon_center = Pos2::new(center_x, rect.top() + 21.0);
    let p = ui.painter();

    if active {
        p.rect_filled(
            Rect::from_center_size(icon_center, Vec2::new(44.0, 26.0)),
            13,
            ACTIVE_NAV,
        );
    }
    paint_icon(
        p,
        match icon {
            NavIcon::Home => Icon::Home,
            NavIcon::Settings => Icon::Settings,
        },
        icon_center,
        if active { ACCENT } else { DIM },
        18.0,
    );
    p.text(
        Pos2::new(center_x, rect.top() + 44.0),
        Align2::CENTER_CENTER,
        label,
        font(11.0, if active { Weight::Bold } else { Weight::SemiBold }),
        if active { INK } else { DIM },
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.clicked()
}

fn paint_icon(p: &egui::Painter, icon: Icon, center: Pos2, color: Color32, size: f32) {
    let s = size / 24.0;
    let pt = |x: f32, y: f32| Pos2::new(center.x + (x - 12.0) * s, center.y + (y - 12.0) * s);
    let stroke = Stroke::new((2.0 * s).max(1.2), color);

    match icon {
        Icon::Home => {
            p.add(Shape::line(
                vec![pt(3.0, 11.0), pt(12.0, 3.0), pt(21.0, 11.0)],
                stroke,
            ));
            p.add(Shape::line(
                vec![
                    pt(5.0, 10.0),
                    pt(5.0, 20.0),
                    pt(10.0, 20.0),
                    pt(10.0, 14.0),
                    pt(14.0, 14.0),
                    pt(14.0, 20.0),
                    pt(19.0, 20.0),
                    pt(19.0, 10.0),
                ],
                stroke,
            ));
        }
        Icon::Settings => {
            p.line_segment([pt(4.0, 7.0), pt(12.0, 7.0)], stroke);
            p.line_segment([pt(20.0, 7.0), pt(20.5, 7.0)], stroke);
            p.line_segment([pt(4.0, 17.0), pt(4.5, 17.0)], stroke);
            p.line_segment([pt(12.0, 17.0), pt(20.0, 17.0)], stroke);
            p.circle_stroke(pt(16.0, 7.0), 3.0 * s, stroke);
            p.circle_stroke(pt(8.0, 17.0), 3.0 * s, stroke);
        }
        Icon::Phone => {
            p.rect_stroke(
                Rect::from_min_max(pt(6.0, 2.0), pt(18.0, 22.0)),
                CornerRadius::same((3.0 * s) as u8),
                stroke,
                StrokeKind::Inside,
            );
            p.line_segment([pt(11.0, 18.0), pt(13.0, 18.0)], stroke);
        }
        Icon::Back => {
            p.add(Shape::line(
                vec![pt(15.0, 5.0), pt(8.0, 12.0), pt(15.0, 19.0)],
                stroke,
            ));
        }
        Icon::Volume | Icon::VolumeMuted => {
            p.add(Shape::line(
                vec![
                    pt(11.0, 5.0),
                    pt(6.0, 9.0),
                    pt(3.0, 9.0),
                    pt(3.0, 15.0),
                    pt(6.0, 15.0),
                    pt(11.0, 19.0),
                ],
                stroke,
            ));
            p.line_segment([pt(11.0, 5.0), pt(11.0, 19.0)], stroke);
            if matches!(icon, Icon::Volume) {
                for radius in [5.0_f32, 8.0] {
                    let mut points = Vec::with_capacity(9);
                    for i in 0..=8 {
                        let a = -0.85 + (i as f32 / 8.0) * 1.7;
                        points.push(pt(
                            11.0 + radius * a.cos(),
                            12.0 + radius * a.sin(),
                        ));
                    }
                    p.add(Shape::line(points, stroke));
                }
            } else {
                p.line_segment([pt(15.0, 9.0), pt(19.0, 15.0)], stroke);
                p.line_segment([pt(19.0, 9.0), pt(15.0, 15.0)], stroke);
            }
        }
    }
}

fn app_icon() -> egui::IconData {
    let size = 64usize;
    let mut rgba = vec![0u8; size * size * 4];
    let half = 30.0_f32;
    let corner = 12.0_f32;
    for y in 0..size {
        for x in 0..size {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let dx = (px - 32.0).abs();
            let dy = (py - 32.0).abs();
            let inside = if dx <= half - corner || dy <= half - corner {
                dx <= half && dy <= half
            } else {
                let cx = dx - (half - corner);
                let cy = dy - (half - corner);
                cx * cx + cy * cy <= corner * corner
            };
            if !inside {
                continue;
            }

            let t = ((px - 2.0) / 60.0 + (py - 2.0) / 60.0) * 0.5;
            let color = lerp_color(ACCENT, OK, t);

            // Equalizer glyph, in the same 24-unit space as the in-app logo.
            let gx = (px - 32.0) / (40.0 / 24.0) + 12.0;
            let gy = (py - 32.0) / (40.0 / 24.0) + 12.0;
            let mut is_bar = false;
            for (bx, bh) in [(4.0_f32, 4.0_f32), (9.0, 12.0), (15.0, 8.0), (20.0, 2.0)] {
                if (gx - bx).abs() <= 1.3 && (gy - 12.0).abs() <= bh * 0.5 {
                    is_bar = true;
                }
            }

            let (r, g, b) = if is_bar {
                (FIELD.r(), FIELD.g(), FIELD.b())
            } else {
                (color.r(), color.g(), color.b())
            };
            let idx = (y * size + x) * 4;
            rgba[idx] = r;
            rgba[idx + 1] = g;
            rgba[idx + 2] = b;
            rgba[idx + 3] = 255;
        }
    }
    egui::IconData {
        rgba,
        width: size as u32,
        height: size as u32,
    }
}

fn logo(ui: &mut egui::Ui, size: f32) {    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let p = ui.painter();
    let radius = size * 0.33;
    let outline = rounded_rect_outline(rect, radius, 5);

    let mut mesh = Mesh::default();
    let blend = |t: f32| lerp_color(ACCENT, OK, t);
    mesh.colored_vertex(rect.center(), blend(0.5));
    for point in &outline {
        let tx = ((point.x - rect.left()) / size).clamp(0.0, 1.0);
        let ty = ((point.y - rect.top()) / size).clamp(0.0, 1.0);
        mesh.colored_vertex(*point, blend((tx + ty) * 0.5));
    }
    for i in 0..outline.len() {
        let a = 1 + i as u32;
        let b = 1 + ((i + 1) % outline.len()) as u32;
        mesh.add_triangle(0, a, b);
    }
    p.add(Shape::mesh(mesh));

    // Equalizer glyph.
    let glyph = size * 0.6;
    let gs = glyph / 24.0;
    let gx = rect.center().x - glyph * 0.5;
    let gy = rect.center().y;
    for (x, h) in [(4.0_f32, 4.0_f32), (9.0, 12.0), (15.0, 8.0), (20.0, 2.0)] {
        let bar = Rect::from_center_size(
            Pos2::new(gx + x * gs, gy),
            Vec2::new(2.6 * gs, h * gs),
        );
        p.rect_filled(bar, CornerRadius::same(2), FIELD);
    }
}

fn rounded_rect_outline(rect: Rect, radius: f32, segments: usize) -> Vec<Pos2> {
    let mut points = Vec::with_capacity(segments * 4 + 4);
    let corners = [
        (Pos2::new(rect.right() - radius, rect.top() + radius), -std::f32::consts::FRAC_PI_2),
        (Pos2::new(rect.right() - radius, rect.bottom() - radius), 0.0),
        (Pos2::new(rect.left() + radius, rect.bottom() - radius), std::f32::consts::FRAC_PI_2),
        (Pos2::new(rect.left() + radius, rect.top() + radius), std::f32::consts::PI),
    ];
    for (center, start) in corners {
        for i in 0..=segments {
            let angle =
                start + (i as f32 / segments as f32) * std::f32::consts::FRAC_PI_2;
            points.push(Pos2::new(
                center.x + radius * angle.cos(),
                center.y + radius * angle.sin(),
            ));
        }
    }
    points
}

fn orb_stage(ui: &mut egui::Ui, running: bool) -> bool {
    // Match the phone client: 136 px orb, rings to 204 px, subtle 7% rim.
    let stage = 204.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(stage), Sense::click());
    let center = rect.center();
    let orb_radius = 68.0;
    let p = ui.painter();
    let t = ui.input(|i| i.time) as f32;

    // Soft symmetric green halo (keeps the rings visually centered).
    radial_glow(
        p,
        Pos2::new(center.x, center.y + 2.0),
        orb_radius + 16.0,
        orb_radius + 14.0,
        Color32::from_rgba_unmultiplied(95, 212, 160, 6),
        1.0,
    );

    // Faint expanding rings while streaming (2 px, like the client).
    if running {
        for (inset, max_alpha, delay) in [
            (10.0, 0.40_f32, 0.0_f32),
            (22.0, 0.27, 0.3),
            (34.0, 0.16, 0.6),
        ] {
            let phase = ((t - delay) / 2.4).rem_euclid(1.0);
            let (opacity, scale) = if phase < 0.35 {
                (phase / 0.35, lerp(0.985, 1.0, phase / 0.35))
            } else if phase < 0.70 {
                (
                    1.0 - (phase - 0.35) / 0.35,
                    lerp(1.0, 1.015, (phase - 0.35) / 0.35),
                )
            } else {
                (0.0, 1.015)
            };
            let radius = (orb_radius + inset) * scale;
            let alpha = (max_alpha * opacity * 255.0).round() as u8;
            p.circle_stroke(
                center,
                radius,
                Stroke::new(2.0_f32, Color32::from_rgba_unmultiplied(95, 212, 160, alpha)),
            );
        }
    }

    // Orb with a radial-ish gradient (brighter near the top, like the client).
    let mut orb = Mesh::default();
    let light_center = Pos2::new(center.x, center.y - orb_radius * 0.40);
    orb.colored_vertex(light_center, Color32::from_rgb(0x31, 0x38, 0x70));
    let rim = Color32::from_rgb(0x13, 0x15, 0x2d);
    let segments = 56;
    for i in 0..=segments {
        let angle = i as f32 / segments as f32 * std::f32::consts::TAU;
        orb.colored_vertex(
            Pos2::new(
                center.x + orb_radius * angle.cos(),
                center.y + orb_radius * angle.sin(),
            ),
            rim,
        );
    }
    for i in 0..segments {
        orb.add_triangle(0, 1 + i, 2 + i);
    }
    p.add(Shape::mesh(orb));

    // Subtle top inner highlight (CSS inset 0 1px 0 #ffffff14).
    let mut highlight = Vec::with_capacity(17);
    for i in 0..=16 {
        let angle = std::f32::consts::PI
            + (i as f32 / 16.0) * std::f32::consts::PI;
        highlight.push(Pos2::new(
            center.x + (orb_radius - 1.0) * angle.cos(),
            center.y + (orb_radius - 1.0) * angle.sin(),
        ));
    }
    p.add(Shape::line(
        highlight,
        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 20)),
    ));

    // 1 px inset border + a thin green rim (client's bright edge).
    p.circle_stroke(center, orb_radius, Stroke::new(1.0_f32, LINE));
    p.circle_stroke(
        center,
        orb_radius,
        Stroke::new(1.5_f32, Color32::from_rgba_unmultiplied(95, 212, 160, 130)),
    );
    p.circle_stroke(
        center,
        orb_radius + 4.5,
        Stroke::new(9.0_f32, Color32::from_rgba_unmultiplied(95, 212, 160, 6)),
    );

    if running {
        paint_wave(p, center, t);
    } else {
        let play = vec![
            Pos2::new(center.x - 8.0, center.y - 16.0),
            Pos2::new(center.x - 8.0, center.y + 16.0),
            Pos2::new(center.x + 22.0, center.y),
        ];
        p.add(Shape::convex_polygon(play, INK, Stroke::NONE));
    }

    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.clicked()
}

fn paint_wave(p: &egui::Painter, center: Pos2, t: f32) {
    const HEIGHTS: [f32; 7] = [0.40, 0.68, 0.88, 1.00, 0.86, 0.64, 0.38];
    const DURATIONS: [f32; 7] = [1.15, 1.45, 1.25, 1.60, 1.30, 1.50, 1.20];
    const DELAYS: [f32; 7] = [-0.30, -0.90, -0.50, -1.10, -0.20, -0.70, -0.40];

    let bar_w = 5.0;
    let gap = 5.0;
    let total = bar_w * 7.0 + gap * 6.0;
    let start_x = center.x - total * 0.5 + bar_w * 0.5;
    let max_h = 52.0;
    let bar_color = lerp_color(OK, Color32::WHITE, 0.25);

    for i in 0..7 {
        let phase = ((t - DELAYS[i]) / DURATIONS[i]).rem_euclid(1.0);
        let s = if phase < 0.5 {
            lerp(0.2, HEIGHTS[i], ease_in_out(phase * 2.0))
        } else {
            lerp(HEIGHTS[i], 0.2, ease_in_out((phase - 0.5) * 2.0))
        };
        let h = max_h * s;
        let x = start_x + i as f32 * (bar_w + gap);
        p.rect_filled(
            Rect::from_center_size(Pos2::new(x, center.y), Vec2::new(bar_w, h)),
            CornerRadius::same(3),
            bar_color,
        );
    }
}

fn radial_glow(p: &egui::Painter, center: Pos2, rx: f32, ry: f32, color: Color32, stop: f32) {
    let mut mesh = Mesh::default();
    mesh.colored_vertex(center, color);
    let segments = 48;
    let rx = rx * stop.clamp(0.0, 1.0);
    let ry = ry * stop.clamp(0.0, 1.0);
    for i in 0..=segments {
        let angle = i as f32 / segments as f32 * std::f32::consts::TAU;
        mesh.colored_vertex(
            Pos2::new(center.x + rx * angle.cos(), center.y + ry * angle.sin()),
            Color32::TRANSPARENT,
        );
    }
    for i in 0..segments {
        mesh.add_triangle(0, 1 + i, 2 + i);
    }
    p.add(Shape::mesh(mesh));
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------
struct ModeChip {
    mode: JitterMode,
    name: &'static str,
    sub: &'static str,
}

const MODE_CHIPS: [ModeChip; 4] = [
    ModeChip {
        mode: JitterMode::Auto,
        name: "Auto",
        sub: "adaptive",
    },
    ModeChip {
        mode: JitterMode::Min40,
        name: "Low latency",
        sub: "40 ms",
    },
    ModeChip {
        mode: JitterMode::Low150,
        name: "Balanced",
        sub: "150 ms",
    },
    ModeChip {
        mode: JitterMode::Stable,
        name: "Smooth",
        sub: "400 ms",
    },
];

fn log_level_color(level: tracing::Level) -> Color32 {
    if level == tracing::Level::ERROR {
        PINK
    } else if level == tracing::Level::WARN {
        WARN
    } else if level == tracing::Level::INFO {
        ACCENT
    } else if level == tracing::Level::DEBUG {
        DIM
    } else {
        DISABLED
    }
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t.clamp(0.0, 1.0)
}

fn ease_in_out(t: f32) -> f32 {
    0.5 - 0.5 * (std::f32::consts::PI * t.clamp(0.0, 1.0)).cos()
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    Color32::from_rgba_unmultiplied(
        lerp(a.r() as f32, b.r() as f32, t) as u8,
        lerp(a.g() as f32, b.g() as f32, t) as u8,
        lerp(a.b() as f32, b.b() as f32, t) as u8,
        255,
    )
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn format_unix_ago(ts: Option<u64>) -> String {
    let Some(t) = ts else { return "n/a".into() };
    let diff = now_unix_secs().saturating_sub(t);
    if diff < 60 {
        format!("{diff}s ago")
    } else if diff < 3600 {
        format!("{}m ago", diff / 60)
    } else {
        format!("{}h ago", diff / 3600)
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn paired_text(ts: u64) -> String {    if ts == 0 {
        return "n/a".into();
    }
    let diff = now_unix_secs().saturating_sub(ts);
    if diff < 86_400 {
        "today".into()
    } else {
        format!("{}d ago", diff / 86_400)
    }
}

fn draw_qr_code(ui: &mut egui::Ui, url: &str, size: f32) {
    let Ok(code) = QrCode::with_error_correction_level(url.as_bytes(), EcLevel::M) else {
        return;
    };
    let w = code.width();
    let quiet = 2usize;
    let total = w + quiet * 2;
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(8), Color32::WHITE);
    let cell = rect.width() / total as f32;
    for y in 0..w {
        for x in 0..w {
            if code[(x, y)] == qrcode::Color::Dark {
                let min = Pos2::new(
                    rect.left() + (x + quiet) as f32 * cell,
                    rect.top() + (y + quiet) as f32 * cell,
                );
                painter.rect_filled(
                    Rect::from_min_size(min, Vec2::splat(cell)),
                    0.0,
                    Color32::BLACK,
                );
            }
        }
    }
}

fn draw_countdown_ring(ui: &mut egui::Ui, frac: f32, size: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let p = ui.painter();
    let center = rect.center();
    let r = size * 0.42;
    p.circle_stroke(center, r, Stroke::new(3.0_f32, LINE));
    let steps = (32.0 * frac.clamp(0.0, 1.0)).round() as usize;
    if steps >= 2 {
        let mut pts = Vec::with_capacity(steps + 1);
        for i in 0..=steps {
            let a = -std::f32::consts::FRAC_PI_2
                + (i as f32 / 32.0) * std::f32::consts::TAU;
            pts.push(Pos2::new(center.x + r * a.cos(), center.y + r * a.sin()));
        }
        p.add(Shape::line(pts, Stroke::new(3.0_f32, ACCENT)));
    }
}

// ---------------------------------------------------------------------------
// Tray
// ---------------------------------------------------------------------------
fn make_dot_icon(visual: TrayVisual) -> TrayIconData {
    let (r, g, b) = match visual {
        TrayVisual::Gray => (0x8b, 0x90, 0xb8),
        TrayVisual::Green => (0x5f, 0xd4, 0xa0),
        TrayVisual::Blue => (0x9a, 0xa8, 0xff),
        TrayVisual::Amber => (0xf0, 0xb8, 0x66),
        TrayVisual::Red => (0xff, 0x8f, 0xa3),
    };
    let size = 32usize;
    let mut rgba = vec![0u8; size * size * 4];
    let c = 15.5f32;
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - c;
            let dy = y as f32 - c;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = (y * size + x) * 4;
            if dist <= 12.5 {
                rgba[idx] = r;
                rgba[idx + 1] = g;
                rgba[idx + 2] = b;
                rgba[idx + 3] = 255;
            }
        }
    }
    TrayIconData::from_rgba(rgba, size as u32, size as u32).unwrap()
}

fn build_tray(ctx: &egui::Context, tx: std_mpsc::Sender<TrayAction>) -> TrayHandle {
    let (cmd_tx, cmd_rx) = std_mpsc::channel::<TrayCommand>();
    let ctx_tray = ctx.clone();

    std::thread::spawn(move || {
        let menu = Menu::new();
        let toggle_item = MenuItem::new("Stop streaming", true, None);
        let mute_item = MenuItem::new("Mute", true, None);
        let pair_item = MenuItem::new("Pair new phone", true, None);
        let buf_sub = Submenu::new("Buffer mode", true);
        let open_item = MenuItem::new("Open window", true, None);
        let exit_item = MenuItem::new("Exit", true, None);

        let mut mode_items: Vec<(MenuId, Option<JitterMode>)> = Vec::new();
        for (label, mode) in [
            ("Auto", Some(JitterMode::Auto)),
            ("Low latency 40 ms", Some(JitterMode::Min40)),
            ("Balanced 150 ms", Some(JitterMode::Low150)),
            ("Smooth 400 ms", Some(JitterMode::Stable)),
        ] {
            let item = MenuItem::new(label, true, None);
            mode_items.push((item.id().clone(), mode));
            let _ = buf_sub.append(&item);
        }

        let _ = menu.append(&toggle_item);
        let _ = menu.append(&mute_item);
        let _ = menu.append(&pair_item);
        let _ = menu.append(&buf_sub);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&open_item);
        let _ = menu.append(&exit_item);

        let id_toggle: MenuId = toggle_item.id().clone();
        let id_mute: MenuId = mute_item.id().clone();
        let id_pair: MenuId = pair_item.id().clone();
        let id_open: MenuId = open_item.id().clone();
        let id_exit: MenuId = exit_item.id().clone();

        let Ok(tray) = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip("Hushcast")
            .with_icon(make_dot_icon(TrayVisual::Gray))
            .build()
        else {
            return;
        };

        let tray_events = TrayIconEvent::receiver();
        let menu_events = MenuEvent::receiver();

        loop {
            let mut exit = false;
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    TrayCommand::SetVisual(visual) => {
                        let _ = tray.set_icon(Some(make_dot_icon(visual)));
                    }
                    TrayCommand::SetTooltip(text) => {
                        let _ = tray.set_tooltip(Some(text));
                    }
                    TrayCommand::SetToggleText(text) => {
                        toggle_item.set_text(text);
                    }
                    TrayCommand::SetMuteText(text) => {
                        mute_item.set_text(text);
                    }
                    TrayCommand::Exit => {
                        exit = true;
                        break;
                    }
                }
            }
            if exit {
                break;
            }

            // The tray icon and menu live on this thread, so pump its Win32
            // message queue here. This is what makes real clicks and menu
            // selections fire (the eframe event loop does not dispatch the
            // tray icon's hidden-window messages on all Windows versions).
            #[cfg(windows)]
            unsafe {
                let mut msg: MSG = std::mem::zeroed();
                while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }

            while let Ok(event) = tray_events.try_recv() {
                if let TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } = event
                {
                    let _ = tx.send(TrayAction::ToggleWindow);
                    ctx_tray.request_repaint();
                }
            }

            while let Ok(event) = menu_events.try_recv() {
                let action = if event.id == id_toggle {
                    Some(TrayAction::ToggleStream)
                } else if event.id == id_mute {
                    Some(TrayAction::ToggleMute)
                } else if event.id == id_pair {
                    Some(TrayAction::PairNewPhone)
                } else if event.id == id_open {
                    Some(TrayAction::OpenWindow)
                } else if event.id == id_exit {
                    Some(TrayAction::ExitApp)
                } else {
                    mode_items
                        .iter()
                        .find(|(id, _)| *id == event.id)
                        .map(|(_, mode)| TrayAction::SetBufferMode(*mode))
                };
                if let Some(action) = action {
                    let _ = tx.send(action);
                    ctx_tray.request_repaint();
                }
            }

            std::thread::sleep(Duration::from_millis(15));
        }

        drop(tray);
    });

    TrayHandle { tx: cmd_tx }
}

#[cfg(windows)]
fn extract_hwnd(cc: &eframe::CreationContext<'_>) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = cc.window_handle().ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

#[cfg(not(windows))]
fn extract_hwnd(_cc: &eframe::CreationContext<'_>) -> Option<isize> {
    None
}

#[cfg(windows)]
fn set_dark_titlebar(hwnd: isize) {
    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(hwnd: isize, attr: u32, value: *const i32, size: u32) -> i32;
    }
    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    const DWMWA_USE_IMMERSIVE_DARK_MODE_OLD: u32 = 19;
    let value: i32 = 1;
    unsafe {
        let size = std::mem::size_of::<i32>() as u32;
        if DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &value, size) != 0 {
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE_OLD, &value, size);
        }
    }
}

#[cfg(not(windows))]
fn set_dark_titlebar(_hwnd: isize) {}

#[cfg(windows)]
fn move_window_offscreen(hwnd: isize) {
    unsafe {
        SetWindowPos(
            hwnd as _,
            std::ptr::null_mut(),
            -32_000,
            -32_000,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

#[cfg(windows)]
fn move_window_to(hwnd: isize, pos: egui::Pos2) {
    unsafe {
        ShowWindow(hwnd as _, SW_RESTORE);
        SetWindowPos(
            hwnd as _,
            std::ptr::null_mut(),
            pos.x.round() as i32,
            pos.y.round() as i32,
            0,
            0,
            SWP_NOSIZE | SWP_SHOWWINDOW,
        );
        SetForegroundWindow(hwnd as _);
    }
}

#[cfg(not(windows))]
fn move_window_offscreen(_hwnd: isize) {}

#[cfg(not(windows))]
fn move_window_to(_hwnd: isize, _pos: egui::Pos2) {}

/// Add or remove the window's taskbar button while the window stays alive.
///
/// Used when the app is minimized to tray: the window keeps running off-screen
/// so the tray still works, but no taskbar button should be left behind.
/// Switching to a tool window and cycling the window's visibility makes the
/// shell rebuild its taskbar button entry.
#[cfg(windows)]
fn set_taskbar_visible(hwnd: isize, visible: bool) {
    let hwnd = hwnd as _;
    unsafe {
        let mut style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if visible {
            style &= !WS_EX_TOOLWINDOW;
            style |= WS_EX_APPWINDOW;
        } else {
            style |= WS_EX_TOOLWINDOW;
            style &= !WS_EX_APPWINDOW;
        }
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style as isize);
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
        );
        // Hide/show without activating so the shell picks up the new style.
        // The window is off-screen at this point, so nothing noticeably flashes.
        ShowWindow(hwnd, SW_HIDE);
        ShowWindow(hwnd, SW_SHOWNA);
    }
}

#[cfg(not(windows))]
fn set_taskbar_visible(_hwnd: isize, _visible: bool) {}

#[cfg(windows)]
fn set_window_capture_excluded(hwnd: isize, exclude: bool) {
    #[link(name = "user32")]
    extern "system" {
        fn SetWindowDisplayAffinity(hwnd: isize, dw_affinity: u32) -> i32;
    }
    const WDA_NONE: u32 = 0x0000_0000;
    const WDA_EXCLUDEFROMCAPTURE: u32 = 0x0000_0011;
    unsafe {
        let _ = SetWindowDisplayAffinity(hwnd, if exclude { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE });
    }
}

#[cfg(not(windows))]
fn set_window_capture_excluded(_hwnd: isize, _exclude: bool) {}
