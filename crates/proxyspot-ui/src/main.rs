#![cfg_attr(all(windows,not(debug_assertions)), windows_subsystem = "windows")]

#[cfg_attr(target_os = "linux", path="linux_backend.rs")]
mod backend;
mod qr;
mod tray;
#[cfg(windows)]
#[path = "../../window_bar.rs"]
mod window_bar;

use backend::BackendClient;
use eframe::egui::{self, Color32, Margin, RichText, Rounding, Stroke, Vec2};
use proxyspot_core::{
    check_for_update, download_and_apply_update, is_autostart_enabled, set_autostart, AppConfig,
    DaemonCommand, DaemonResponse, DeviceInfo, DiagnosticsReport, HotspotState, ProxyProfile,
    ProxyProtocol, RoutingPolicy, ServiceStatusSnapshot, ShareMode, UpdateInfo,
};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tray::{AppTray, TrayAction};

const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

// Design palette (Deep Obsidian + Emerald)
const BG_CANVAS: Color32 = Color32::from_rgb(11, 17, 32);
const BG_SIDEBAR: Color32 = Color32::from_rgb(15, 23, 42);
const BG_CARD: Color32 = Color32::from_rgb(20, 30, 51);
const BORDER_SUBTLE: Color32 = Color32::from_rgb(38, 52, 79);
const ACCENT_EMERALD: Color32 = Color32::from_rgb(16, 185, 129);
const ACCENT_EMERALD_BRIGHT: Color32 = Color32::from_rgb(52, 211, 153);
const ACCENT_AMBER: Color32 = Color32::from_rgb(245, 158, 11);
const ACCENT_ROSE: Color32 = Color32::from_rgb(239, 68, 68);
const ACCENT_SKY: Color32 = Color32::from_rgb(56, 189, 248);
const TEXT_MUTED: Color32 = Color32::from_rgb(148, 163, 184);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavPage {
    Dashboard,
    Proxy,
    Devices,
    Settings,
}

enum UpdateMsg {
    Checked(Result<UpdateInfo, String>),
    Applied(Result<(), String>),
}

struct ProxySpotApp {
    backend: BackendClient,
    tray: Option<AppTray>,
    page: NavPage,
    status: ServiceStatusSnapshot,
    draft_config: AppConfig,
    diagnostics: Option<DiagnosticsReport>,
    heal_log: Vec<String>,
    toast: Option<(String, bool, Instant)>,
    show_password: bool,
    autostart_enabled: bool,
    last_poll: Instant,
    start_minimized: bool,
    applied_minimized: bool,

    // QR cache
    qr_payload_cached: String,
    qr_texture: Option<egui::TextureHandle>,

    // Updater state
    update_info: Option<UpdateInfo>,
    update_status: String,
    update_busy: bool,
    update_rx: mpsc::Receiver<UpdateMsg>,
    update_tx: mpsc::Sender<UpdateMsg>,

    // New proxy profile form
    new_name: String,
    new_protocol: ProxyProtocol,
    new_host: String,
    new_port: String,
    new_user: String,
    new_pass: String,
}

impl ProxySpotApp {
    fn new(cc: &eframe::CreationContext<'_>, start_minimized: bool) -> Self {
        apply_modern_theme(&cc.egui_ctx);

        let mut backend = BackendClient::new();
        let status = match backend.send(DaemonCommand::GetStatus) {
            DaemonResponse::Status(s) => s,
            response => ServiceStatusSnapshot {
                state: HotspotState::Stopped,
                last_error: match response {
                    DaemonResponse::Error(e) => Some(e),
                    _ => None,
                },
                active_proxy_label: None,
                proxy_reachable: false,
                ap_interface_name: None,
                fake_ip_entries: 0,
                total_rx_bytes: 0,
                total_tx_bytes: 0,
                devices: Vec::new(),
                config: AppConfig::load_or_default(),
            },
        };
        let draft_config = status.config.clone();
        let diagnostics = match backend.send(DaemonCommand::RunDiagnostics) {
            DaemonResponse::Diagnostics(d) => Some(d),
            _ => None,
        };

        let (update_tx, update_rx) = mpsc::channel();
        let mut app = Self {
            backend,
            tray: AppTray::try_new(),
            page: NavPage::Dashboard,
            status,
            draft_config,
            diagnostics,
            heal_log: Vec::new(),
            toast: None,
            show_password: false,
            autostart_enabled: is_autostart_enabled(),
            last_poll: Instant::now(),
            start_minimized,
            applied_minimized: false,
            qr_payload_cached: String::new(),
            qr_texture: None,
            update_info: None,
            update_status: format!("Current version: v{}", APP_VERSION),
            update_busy: false,
            update_rx,
            update_tx,
            new_name: String::new(),
            new_protocol: ProxyProtocol::Socks5,
            new_host: "127.0.0.1".into(),
            new_port: "10808".into(),
            new_user: String::new(),
            new_pass: String::new(),
        };

        // Trigger silent background update check on startup
        app.trigger_update_check();

        // Optional auto-start hotspot on launch
        if app.draft_config.auto_start_hotspot && app.status.state == HotspotState::Stopped && app.status.last_error.is_none() {
            app.toggle_hotspot();
        }

        app
    }

    fn show_toast(&mut self, msg: impl Into<String>, is_err: bool) {
        self.toast = Some((msg.into(), is_err, Instant::now()));
    }

    fn trigger_update_check(&mut self) {
        if self.update_busy {
            return;
        }
        self.update_busy = true;
        self.update_status = "Checking GitHub Releases...".into();
        let cfg = self.status.config.clone();
        let tx = self.update_tx.clone();
        std::thread::spawn(move || {
            let res = check_for_update(APP_VERSION, &cfg).map_err(|e| e.to_string());
            let _ = tx.send(UpdateMsg::Checked(res));
        });
    }

    fn trigger_update_install(&mut self, url: String) {
        if self.update_busy {
            return;
        }
        self.update_busy = true;
        self.update_status = "Downloading update & preparing restart...".into();
        let cfg = self.status.config.clone();
        let tx = self.update_tx.clone();
        std::thread::spawn(move || {
            let res = download_and_apply_update(&url, &cfg).map_err(|e| e.to_string());
            let _ = tx.send(UpdateMsg::Applied(res));
        });
    }

    fn refresh_status(&mut self) {
        match self.backend.send(DaemonCommand::GetStatus) {
            DaemonResponse::Status(s) => self.status = s,
            DaemonResponse::Error(e) => {
                self.status.state = HotspotState::Error;
                self.status.last_error = Some(e);
            }
            _ => {}
        }
        self.last_poll = Instant::now();
    }

    fn save_config(&mut self, silent: bool) {
        match self
            .backend
            .send(DaemonCommand::UpdateConfig(self.draft_config.clone()))
        {
            DaemonResponse::Status(s) => {
                #[cfg(target_os = "linux")]
                { self.draft_config = s.config.clone(); }
                self.status = s;
                if !silent {
                    self.show_toast("Settings saved.", false);
                }
            }
            DaemonResponse::Error(e) => self.show_toast(e, true),
            _ => {}
        }
    }

    fn toggle_hotspot(&mut self) {
        let is_on = matches!(
            self.status.state,
            HotspotState::Running | HotspotState::Starting | HotspotState::KillSwitchTripped
        );
        if is_on {
            if let DaemonResponse::Status(s) = self.backend.send(DaemonCommand::StopHotspot) {
                self.status = s;
                self.show_toast("Hotspot stopped.", false);
            }
        } else {
            self.save_config(true);
            match self.backend.send(DaemonCommand::StartHotspot) {
                DaemonResponse::Status(s) => {
                    self.status = s;
                    self.show_toast(
                        format!(
                            "Broadcasting '{}' — scan the QR code on your phone!",
                            self.draft_config.hotspot.ssid
                        ),
                        false,
                    );
                }
                DaemonResponse::Error(e) => self.show_toast(e, true),
                _ => {}
            }
        }
    }

    fn detect_system_proxy(&mut self) {
        match self.backend.send(DaemonCommand::DetectSystemProxy) {
            DaemonResponse::DetectedProxy(Some(prof)) => {
                let id = prof.id.clone();
                self.draft_config.profiles.retain(|p| p.id != id);
                self.draft_config.routing.auto_hook_system_proxy = true;
                self.draft_config.profiles.insert(0, prof.clone());
                self.draft_config.active_profile_id = Some(id);
                self.save_config(true);
                self.show_toast(format!("Hooked system proxy: {}", prof.addr()), false);
            }
            DaemonResponse::DetectedProxy(None) => {
                self.show_toast(
                    "No active system proxy found. Enable your proxy app or select a profile below.",
                    true,
                );
            }
            _ => {}
        }
    }

    fn ensure_qr_texture(&mut self, ctx: &egui::Context) {
        let payload = self.draft_config.hotspot.wifi_qr_payload();
        if payload != self.qr_payload_cached || self.qr_texture.is_none() {
            if let Some(img) = qr::generate_qr_image(&payload, 6) {
                let tex = ctx.load_texture("wifi-qr", img, egui::TextureOptions::NEAREST);
                self.qr_texture = Some(tex);
                self.qr_payload_cached = payload;
            }
        }
    }
}

fn apply_modern_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG_CANVAS;
    visuals.window_fill = BG_CARD;
    visuals.extreme_bg_color = Color32::from_rgb(15, 23, 42);
    visuals.faint_bg_color = Color32::from_rgb(24, 36, 61);
    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(30, 41, 59);
    visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(30, 41, 59);
    visuals.widgets.inactive.rounding = Rounding::same(7.0);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(43, 58, 82);
    visuals.widgets.hovered.rounding = Rounding::same(7.0);
    visuals.widgets.active.bg_fill = ACCENT_EMERALD;
    visuals.widgets.active.rounding = Rounding::same(7.0);
    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(16, 185, 129, 45);
    visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT_EMERALD_BRIGHT);
    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = Vec2::new(10.0, 8.0);
    style.spacing.button_padding = Vec2::new(12.0, 7.0);
    ctx.set_style(style);
}

fn draw_status_dot(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.5, color);
}

fn card_frame() -> egui::Frame {
    egui::Frame::none()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
        .rounding(Rounding::same(10.0))
        .inner_margin(Margin::same(16.0))
}

impl eframe::App for ProxySpotApp {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if !self.backend.is_using_daemon() {
            self.backend.shutdown_local();
        }
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.start_minimized && !self.applied_minimized {
            self.applied_minimized = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }

        // Poll async updater messages
        while let Ok(msg) = self.update_rx.try_recv() {
            self.update_busy = false;
            match msg {
                UpdateMsg::Checked(Ok(info)) => {
                    if info.update_available {
                        self.update_status = format!("New version v{} available!", info.latest_version);
                    } else {
                        self.update_status = format!("You're up to date (v{}).", APP_VERSION);
                    }
                    self.update_info = Some(info);
                }
                UpdateMsg::Checked(Err(e)) => {
                    self.update_status = format!("Update check failed: {}", e);
                }
                UpdateMsg::Applied(Ok(())) => {
                    self.show_toast("Update downloaded! Restarting ProxySpot...", false);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                UpdateMsg::Applied(Err(e)) => {
                    self.update_status = format!("Update install failed: {}", e);
                    self.show_toast(format!("Update failed: {}", e), true);
                }
            }
        }

        // Poll tray menu events
        if let Some(ref tray) = self.tray {
            if let Some(action) = tray.poll_action() {
                match action {
                    TrayAction::ShowWindow => {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    }
                    TrayAction::ToggleHotspot => self.toggle_hotspot(),
                    TrayAction::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                }
            }
        }

        // Auto-expire toast after 6s
        if let Some((_, _, when)) = self.toast {
            if when.elapsed() > Duration::from_secs(6) {
                self.toast = None;
            }
        }

        if self.last_poll.elapsed() >= Duration::from_millis(480) {
            self.refresh_status();
        }
        ctx.request_repaint_after(Duration::from_millis(250));

        #[cfg(windows)]
        window_bar::show(ctx, "ProxySpot", true, self.tray.is_some());

        // Left Sidebar Navigation
        egui::SidePanel::left("sidebar")
            .resizable(false)
            .exact_width(205.0)
            .frame(
                egui::Frame::none()
                    .fill(BG_SIDEBAR)
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                    .inner_margin(Margin::same(14.0)),
            )
            .show(ctx, |ui| {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(if cfg!(windows) { "Hotspot" } else { "ProxySpot" })
                        .size(22.0)
                        .strong()
                        .color(ACCENT_EMERALD_BRIGHT),
                );
                ui.label(
                    RichText::new("Transparent Proxy Hotspot")
                        .size(11.0)
                        .color(TEXT_MUTED),
                );
                ui.add_space(16.0);

                let devices_label = if self.status.devices.is_empty() {
                    "Devices".to_string()
                } else {
                    format!("Devices ({})", self.status.devices.len())
                };
                let nav_items = [
                    (NavPage::Dashboard, "Dashboard".to_string()),
                    (NavPage::Proxy, "Proxy & Routing".to_string()),
                    (NavPage::Devices, devices_label),
                    (NavPage::Settings, "Settings & Updates".to_string()),
                ];

                for (page, label) in nav_items {
                    let selected = self.page == page;
                    let fill = if selected {
                        Color32::from_rgba_unmultiplied(16, 185, 129, 36)
                    } else {
                        Color32::TRANSPARENT
                    };
                    let text_color = if selected {
                        ACCENT_EMERALD_BRIGHT
                    } else {
                        Color32::from_rgb(203, 213, 225)
                    };
                    let btn = egui::Button::new(RichText::new(label).size(14.0).color(text_color))
                        .fill(fill)
                        .stroke(if selected {
                            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(16, 185, 129, 90))
                        } else {
                            Stroke::NONE
                        })
                        .min_size(Vec2::new(175.0, 36.0));
                    if ui.add(btn).clicked() {
                        self.page = page;
                    }
                    ui.add_space(2.0);
                }

                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.label(
                        RichText::new(format!("v{}  |  {}", APP_VERSION, if self.backend.is_using_daemon() {"Service"} else {"Standalone"}))
                            .size(11.0)
                            .color(TEXT_MUTED),
                    );
                    ui.add_space(4.0);
                    let (dot, text) = if self.draft_config.routing.share_mode == ShareMode::Direct {
                        (ACCENT_SKY, "Direct Wi-Fi Mode")
                    } else if self.status.proxy_reachable {
                        (ACCENT_EMERALD_BRIGHT, "Upstream Proxy Online")
                    } else {
                        (ACCENT_AMBER, "Proxy Idle / Checking")
                    };
                    ui.horizontal(|ui| {
                        draw_status_dot(ui, dot);
                        ui.label(RichText::new(text).size(11.5).color(TEXT_MUTED));
                    });
                    ui.separator();
                    ui.label(
                        RichText::new(format!(
                            "Down {}   Up {}",
                            format_bytes(self.status.total_rx_bytes),
                            format_bytes(self.status.total_tx_bytes)
                        ))
                        .size(11.5)
                        .color(Color32::from_rgb(203, 213, 225)),
                    );
                });
            });

        // Main Central Panel
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(BG_CANVAS).inner_margin(Margin::same(20.0)))
            .show(ctx, |ui| {
                // Update available banner
                if let Some(info) = self.update_info.clone() {
                    if info.update_available {
                        egui::Frame::none()
                            .fill(Color32::from_rgba_unmultiplied(56, 189, 248, 28))
                            .stroke(Stroke::new(1.0_f32, ACCENT_SKY))
                            .rounding(Rounding::same(8.0))
                            .inner_margin(Margin::symmetric(12.0, 8.0))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(format!(
                                            "Update available: v{} (you have v{})",
                                            info.latest_version, info.current_version
                                        ))
                                        .strong()
                                        .color(ACCENT_SKY),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if let Some(url) = info.download_url {
                                                if ui
                                                    .add_enabled(
                                                        !self.update_busy,
                                                        egui::Button::new(
                                                            RichText::new("Install Update Now")
                                                                .color(Color32::WHITE),
                                                        )
                                                        .fill(ACCENT_SKY),
                                                    )
                                                    .clicked()
                                                {
                                                    self.trigger_update_install(url);
                                                }
                                            }
                                        },
                                    );
                                });
                            });
                        ui.add_space(10.0);
                    }
                }

                // Toast / Error banner (deduplicated)
                let toast_msg = self.toast.as_ref().map(|(m, _, _)| m.clone());
                if let Some((ref msg, is_err, _)) = self.toast.clone() {
                    let accent = if is_err { ACCENT_ROSE } else { ACCENT_EMERALD_BRIGHT };
                    egui::Frame::none()
                        .fill(if is_err {
                            Color32::from_rgba_unmultiplied(239, 68, 68, 26)
                        } else {
                            Color32::from_rgba_unmultiplied(16, 185, 129, 26)
                        })
                        .stroke(Stroke::new(1.0_f32, accent))
                        .rounding(Rounding::same(8.0))
                        .inner_margin(Margin::symmetric(12.0, 8.0))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(msg).color(accent));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.small_button("Dismiss").clicked() {
                                            self.toast = None;
                                        }
                                    },
                                );
                            });
                        });
                    ui.add_space(10.0);
                } else if let Some(ref err) = self.status.last_error {
                    if toast_msg.as_deref() != Some(err.as_str()) {
                        egui::Frame::none()
                            .fill(Color32::from_rgba_unmultiplied(239, 68, 68, 26))
                            .stroke(Stroke::new(1.0_f32, ACCENT_ROSE))
                            .rounding(Rounding::same(8.0))
                            .inner_margin(Margin::symmetric(12.0, 8.0))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(format!("Engine notice: {}", err))
                                        .color(ACCENT_ROSE),
                                );
                            });
                        ui.add_space(10.0);
                    }
                }

                egui::ScrollArea::vertical().show(ui, |ui| match self.page {
                    NavPage::Dashboard => self.ui_dashboard(ctx, ui),
                    NavPage::Proxy => self.ui_proxy(ui),
                    NavPage::Devices => self.ui_devices(ui),
                    NavPage::Settings => self.ui_settings(ui),
                });
            });
    }
}

impl ProxySpotApp {
    fn ui_dashboard(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        self.ensure_qr_texture(ctx);

        let is_active = matches!(
            self.status.state,
            HotspotState::Running | HotspotState::Starting | HotspotState::KillSwitchTripped
        );

        // Hero Power Card
        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    let (badge_text, badge_color) = match self.status.state {
                        HotspotState::Stopped => ("OFFLINE", TEXT_MUTED),
                        HotspotState::Starting => ("STARTING...", ACCENT_AMBER),
                        HotspotState::Running => ("BROADCASTING WI-FI", ACCENT_EMERALD_BRIGHT),
                        HotspotState::KillSwitchTripped => ("KILL SWITCH HOLDING", ACCENT_AMBER),
                        HotspotState::Error => ("ERROR", ACCENT_ROSE),
                    };
                    ui.label(RichText::new(badge_text).size(12.0).strong().color(badge_color));
                    ui.label(
                        RichText::new(if is_active {
                            format!("Hotspot '{}' is Live", self.draft_config.hotspot.ssid)
                        } else if self.draft_config.routing.share_mode == ShareMode::Direct {
                            "Ready to Share Internet Over Wi-Fi (No Proxy)".into()
                        } else {
                            "Ready to Share Your Proxy Over Wi-Fi".into()
                        })
                        .size(20.0)
                        .strong(),
                    );
                    ui.label(
                        RichText::new(if self.draft_config.routing.share_mode == ShareMode::Direct {
                            "Standard Wi-Fi hotspot mode — shares your PC's direct internet connection."
                        } else {
                            "Join from any phone or laptop — no proxy IP, port, or client app required."
                        })
                        .size(12.5)
                        .color(TEXT_MUTED),
                    );
                });

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let btn_label = if is_active {
                        "Stop Hotspot"
                    } else {
                        "Start Hotspot"
                    };
                    let btn_fill = if is_active {
                        ACCENT_ROSE
                    } else {
                        ACCENT_EMERALD
                    };
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(btn_label)
                                    .size(15.0)
                                    .strong()
                                    .color(Color32::WHITE),
                            )
                            .fill(btn_fill)
                            .rounding(Rounding::same(8.0))
                            .min_size(Vec2::new(150.0, 42.0)),
                        )
                        .clicked()
                    {
                        self.toggle_hotspot();
                    }
                });
            });
        });

        ui.add_space(14.0);

        // Two-column layout: Wi-Fi Credentials + Instant QR
        ui.columns(2, |cols| {
            card_frame().show(&mut cols[0], |ui| {
                ui.set_min_height(220.0);
                ui.label(RichText::new("Wi-Fi Credentials").size(15.0).strong());
                ui.add_space(8.0);

                let field_w = (ui.available_width() - 8.0).max(140.0);
                ui.label(RichText::new("Network Name (SSID)").size(12.0).color(TEXT_MUTED));
                ui.add(
                    egui::TextEdit::singleline(&mut self.draft_config.hotspot.ssid)
                        .desired_width(field_w),
                );
                ui.add_space(6.0);

                ui.label(
                    RichText::new("WPA2 Password (min 8 chars)")
                        .size(12.0)
                        .color(TEXT_MUTED),
                );
                ui.horizontal(|ui| {
                    let pw_w = (ui.available_width() - 125.0).max(100.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut self.draft_config.hotspot.passphrase)
                            .password(!self.show_password)
                            .desired_width(pw_w),
                    );
                    if ui
                        .button(if self.show_password { "Hide" } else { "Show" })
                        .clicked()
                    {
                        self.show_password = !self.show_password;
                    }
                    if ui.button("Copy").clicked() {
                        ui.ctx()
                            .copy_text(self.draft_config.hotspot.passphrase.clone());
                        self.show_toast("Wi-Fi password copied!", false);
                    }
                });

                #[cfg(target_os = "linux")]
                {
                    ui.label(RichText::new("Wi-Fi interface (blank for auto)").size(12.0).color(TEXT_MUTED));
                    let mut nic = self.draft_config.hotspot.preferred_adapter.clone().unwrap_or_default();
                    if ui.text_edit_singleline(&mut nic).changed() {
                        self.draft_config.hotspot.preferred_adapter = (!nic.is_empty()).then_some(nic);
                    }
                }
                ui.add_space(12.0);
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Save Wi-Fi Settings").clicked() {
                        self.save_config(false);
                    }
                    if let Some(ref iface) = self.status.ap_interface_name {
                        ui.label(
                            RichText::new(format!("Adapter: {}", iface))
                                .size(11.0)
                                .color(TEXT_MUTED),
                        );
                    }
                });
            });

            card_frame().show(&mut cols[1], |ui| {
                ui.set_min_height(220.0);
                ui.vertical_centered(|ui| {
                    ui.label(RichText::new("Scan to Join").size(15.0).strong());
                    ui.label(
                        RichText::new("Point your phone camera here to connect instantly")
                            .size(11.5)
                            .color(TEXT_MUTED),
                    );
                    ui.add_space(10.0);
                    if let Some(ref tex) = self.qr_texture {
                        // Fixed square container so the white QR border never stretches horizontally!
                        ui.allocate_ui(Vec2::splat(164.0), |ui| {
                            egui::Frame::none()
                                .fill(Color32::WHITE)
                                .rounding(Rounding::same(10.0))
                                .inner_margin(Margin::same(6.0))
                                .show(ui, |ui| {
                                    ui.add(
                                        egui::Image::new(tex)
                                            .fit_to_exact_size(Vec2::splat(152.0)),
                                    );
                                });
                        });
                    }
                });
            });
        });

        ui.add_space(14.0);

        // Share Mode + Upstream Proxy Card
        card_frame().show(ui, |ui| {
            let mut mode_changed = false;
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Sharing Mode:").size(14.0).strong());
                for (mode, label, color) in [
                    (ShareMode::Proxy, "Transparent Proxy", ACCENT_EMERALD),
                    (ShareMode::Direct, "Normal Wi-Fi (No Proxy)", ACCENT_SKY),
                ] {
                    let selected = self.draft_config.routing.share_mode == mode;
                    let btn = egui::Button::new(
                        RichText::new(label)
                            .strong()
                            .color(if selected { Color32::WHITE } else { TEXT_MUTED }),
                    )
                    .fill(if selected {
                        color
                    } else {
                        Color32::from_rgb(30, 41, 59)
                    });
                    if ui.add(btn).clicked() && !selected {
                        self.draft_config.routing.share_mode = mode;
                        mode_changed = true;
                    }
                }
            });
            if mode_changed {
                self.save_config(false);
            }

            if self.draft_config.routing.share_mode == ShareMode::Proxy {
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    let label = self
                        .status
                        .active_proxy_label
                        .as_deref()
                        .unwrap_or("No proxy selected — click Auto-Detect or open Proxy & Routing");
                    ui.label(RichText::new("Upstream Proxy:").size(12.5).color(TEXT_MUTED));
                    ui.label(RichText::new(label).size(12.5).color(ACCENT_EMERALD_BRIGHT));
                    if ui.button("Auto-Detect System Proxy").clicked() {
                        self.detect_system_proxy();
                    }
                });
            }

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(6.0);

            let mut changed = false;
            ui.horizontal_wrapped(|ui| {
                if self.draft_config.routing.share_mode == ShareMode::Proxy {
                    if ui
                        .checkbox(&mut self.draft_config.routing.kill_switch, "Proxy Kill Switch")
                        .changed()
                    {
                        changed = true;
                    }
                    if ui
                        .checkbox(
                            &mut self.draft_config.routing.block_quic_udp_443,
                            "Block QUIC (UDP 443)",
                        )
                        .changed()
                    {
                        changed = true;
                    }
                }
                if ui
                    .checkbox(&mut self.autostart_enabled, "Launch at login")
                    .changed()
                {
                    if let Err(e) = set_autostart(self.autostart_enabled, None) {
                        self.show_toast(format!("Startup setting failed: {}", e), true);
                        self.autostart_enabled = is_autostart_enabled();
                    } else {
                        self.show_toast(
                            if self.autostart_enabled {
                                "ProxySpot will launch at login."
                            } else {
                                "Auto-launch disabled."
                            },
                            false,
                        );
                    }
                }
            });
            if changed {
                self.save_config(true);
            }
        });
    }

    fn ui_proxy(&mut self, ui: &mut egui::Ui) {
        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Upstream Proxy Profiles").size(16.0).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Detect System Proxy").clicked() {
                        self.detect_system_proxy();
                    }
                });
            });
            ui.add_space(8.0);

            if ui
                .checkbox(
                    &mut self.draft_config.routing.auto_hook_system_proxy,
                    "Prefer system proxy when available",
                )
                .changed()
            {
                self.save_config(false);
            }
            let mut remove_id: Option<String> = None;
            let mut selection_changed = false;
            for prof in &self.draft_config.profiles {
                let selected = self.draft_config.active_profile_id.as_deref() == Some(&prof.id);
                egui::Frame::none()
                    .fill(if selected {
                        Color32::from_rgba_unmultiplied(16, 185, 129, 22)
                    } else {
                        Color32::from_rgb(15, 23, 42)
                    })
                    .stroke(Stroke::new(
                        1.0_f32,
                        if selected { ACCENT_EMERALD } else { BORDER_SUBTLE },
                    ))
                    .rounding(Rounding::same(8.0))
                    .inner_margin(Margin::symmetric(12.0, 8.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let manual = !self.draft_config.routing.auto_hook_system_proxy;
                            if ui.radio(selected && manual, "").clicked() {
                                self.draft_config.routing.auto_hook_system_proxy = false;
                                self.draft_config.active_profile_id = Some(prof.id.clone());
                                selection_changed = true;
                            }
                            ui.label(RichText::new(&prof.name).strong());
                            ui.label(
                                RichText::new(format!(
                                    "[{}] {}",
                                    prof.protocol.as_str(),
                                    prof.addr()
                                ))
                                .monospace()
                                .color(TEXT_MUTED),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.small_button("Remove").clicked() {
                                        remove_id = Some(prof.id.clone());
                                    }
                                },
                            );
                        });
                    });
                ui.add_space(4.0);
            }
            if selection_changed {
                self.save_config(false);
            }
            if let Some(id) = remove_id {
                self.draft_config.profiles.retain(|p| p.id != id);
                if self.draft_config.active_profile_id.as_deref() == Some(&id) {
                    self.draft_config.active_profile_id =
                        self.draft_config.profiles.first().map(|p| p.id.clone());
                }
                self.save_config(false);
            }
        });

        ui.add_space(14.0);

        card_frame().show(ui, |ui| {
            ui.label(RichText::new("Add Custom Proxy").size(15.0).strong());
            ui.add_space(8.0);
            egui::Grid::new("add_proxy_grid")
                .num_columns(4)
                .spacing([10.0, 8.0])
                .show(ui, |ui| {
                    ui.label("Name:");
                    ui.text_edit_singleline(&mut self.new_name);
                    ui.label("Protocol:");
                    egui::ComboBox::from_id_salt("new_proto")
                        .selected_text(self.new_protocol.as_str())
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.new_protocol, ProxyProtocol::Socks5, "SOCKS5");
                            ui.selectable_value(
                                &mut self.new_protocol,
                                ProxyProtocol::Http,
                                "HTTP CONNECT",
                            );
                        });
                    ui.end_row();

                    ui.label("Host:");
                    ui.text_edit_singleline(&mut self.new_host);
                    ui.label("Port:");
                    ui.text_edit_singleline(&mut self.new_port);
                    ui.end_row();

                    ui.label("Username:");
                    ui.text_edit_singleline(&mut self.new_user);
                    ui.label("Password:");
                    ui.add(egui::TextEdit::singleline(&mut self.new_pass).password(true));
                    ui.end_row();
                });

            ui.add_space(8.0);
            if ui
                .add(
                    egui::Button::new(RichText::new("Add & Select Profile").color(Color32::WHITE))
                        .fill(ACCENT_EMERALD),
                )
                .clicked()
            {
                if let Ok(port) = self.new_port.trim().parse::<u16>() {
                    let name = if self.new_name.trim().is_empty() {
                        format!(
                            "{} ({}:{})",
                            self.new_protocol.as_str(),
                            self.new_host.trim(),
                            port
                        )
                    } else {
                        self.new_name.trim().to_string()
                    };
                    let id = format!(
                        "prof-{}",
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis())
                            .unwrap_or(0)
                    );
                    let prof = ProxyProfile {
                        id: id.clone(),
                        name,
                        protocol: self.new_protocol,
                        host: self.new_host.trim().to_string(),
                        port,
                        username: (!self.new_user.trim().is_empty())
                            .then(|| self.new_user.trim().into()),
                        password: (!self.new_pass.is_empty()).then(|| self.new_pass.clone()),
                    };
                    self.draft_config.routing.auto_hook_system_proxy = false;
                    self.draft_config.profiles.push(prof);
                    self.draft_config.active_profile_id = Some(id);
                    self.new_name.clear();
                    self.save_config(false);
                } else {
                    self.show_toast("Please enter a valid port number.", true);
                }
            }
        });
    }

    fn ui_devices(&mut self, ui: &mut egui::Ui) {
        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Connected Devices").size(16.0).strong());
                if !self.status.devices.is_empty() {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new("Updates every second").size(11.5).color(TEXT_MUTED));
                    });
                }
            });
            ui.label(
                RichText::new(
                    "Live speeds and session totals for each connected device.",
                )
                .size(12.0)
                .color(TEXT_MUTED),
            );
            ui.add_space(10.0);

            if self.status.devices.is_empty() {
                ui.label(
                    RichText::new(
                        "No devices connected yet. Start the hotspot on the Dashboard and scan the QR code to join.",
                    )
                    .color(TEXT_MUTED),
                );
                return;
            }

            let mut policy_change: Option<(std::net::Ipv4Addr, RoutingPolicy)> = None;
            for dev in &self.status.devices {
                egui::Frame::none()
                    .fill(Color32::from_rgb(15, 23, 42))
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                    .rounding(Rounding::same(8.0))
                    .inner_margin(Margin::symmetric(12.0, 10.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            let name = if dev.hostname.is_empty() {
                                "Connected device"
                            } else {
                                dev.hostname.as_str()
                            };
                            ui.label(RichText::new(name).strong().size(14.0));
                            ui.label(RichText::new(format!("{}   {}",dev.ip, dev.mac)).size(11.5).color(TEXT_MUTED));
                        });
                        ui.add_space(4.0);
                        ui.columns(2, |cols| {
                            traffic_stat(
                                &mut cols[0], "Download", dev.rx_bps, dev.rx_bytes,
                                dev.traffic_available, ACCENT_EMERALD_BRIGHT,
                            );
                            traffic_stat(
                                &mut cols[1], "Upload", dev.tx_bps, dev.tx_bytes,
                                dev.traffic_available, ACCENT_SKY,
                            );
                        });
                        if !dev.traffic_available {
                            ui.label(RichText::new("Waiting for device counters").size(11.5).color(ACCENT_AMBER));
                        }
                        if self.status.config.routing.share_mode == ShareMode::Proxy {
                            ui.separator();
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Routing").size(12.0).color(TEXT_MUTED));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        for (pol, label, active_col) in [
                                            (RoutingPolicy::Block, "Block", ACCENT_ROSE),
                                            (RoutingPolicy::Direct, "Direct", ACCENT_AMBER),
                                            (RoutingPolicy::Proxy, "Proxy", ACCENT_EMERALD),
                                        ] {
                                            let selected = dev.policy == pol;
                                            let btn = egui::Button::new(
                                                RichText::new(label).color(if selected {
                                                    Color32::WHITE
                                                } else {
                                                    TEXT_MUTED
                                                }),
                                            )
                                            .fill(if selected {
                                                active_col
                                            } else {
                                                Color32::from_rgb(30, 41, 59)
                                            });
                                            if ui.add(btn).clicked() && !selected {
                                                policy_change = Some((dev.ip, pol));
                                            }
                                        }
                                    },
                                );
                            });
                        }
                    });
                ui.add_space(6.0);
            }

            if let Some((ip, policy)) = policy_change {
                if let DaemonResponse::Status(s) = self
                    .backend
                    .send(DaemonCommand::SetDevicePolicy { ip, policy })
                {
                    self.status = s;
                }
            }
        });
    }

    fn ui_settings(&mut self, ui: &mut egui::Ui) {
        // Startup & Automation Card
        card_frame().show(ui, |ui| {
            ui.label(RichText::new("Startup & Automation").size(16.0).strong());
            ui.add_space(8.0);

            if ui
                .checkbox(
                    &mut self.autostart_enabled,
                    "Launch ProxySpot at login",
                )
                .changed()
            {
                if let Err(e) = set_autostart(self.autostart_enabled, None) {
                    self.show_toast(format!("Auto-launch failed: {}", e), true);
                    self.autostart_enabled = is_autostart_enabled();
                } else {
                    self.show_toast("Startup preference updated.", false);
                }
            }

            if ui
                .checkbox(
                    &mut self.draft_config.auto_start_hotspot,
                    "Automatically start hotspot when ProxySpot opens",
                )
                .changed()
            {
                self.save_config(false);
            }
        });

        ui.add_space(14.0);

        // Built-in App Updater Card
        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new("App Updates").size(16.0).strong());
                    ui.label(RichText::new(&self.update_status).size(12.5).color(TEXT_MUTED));
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(!self.update_busy, egui::Button::new("Check for Updates"))
                        .clicked()
                    {
                        self.trigger_update_check();
                    }
                    if let Some(info) = self.update_info.clone() {
                        if info.update_available {
                            #[cfg(target_os = "linux")]
                            ui.hyperlink_to("Linux packages", &info.release_url);
                            if let Some(url) = info.download_url {
                                if ui
                                    .add_enabled(
                                        !self.update_busy,
                                        egui::Button::new(
                                            RichText::new(format!("Install v{}", info.latest_version))
                                                .color(Color32::WHITE),
                                        )
                                        .fill(ACCENT_SKY),
                                    )
                                    .clicked()
                                {
                                    self.trigger_update_install(url);
                                }
                            }
                        }
                    }
                });
            });
        });

        ui.add_space(14.0);

        // Diagnostics & Self-Healer Card
        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Diagnostics & Hotspot Self-Healer").size(16.0).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("Run Self-Healer").color(Color32::WHITE),
                            )
                            .fill(ACCENT_EMERALD),
                        )
                        .clicked()
                    {
                        if let DaemonResponse::HealResult { actions, report } =
                            self.backend.send(DaemonCommand::RunSelfHealer)
                        {
                            self.heal_log = actions;
                            self.diagnostics = Some(report);
                            self.show_toast("Self-Healer finished.", false);
                        }
                    }
                    if ui.button("Refresh").clicked() {
                        if let DaemonResponse::Diagnostics(d) =
                            self.backend.send(DaemonCommand::RunDiagnostics)
                        {
                            self.diagnostics = Some(d);
                        }
                    }
                });
            });
            ui.add_space(8.0);

            if !self.heal_log.is_empty() {
                for line in &self.heal_log {
                    ui.label(RichText::new(format!("- {}", line)).color(ACCENT_EMERALD_BRIGHT));
                }
                ui.add_space(6.0);
            }

            if let Some(ref diag) = self.diagnostics {
                for check in &diag.checks {
                    ui.horizontal(|ui| {
                        let (badge, col) = if check.passed {
                            ("PASS", ACCENT_EMERALD_BRIGHT)
                        } else {
                            ("WARN", ACCENT_AMBER)
                        };
                        ui.label(RichText::new(badge).strong().color(col));
                        ui.label(RichText::new(&check.name).strong());
                    });
                    ui.label(RichText::new(&check.detail).size(11.5).color(TEXT_MUTED));
                    ui.add_space(4.0);
                }
            }
        });
    }
}

fn traffic_stat(
    ui: &mut egui::Ui,
    label: &str,
    rate: u64,
    bytes: u64,
    available: bool,
    color: Color32,
) {
    let speed = if available {
        DeviceInfo::format_rate(rate)
    } else {
        "--".into()
    };
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(14.0), egui::Sense::hover());
        let c = rect.center();
        let d = if label == "Download" { 1.0 } else { -1.0 };
        let stroke = Stroke::new(1.7_f32, color);
        let tip = c + egui::vec2(0., 5. * d);
        let painter = ui.painter();
        painter.line_segment([c - egui::vec2(0., 5. * d), tip], stroke);
        for x in [-4., 4.] {
            painter.line_segment([tip, c + egui::vec2(x, d)], stroke);
        }
        ui.label(RichText::new(label).size(12.).color(TEXT_MUTED));
    });
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(speed).size(18.).strong().color(color));
        ui.label(
            RichText::new(format!("{} total", format_bytes(bytes)))
                .size(11.5)
                .color(TEXT_MUTED),
        );
    });
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{} B", bytes)
    }
}

fn main() -> eframe::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let start_minimized = cfg!(windows) && std::env::args().any(|a| a == "--minimized");

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_decorations(!cfg!(windows))
            .with_inner_size([940.0, 685.0])
            .with_min_inner_size([780.0, 550.0])
            .with_title("ProxySpot — Zero-Config Transparent Proxy Hotspot"),
        ..Default::default()
    };

    eframe::run_native(
        "ProxySpot",
        options,
        Box::new(move |cc| Ok(Box::new(ProxySpotApp::new(cc, start_minimized)))),
    )
}
