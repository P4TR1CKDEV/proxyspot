use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

pub enum TrayAction {
    ShowWindow,
    ToggleHotspot,
    Quit,
}

pub struct AppTray {
    _tray: TrayIcon,
    id_show: MenuId,
    id_toggle: MenuId,
    id_quit: MenuId,
}

impl AppTray {
    pub fn try_new() -> Option<Self> {
        #[cfg(target_os="linux")]
        gtk::init().ok()?;
        let menu = Menu::new();
        let show = MenuItem::new("Show ProxySpot Dashboard", true, None);
        let toggle = MenuItem::new("Start / Stop Hotspot", true, None);
        let quit = MenuItem::new("Quit ProxySpot", true, None);

        let id_show = show.id().clone();
        let id_toggle = toggle.id().clone();
        let id_quit = quit.id().clone();

        let _ = menu.append(&show);
        let _ = menu.append(&toggle);
        let _ = menu.append(&quit);

        let icon = build_procedural_icon()?;
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("ProxySpot — Zero-Config Transparent Proxy Hotspot")
            .with_icon(icon)
            .build()
            .ok()?;

        Some(Self {
            _tray: tray,
            id_show,
            id_toggle,
            id_quit,
        })
    }

    pub fn poll_action(&self) -> Option<TrayAction> {
        #[cfg(target_os="linux")]
        while gtk::events_pending() { gtk::main_iteration_do(false); }
        let ev = MenuEvent::receiver().try_recv().ok()?;
        if ev.id == self.id_show {
            Some(TrayAction::ShowWindow)
        } else if ev.id == self.id_toggle {
            Some(TrayAction::ToggleHotspot)
        } else if ev.id == self.id_quit {
            Some(TrayAction::Quit)
        } else {
            None
        }
    }
}

/// Generates a clean 32x32 emerald Wi-Fi signal badge RGBA icon without external assets.
fn build_procedural_icon() -> Option<Icon> {
    let size = 32usize;
    let mut rgba = vec![0u8; size * size * 4];
    let cx = 15.5f32;
    let cy = 15.5f32;

    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = (y * size + x) * 4;
            if dist <= 14.5 {
                // Dark slate circle with emerald center rings
                let (r, g, b) = if dist < 4.5 || (dist > 7.5 && dist < 10.0) {
                    (16, 185, 129) // Emerald 500
                } else if dist > 13.0 {
                    (52, 211, 153) // Emerald 400 border
                } else {
                    (15, 23, 42) // Slate 900
                };
                rgba[idx] = r;
                rgba[idx + 1] = g;
                rgba[idx + 2] = b;
                rgba[idx + 3] = 255;
            }
        }
    }

    Icon::from_rgba(rgba, size as u32, size as u32).ok()
}
