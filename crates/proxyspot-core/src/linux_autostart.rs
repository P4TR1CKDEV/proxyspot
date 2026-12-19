use anyhow::Result;
use std::path::{Path, PathBuf};

fn entry() -> Option<PathBuf> {
    Some(
        directories::BaseDirs::new()?
            .config_dir()
            .join("autostart/proxyspot.desktop"),
    )
}

pub fn is_autostart_enabled() -> bool {
    entry().is_some_and(|p| p.is_file())
}

pub fn set_autostart(enabled: bool, _: Option<&Path>) -> Result<()> {
    let path = entry().ok_or_else(|| anyhow::anyhow!("Cannot find XDG config directory"))?;
    if enabled {
        std::fs::create_dir_all(path.parent().unwrap())?;
        let app = std::env::var("APPIMAGE").unwrap_or_else(|_| "proxyspot".into());
        anyhow::ensure!(
            !app.contains(['\n', '\r', '"', '`', '$', '\\', '%']),
            "Unsupported launcher path"
        );
        std::fs::write(
            path,
            format!("[Desktop Entry]\nType=Application\nName=ProxySpot\nExec=\"{app}\"\n"),
        )?;
    } else if path.exists() {
        std::fs::remove_file(path)?;
    }
    Ok(())
}
