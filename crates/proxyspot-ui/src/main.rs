#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod backend;
mod qr;
mod tray;

use backend::BackendClient;
use eframe::egui;
use proxyspot_core::{
    AppConfig, DaemonCommand, DaemonResponse, DeviceInfo, DiagnosticsReport, HotspotState,
    ProxyProfile, ProxyProtocol, RoutingPolicy, ServiceStatusSnapshot,
};
use std::time::{Duration, Instant};
use tray::{AppTray, TrayAction};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Hotspot,
    Proxy,
    Devices,
    Diagnostics,
}

struct ProxySpotApp {
    backend: BackendClient,
    tray: Option<AppTray>,
    tab: ActiveTab,
    status: ServiceStatusSnapshot,
    draft_config: AppConfig,
    diagnostics: Option<DiagnosticsReport>,
    heal_log: Vec<String>,
    banner_msg: Option<(String, bool)>,
    show_password: bool,
    last_poll: Instant,

    // QR texture cache
    qr_payload_cached: String,
    qr_texture: Option<egui::TextureHandle>,

    // New proxy profile form
    new_name: String,
    new_protocol: ProxyProtocol,
    new_host: String,
    new_port: String,
    new_user: String,
    new_pass: String,
}

impl ProxySpotApp {
    fn new(_cc: &eframe::CreationContext<'_>) -> Self {
        let mut backend = BackendClient::new();
        let status = match backend.send(DaemonCommand::GetStatus) {
            DaemonResponse::Status(s) => s,
            _ => ServiceStatusSnapshot {
                state: HotspotState::Stopped,
                last_error: None,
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

        Self {
            backend,
            tray: AppTray::try_new(),
            tab: ActiveTab::Hotspot,
            status,
            draft_config,
            diagnostics,
            heal_log: Vec::new(),
            banner_msg: None,
            show_password: false,
            last_poll: Instant::now(),
            qr_payload_cached: String::new(),
            qr_texture: None,
            new_name: String::new(),
            new_protocol: ProxyProtocol::Socks5,
            new_host: "127.0.0.1".into(),
            new_port: "10808".into(),
            new_user: String::new(),
            new_pass: String::new(),
        }
    }

    fn refresh_status(&mut self) {
        if let DaemonResponse::Status(s) = self.backend.send(DaemonCommand::GetStatus) {
            self.status = s;
        }
        self.last_poll = Instant::now();
    }

    fn save_config(&mut self) {
        match self
            .backend
            .send(DaemonCommand::UpdateConfig(self.draft_config.clone()))
        {
            DaemonResponse::Status(s) => {
                self.status = s;
                self.banner_msg = Some(("Configuration saved.".into(), false));
            }
            DaemonResponse::Error(e) => {
                self.banner_msg = Some((e, true));
            }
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
                self.banner_msg = Some(("Hotspot stopped.".into(), false));
            }
        } else {
            self.save_config();
            match self.backend.send(DaemonCommand::StartHotspot) {
                DaemonResponse::Status(s) => {
                    self.status = s;
                    self.banner_msg = Some(("Hotspot started!".into(), false));
                }
                DaemonResponse::Error(e) => {
                    self.banner_msg = Some((e, true));
                }
                _ => {}
            }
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

impl eframe::App for ProxySpotApp {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if !self.backend.is_using_daemon() {
            self.backend.shutdown_local();
        }
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Poll tray menu events
        if let Some(ref tray) = self.tray {
            if let Some(action) = tray.poll_action() {
                match action {
                    TrayAction::ShowWindow => {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    }
                    TrayAction::ToggleHotspot => self.toggle_hotspot(),
                    TrayAction::Quit => {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            }
        }

        // Refresh live status every 1s
        if self.last_poll.elapsed() >= Duration::from_secs(1) {
            self.refresh_status();
        }
        ctx.request_repaint_after(Duration::from_millis(500));

        // Top Header Bar
        egui::TopBottomPanel::top("header").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.heading(
                    egui::RichText::new("ProxySpot")
                        .strong()
                        .color(egui::Color32::from_rgb(52, 211, 153)),
                );
                ui.label(
                    egui::RichText::new("Zero-Config Transparent Proxy Hotspot")
                        .weak()
                        .small(),
                );

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let is_active = matches!(
                        self.status.state,
                        HotspotState::Running
                            | HotspotState::Starting
                            | HotspotState::KillSwitchTripped
                    );
                    let btn_text = if is_active {
                        "Stop Hotspot"
                    } else {
                        "Start Hotspot"
                    };
                    let btn_color = if is_active {
                        egui::Color32::from_rgb(220, 38, 38)
                    } else {
                        egui::Color32::from_rgb(16, 185, 129)
                    };
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new(btn_text)
                                    .strong()
                                    .color(egui::Color32::WHITE),
                            )
                            .fill(btn_color)
                            .min_size(egui::vec2(120.0, 30.0)),
                        )
                        .clicked()
                    {
                        self.toggle_hotspot();
                    }

                    let (state_label, state_color) = match self.status.state {
                        HotspotState::Stopped => ("STOPPED", egui::Color32::GRAY),
                        HotspotState::Starting => ("STARTING...", egui::Color32::YELLOW),
                        HotspotState::Running => ("RUNNING", egui::Color32::from_rgb(52, 211, 153)),
                        HotspotState::KillSwitchTripped => (
                            "KILL SWITCH TRIPPED",
                            egui::Color32::from_rgb(245, 158, 11),
                        ),
                        HotspotState::Error => ("ERROR", egui::Color32::from_rgb(239, 68, 68)),
                    };
                    ui.label(egui::RichText::new(state_label).strong().color(state_color));
                });
            });

            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.tab, ActiveTab::Hotspot, "Hotspot & QR");
                ui.selectable_value(&mut self.tab, ActiveTab::Proxy, "Proxy & Routing");
                ui.selectable_value(
                    &mut self.tab,
                    ActiveTab::Devices,
                    format!("Devices ({})", self.status.devices.len()),
                );
                ui.selectable_value(&mut self.tab, ActiveTab::Diagnostics, "Diagnostics & Healer");

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let mode = if self.backend.is_using_daemon() {
                        "Daemon Service"
                    } else {
                        "Standalone Mode"
                    };
                    ui.label(egui::RichText::new(mode).small().weak());
                });
            });
            ui.add_space(4.0);
        });

        // Bottom Status Strip
        egui::TopBottomPanel::bottom("footer").show(ctx, |ui| {
            ui.horizontal(|ui| {
                let proxy_str = self
                    .status
                    .active_proxy_label
                    .as_deref()
                    .unwrap_or("No upstream proxy selected");
                let dot_color = if self.status.proxy_reachable {
                    egui::Color32::from_rgb(52, 211, 153)
                } else {
                    egui::Color32::from_rgb(245, 158, 11)
                };
                ui.label(egui::RichText::new("●").color(dot_color));
                ui.label(egui::RichText::new(proxy_str).small());

                ui.separator();
                ui.label(
                    egui::RichText::new(format!(
                        "FakeIP DNS Entries: {}",
                        self.status.fake_ip_entries
                    ))
                    .small()
                    .weak(),
                );

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new(format!(
                            "↓ {}  ↑ {}",
                            format_bytes(self.status.total_rx_bytes),
                            format_bytes(self.status.total_tx_bytes)
                        ))
                        .small(),
                    );
                });
            });
        });

        // Main Content
        egui::CentralPanel::default().show(ctx, |ui| {
            if let Some((ref msg, is_err)) = self.banner_msg.clone() {
                let color = if is_err {
                    egui::Color32::from_rgb(239, 68, 68)
                } else {
                    egui::Color32::from_rgb(52, 211, 153)
                };
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(msg).color(color));
                    if ui.small_button("Dismiss").clicked() {
                        self.banner_msg = None;
                    }
                });
                ui.separator();
            }

            if let Some(ref err) = self.status.last_error {
                ui.label(
                    egui::RichText::new(format!("Last daemon error: {}", err))
                        .color(egui::Color32::from_rgb(239, 68, 68)),
                );
                ui.separator();
            }

            egui::ScrollArea::vertical().show(ui, |ui| match self.tab {
                ActiveTab::Hotspot => self.ui_hotspot_tab(ctx, ui),
                ActiveTab::Proxy => self.ui_proxy_tab(ui),
                ActiveTab::Devices => self.ui_devices_tab(ui),
                ActiveTab::Diagnostics => self.ui_diagnostics_tab(ui),
            });
        });
    }
}

impl ProxySpotApp {
    fn ui_hotspot_tab(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        self.ensure_qr_texture(ctx);

        ui.columns(2, |cols| {
            // Left: AP Settings
            cols[0].heading("Access Point Settings");
            cols[0].add_space(6.0);

            egui::Grid::new("ap_grid")
                .num_columns(2)
                .spacing([12.0, 8.0])
                .show(&mut cols[0], |ui| {
                    ui.label("Network SSID:");
                    ui.text_edit_singleline(&mut self.draft_config.hotspot.ssid);
                    ui.end_row();

                    ui.label("WPA2 Password:");
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.draft_config.hotspot.passphrase)
                                .password(!self.show_password),
                        );
                        if ui
                            .small_button(if self.show_password { "Hide" } else { "Show" })
                            .clicked()
                        {
                            self.show_password = !self.show_password;
                        }
                    });
                    ui.end_row();

                    ui.label("Gateway / DNS IP:");
                    ui.label(
                        egui::RichText::new(format!(
                            "{} (Embedded DHCP + FakeIP)",
                            self.draft_config.hotspot.gateway_ip
                        ))
                        .monospace(),
                    );
                    ui.end_row();

                    ui.label("DHCP Lease Pool:");
                    let gw = self.draft_config.hotspot.gateway_ip.octets();
                    ui.label(
                        egui::RichText::new(format!(
                            "{}.{}.{}.{} – {}",
                            gw[0],
                            gw[1],
                            gw[2],
                            self.draft_config.hotspot.dhcp_pool_start,
                            self.draft_config.hotspot.dhcp_pool_end
                        ))
                        .monospace(),
                    );
                    ui.end_row();

                    ui.label("Preferred Adapter:");
                    let current = self
                        .draft_config
                        .hotspot
                        .preferred_adapter
                        .clone()
                        .unwrap_or_else(|| "Auto (Wi-Fi Direct Virtual Adapter)".into());
                    egui::ComboBox::from_id_salt("adapter_combo")
                        .selected_text(current)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.draft_config.hotspot.preferred_adapter,
                                None,
                                "Auto (Wi-Fi Direct Virtual Adapter)",
                            );
                            if let Some(ref diag) = self.diagnostics {
                                for a in &diag.adapters {
                                    ui.selectable_value(
                                        &mut self.draft_config.hotspot.preferred_adapter,
                                        Some(a.name.clone()),
                                        &a.name,
                                    );
                                }
                            }
                        });
                    ui.end_row();
                });

            cols[0].add_space(12.0);
            if cols[0].button("Save Hotspot Settings").clicked() {
                self.save_config();
            }

            // Right: Instant Join QR Code
            cols[1].vertical_centered(|ui| {
                ui.heading("Instant Join QR Code");
                ui.label(
                    egui::RichText::new("Scan with phone camera — zero proxy config needed")
                        .small()
                        .weak(),
                );
                ui.add_space(8.0);
                if let Some(ref tex) = self.qr_texture {
                    ui.add(egui::Image::new(tex).fit_to_exact_size(egui::vec2(190.0, 190.0)));
                }
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(format!("SSID: {}", self.draft_config.hotspot.ssid))
                        .monospace()
                        .strong(),
                );
            });
        });
    }

    fn ui_proxy_tab(&mut self, ui: &mut egui::Ui) {
        ui.heading("Upstream Proxy & Routing Engine");
        ui.add_space(6.0);

        ui.horizontal(|ui| {
            ui.checkbox(
                &mut self.draft_config.routing.auto_hook_system_proxy,
                "Auto-Hook Windows System Proxy",
            );
            if ui.button("Detect System Proxy Now").clicked() {
                match self.backend.send(DaemonCommand::DetectSystemProxy) {
                    DaemonResponse::DetectedProxy(Some(prof)) => {
                        let id = prof.id.clone();
                        self.draft_config.profiles.retain(|p| p.id != id);
                        self.draft_config.profiles.insert(0, prof.clone());
                        self.draft_config.active_profile_id = Some(id);
                        self.save_config();
                        self.banner_msg =
                            Some((format!("Hooked system proxy: {}", prof.addr()), false));
                    }
                    DaemonResponse::DetectedProxy(None) => {
                        self.banner_msg = Some((
                            "No active Windows system proxy found in Internet Settings.".into(),
                            true,
                        ));
                    }
                    _ => {}
                }
            }
        });

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.checkbox(
                &mut self.draft_config.routing.kill_switch,
                "Proxy Kill Switch (freeze forwarding if proxy drops)",
            );
            ui.checkbox(
                &mut self.draft_config.routing.block_quic_udp_443,
                "Block QUIC (UDP 443 -> force TCP fallback)",
            );
            ui.checkbox(
                &mut self.draft_config.routing.enable_fake_ip_dns,
                "FakeIP DNS (zero DNS leaks)",
            );
        });

        ui.add_space(8.0);
        if ui.button("Apply Routing Settings").clicked() {
            self.save_config();
        }

        ui.separator();
        ui.heading("Saved Proxy Profiles");
        ui.add_space(4.0);

        let mut remove_id: Option<String> = None;
        for prof in &self.draft_config.profiles {
            let selected = self.draft_config.active_profile_id.as_deref() == Some(&prof.id);
            ui.horizontal(|ui| {
                if ui.radio(selected, "").clicked() {
                    self.draft_config.active_profile_id = Some(prof.id.clone());
                }
                ui.label(egui::RichText::new(&prof.name).strong());
                ui.label(
                    egui::RichText::new(format!("[{}] {}", prof.protocol.as_str(), prof.addr()))
                        .monospace()
                        .weak(),
                );
                if ui.small_button("Remove").clicked() {
                    remove_id = Some(prof.id.clone());
                }
            });
        }
        if let Some(id) = remove_id {
            self.draft_config.profiles.retain(|p| p.id != id);
            if self.draft_config.active_profile_id.as_deref() == Some(&id) {
                self.draft_config.active_profile_id =
                    self.draft_config.profiles.first().map(|p| p.id.clone());
            }
            self.save_config();
        }

        ui.separator();
        ui.heading("Add Proxy Profile");
        egui::Grid::new("add_proxy_grid")
            .num_columns(4)
            .spacing([8.0, 6.0])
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

                ui.label("Username (opt):");
                ui.text_edit_singleline(&mut self.new_user);
                ui.label("Password (opt):");
                ui.add(egui::TextEdit::singleline(&mut self.new_pass).password(true));
                ui.end_row();
            });

        if ui.button("Add Profile").clicked() {
            if let Ok(port) = self.new_port.trim().parse::<u16>() {
                let name = if self.new_name.trim().is_empty() {
                    format!("{} ({}:{})", self.new_protocol.as_str(), self.new_host.trim(), port)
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
                    username: (!self.new_user.trim().is_empty()).then(|| self.new_user.trim().into()),
                    password: (!self.new_pass.is_empty()).then(|| self.new_pass.clone()),
                };
                self.draft_config.profiles.push(prof);
                self.draft_config.active_profile_id = Some(id);
                self.new_name.clear();
                self.save_config();
            } else {
                self.banner_msg = Some(("Invalid proxy port number.".into(), true));
            }
        }
    }

    fn ui_devices_tab(&mut self, ui: &mut egui::Ui) {
        ui.heading("Connected Devices — Per-Device Routing");
        ui.label(
            egui::RichText::new(
                "Switch any connected phone or laptop between Proxy, Direct Bypass, or Block in real time.",
            )
            .small()
            .weak(),
        );
        ui.add_space(8.0);

        if self.status.devices.is_empty() {
            ui.group(|ui| {
                ui.label("No devices connected yet. Start the hotspot and scan the QR code to join.");
            });
            return;
        }

        let mut policy_change: Option<(std::net::Ipv4Addr, RoutingPolicy)> = None;

        egui::Grid::new("devices_grid")
            .striped(true)
            .num_columns(5)
            .spacing([14.0, 8.0])
            .show(ui, |ui| {
                ui.strong("Device");
                ui.strong("IP Address");
                ui.strong("MAC");
                ui.strong("Live Speed");
                ui.strong("Routing Policy");
                ui.end_row();

                for dev in &self.status.devices {
                    ui.label(&dev.hostname);
                    ui.label(egui::RichText::new(dev.ip.to_string()).monospace());
                    ui.label(egui::RichText::new(&dev.mac).monospace().small());
                    ui.label(format!(
                        "↓ {}  ↑ {}",
                        DeviceInfo::format_rate(dev.rx_bps),
                        DeviceInfo::format_rate(dev.tx_bps)
                    ));
                    ui.horizontal(|ui| {
                        for (pol, label) in [
                            (RoutingPolicy::Proxy, "Proxy"),
                            (RoutingPolicy::Direct, "Direct"),
                            (RoutingPolicy::Block, "Block"),
                        ] {
                            let selected = dev.policy == pol;
                            if ui.selectable_label(selected, label).clicked() && !selected {
                                policy_change = Some((dev.ip, pol));
                            }
                        }
                    });
                    ui.end_row();
                }
            });

        if let Some((ip, policy)) = policy_change {
            if let DaemonResponse::Status(s) = self
                .backend
                .send(DaemonCommand::SetDevicePolicy { ip, policy })
            {
                self.status = s;
            }
        }
    }

    fn ui_diagnostics_tab(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Pre-Flight Diagnostics & Hotspot Self-Healer");
            if ui.button("Refresh Checks").clicked() {
                if let DaemonResponse::Diagnostics(d) =
                    self.backend.send(DaemonCommand::RunDiagnostics)
                {
                    self.diagnostics = Some(d);
                }
            }
            if ui.button("Run Self-Healer").clicked() {
                if let DaemonResponse::HealResult { actions, report } =
                    self.backend.send(DaemonCommand::RunSelfHealer)
                {
                    self.heal_log = actions;
                    self.diagnostics = Some(report);
                }
            }
        });
        ui.add_space(8.0);

        if !self.heal_log.is_empty() {
            ui.group(|ui| {
                ui.strong("Self-Healer Actions:");
                for line in &self.heal_log {
                    ui.label(format!("• {}", line));
                }
            });
            ui.add_space(6.0);
        }

        if let Some(ref diag) = self.diagnostics {
            for check in &diag.checks {
                ui.horizontal(|ui| {
                    let (icon, color) = if check.passed {
                        ("PASS", egui::Color32::from_rgb(52, 211, 153))
                    } else {
                        ("WARN", egui::Color32::from_rgb(245, 158, 11))
                    };
                    ui.label(egui::RichText::new(icon).strong().color(color));
                    ui.label(egui::RichText::new(&check.name).strong());
                });
                ui.label(egui::RichText::new(&check.detail).small().weak());
                ui.add_space(4.0);
            }
        }
    }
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

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([840.0, 560.0])
            .with_min_inner_size([720.0, 480.0])
            .with_title("ProxySpot — Zero-Config Transparent Proxy Hotspot"),
        ..Default::default()
    };

    eframe::run_native(
        "ProxySpot",
        options,
        Box::new(|cc| Ok(Box::new(ProxySpotApp::new(cc)))),
    )
}
