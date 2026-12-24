#![cfg_attr(all(windows,not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(windows)]
#[path = "../../window_bar.rs"]
mod window_bar;

#[cfg(not(windows))]
fn main() {
    eprintln!("On Linux install the ProxySpot system package.");
}

#[cfg(windows)]
fn main() -> eframe::Result<()> { installer::run() }

#[cfg(windows)]
mod installer {

use anyhow::{anyhow, Context, Result};
use eframe::egui::{self, Color32, Margin, RichText, Rounding, Stroke, Vec2};
use proxyspot_core::set_autostart;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(embedded_payload)]
const EMBEDDED_APP_EXE: Option<&[u8]> = Some(include_bytes!(env!("PROXYSPOT_EMBED_PATH")));
#[cfg(not(embedded_payload))]
const EMBEDDED_APP_EXE: Option<&[u8]> = None;

struct SetupApp {
    install_dir: String,
    create_desktop_shortcut: bool,
    create_start_menu_shortcut: bool,
    enable_autostart: bool,
    launch_after_install: bool,
    uninstall_mode: bool,
    status_msg: Option<(String, bool)>,
    finished: bool,
}

impl SetupApp {
    fn new(cc: &eframe::CreationContext<'_>, uninstall_mode: bool) -> Self {
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = Color32::from_rgb(11, 17, 32);
        visuals.window_fill = Color32::from_rgb(20, 30, 51);
        cc.egui_ctx.set_visuals(visuals);

        let default_dir = std::env::var("ProgramFiles")
            .map(|pf| format!("{}\\ProxySpot", pf))
            .unwrap_or_else(|_| "C:\\Program Files\\ProxySpot".into());

        Self {
            install_dir: default_dir,
            create_desktop_shortcut: true,
            create_start_menu_shortcut: true,
            enable_autostart: true,
            launch_after_install: true,
            uninstall_mode,
            status_msg: None,
            finished: false,
        }
    }

    fn run_install(&mut self) {
        match self.perform_install() {
            Ok(exe_path) => {
                self.finished = true;
                self.status_msg = Some((
                    format!("ProxySpot v{} installed successfully!", APP_VERSION),
                    false,
                ));
                if self.launch_after_install {
                    let _ = Command::new(&exe_path).spawn();
                }
            }
            Err(e) => {
                self.status_msg = Some((format!("Installation failed: {}", e), true));
            }
        }
    }

    fn perform_install(&self) -> Result<PathBuf> {
        let target_dir = PathBuf::from(self.install_dir.trim());
        std::fs::create_dir_all(&target_dir)
            .with_context(|| format!("Cannot create install folder {}", target_dir.display()))?;

        // Stop any running instance before overwriting
        stop_running_proxyspot();

        let installed_exe = target_dir.join("ProxySpot.exe");

        if let Some(bytes) = EMBEDDED_APP_EXE {
            std::fs::write(&installed_exe, bytes)
                .context("Failed to write ProxySpot.exe from embedded payload")?;
        } else {
            // Fallback: copy adjacent proxyspot-ui.exe if running unembedded dev build
            let self_exe = std::env::current_exe()?;
            let sibling = self_exe
                .parent()
                .map(|p| p.join("proxyspot-ui.exe"))
                .filter(|p| p.exists())
                .ok_or_else(|| anyhow!("Embedded ProxySpot.exe payload not found"))?;
            std::fs::copy(&sibling, &installed_exe)?;
        }

        // Copy this setup exe as the uninstaller
        let uninstaller_exe = target_dir.join("ProxySpot-Uninstall.exe");
        if let Ok(self_exe) = std::env::current_exe() {
            let _ = std::fs::copy(&self_exe, &uninstaller_exe);
        }

        // Shortcuts
        if self.create_desktop_shortcut {
            if let Ok(userprofile) = std::env::var("USERPROFILE") {
                let lnk = PathBuf::from(userprofile)
                    .join("Desktop")
                    .join("ProxySpot.lnk");
                let _ = create_shortcut(&installed_exe, &lnk);
            }
        }
        if self.create_start_menu_shortcut {
            if let Ok(appdata) = std::env::var("APPDATA") {
                let sm_dir = PathBuf::from(appdata)
                    .join("Microsoft\\Windows\\Start Menu\\Programs\\ProxySpot");
                let _ = std::fs::create_dir_all(&sm_dir);
                let _ = create_shortcut(&installed_exe, &sm_dir.join("ProxySpot.lnk"));
            }
        }

        // Register in Windows Add/Remove Programs
        let _ = register_uninstall_entry(&target_dir, &installed_exe, &uninstaller_exe);

        // Configure elevated auto-launch at Windows startup
        let _ = set_autostart(self.enable_autostart, Some(&installed_exe));

        Ok(installed_exe)
    }

    fn run_uninstall(&mut self) {
        stop_running_proxyspot();
        let _ = set_autostart(false, None);

        if let Ok(userprofile) = std::env::var("USERPROFILE") {
            let _ = std::fs::remove_file(
                PathBuf::from(userprofile)
                    .join("Desktop")
                    .join("ProxySpot.lnk"),
            );
        }
        if let Ok(appdata) = std::env::var("APPDATA") {
            let _ = std::fs::remove_dir_all(
                PathBuf::from(appdata)
                    .join("Microsoft\\Windows\\Start Menu\\Programs\\ProxySpot"),
            );
        }

        #[cfg(target_os = "windows")]
        {
            use winreg::enums::HKEY_LOCAL_MACHINE;
            use winreg::RegKey;
            let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
            let _ = hklm.delete_subkey_all(
                "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\ProxySpot",
            );
        }

        let target_dir = PathBuf::from(self.install_dir.trim());
        let _ = std::fs::remove_file(target_dir.join("ProxySpot.exe"));

        self.finished = true;
        self.status_msg = Some(("ProxySpot has been uninstalled.".into(), false));
    }
}

impl eframe::App for SetupApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        super::window_bar::show(ctx, if self.uninstall_mode {"Uninstall ProxySpot"} else {"ProxySpot Setup"}, false, false);
        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(Color32::from_rgb(11, 17, 32))
                    .inner_margin(Margin::same(24.0)),
            )
            .show(ctx, |ui| {
                ui.label(
                    RichText::new("ProxySpot Setup")
                        .size(24.0)
                        .strong()
                        .color(Color32::from_rgb(52, 211, 153)),
                );
                ui.label(
                    RichText::new(format!(
                        "Zero-Config Transparent Proxy Hotspot  |  v{}",
                        APP_VERSION
                    ))
                    .size(12.5)
                    .color(Color32::from_rgb(148, 163, 184)),
                );
                ui.add_space(16.0);

                egui::Frame::none()
                    .fill(Color32::from_rgb(20, 30, 51))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(38, 52, 79)))
                    .rounding(Rounding::same(10.0))
                    .inner_margin(Margin::same(16.0))
                    .show(ui, |ui| {
                        if self.uninstall_mode {
                            ui.label(
                                RichText::new("Remove ProxySpot from this computer?")
                                    .size(15.0)
                                    .strong(),
                            );
                            ui.add_space(6.0);
                            ui.label("This will stop ProxySpot, remove shortcuts, disable auto-launch, and remove installed files.");
                        } else {
                            ui.label(
                                RichText::new("Install Location")
                                    .size(12.0)
                                    .color(Color32::from_rgb(148, 163, 184)),
                            );
                            ui.add(
                                egui::TextEdit::singleline(&mut self.install_dir)
                                    .desired_width(f32::INFINITY),
                            );
                            ui.add_space(12.0);
                            ui.checkbox(
                                &mut self.create_desktop_shortcut,
                                "Create Desktop shortcut",
                            );
                            ui.checkbox(
                                &mut self.create_start_menu_shortcut,
                                "Create Start Menu shortcut",
                            );
                            ui.checkbox(
                                &mut self.enable_autostart,
                                "Auto-launch ProxySpot silently at Windows login",
                            );
                            ui.checkbox(
                                &mut self.launch_after_install,
                                "Launch ProxySpot immediately after installation",
                            );
                        }
                    });

                ui.add_space(14.0);

                if let Some((ref msg, is_err)) = self.status_msg {
                    let col = if is_err {
                        Color32::from_rgb(239, 68, 68)
                    } else {
                        Color32::from_rgb(52, 211, 153)
                    };
                    ui.label(RichText::new(msg).strong().color(col));
                    ui.add_space(8.0);
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::BOTTOM), |ui| {
                    if self.finished {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Finish").strong().color(Color32::WHITE),
                                )
                                .fill(Color32::from_rgb(16, 185, 129))
                                .min_size(Vec2::new(110.0, 36.0)),
                            )
                            .clicked()
                        {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    } else if self.uninstall_mode {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Uninstall").strong().color(Color32::WHITE),
                                )
                                .fill(Color32::from_rgb(239, 68, 68))
                                .min_size(Vec2::new(120.0, 36.0)),
                            )
                            .clicked()
                        {
                            self.run_uninstall();
                        }
                    } else if ui
                        .add(
                            egui::Button::new(
                                RichText::new("Install ProxySpot")
                                    .strong()
                                    .color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(16, 185, 129))
                            .min_size(Vec2::new(150.0, 38.0)),
                        )
                        .clicked()
                    {
                        self.run_install();
                    }
                });
            });
    }
}

fn stop_running_proxyspot() {
    #[cfg(target_os = "windows")]
    {
        let mut cmd = Command::new("taskkill");
        cmd.args(["/F", "/IM", "ProxySpot.exe"]);
        cmd.creation_flags(CREATE_NO_WINDOW);
        let _ = cmd.output();
    }
}

fn create_shortcut(target_exe: &Path, shortcut_path: &Path) -> Result<()> {
    let ps = format!(
        "$ws = New-Object -ComObject WScript.Shell; $s = $ws.CreateShortcut('{}'); $s.TargetPath = '{}'; $s.WorkingDirectory = '{}'; $s.Save()",
        shortcut_path.display().to_string().replace('\'', "''"),
        target_exe.display().to_string().replace('\'', "''"),
        target_exe
            .parent()
            .unwrap_or(Path::new("."))
            .display()
            .to_string()
            .replace('\'', "''")
    );
    let mut cmd = Command::new("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", &ps]);
    #[cfg(target_os = "windows")]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.output()?;
    Ok(())
}

fn register_uninstall_entry(
    install_dir: &Path,
    installed_exe: &Path,
    uninstaller_exe: &Path,
) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        use winreg::enums::HKEY_LOCAL_MACHINE;
        use winreg::RegKey;
        let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
        let (key, _) = hklm.create_subkey(
            "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\ProxySpot",
        )?;
        key.set_value("DisplayName", &"ProxySpot")?;
        key.set_value("DisplayVersion", &APP_VERSION)?;
        key.set_value("Publisher", &"ProxySpot Contributors")?;
        key.set_value("InstallLocation", &install_dir.display().to_string())?;
        key.set_value("DisplayIcon", &installed_exe.display().to_string())?;
        key.set_value(
            "UninstallString",
            &format!("\"{}\" --uninstall", uninstaller_exe.display()),
        )?;
    }
    Ok(())
}

pub fn run() -> eframe::Result<()> {
    let uninstall_mode = std::env::args().any(|a| a == "--uninstall");
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_decorations(false)
            .with_inner_size([520.0, 438.0])
            .with_resizable(false)
            .with_title(if uninstall_mode {
                "Uninstall ProxySpot"
            } else {
                "ProxySpot Setup"
            }),
        ..Default::default()
    };

    eframe::run_native(
        "ProxySpot Setup",
        options,
        Box::new(move |cc| Ok(Box::new(SetupApp::new(cc, uninstall_mode)))),
    )
}
}
