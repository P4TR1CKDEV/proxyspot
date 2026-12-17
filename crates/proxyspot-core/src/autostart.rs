use anyhow::Result;
use std::path::Path;
use std::process::Command;

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

const TASK_NAME: &str = "ProxySpotAutoStart";
const RUN_VALUE_NAME: &str = "ProxySpot";

/// Returns true if ProxySpot is configured to auto-launch at Windows logon.
pub fn is_autostart_enabled() -> bool {
    #[cfg(target_os = "windows")]
    {
        let mut cmd = Command::new("schtasks");
        cmd.args(["/Query", "/TN", TASK_NAME]);
        cmd.creation_flags(CREATE_NO_WINDOW);
        if let Ok(out) = cmd.output() {
            if out.status.success() {
                return true;
            }
        }

        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        if let Ok(key) = hkcu.open_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Run") {
            let val: Result<String, _> = key.get_value(RUN_VALUE_NAME);
            return val.is_ok();
        }
        false
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Enables or disables Windows auto-launch on logon.
/// Uses an elevated Scheduled Task (`RL HIGHEST`) so ProxySpot starts silently
/// in the system tray at login without triggering a UAC prompt.
pub fn set_autostart(enabled: bool, exe_override: Option<&Path>) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;

        if !enabled {
            let mut del = Command::new("schtasks");
            del.args(["/Delete", "/TN", TASK_NAME, "/F"]);
            del.creation_flags(CREATE_NO_WINDOW);
            let _ = del.output();

            let hkcu = RegKey::predef(HKEY_CURRENT_USER);
            if let Ok(key) = hkcu.open_subkey_with_flags(
                "Software\\Microsoft\\Windows\\CurrentVersion\\Run",
                winreg::enums::KEY_SET_VALUE,
            ) {
                let _ = key.delete_value(RUN_VALUE_NAME);
            }
            return Ok(());
        }

        let exe_path = match exe_override {
            Some(p) => p.to_path_buf(),
            None => std::env::current_exe()?,
        };
        let tr = format!("\"{}\" --minimized", exe_path.display());

        let mut create = Command::new("schtasks");
        create.args([
            "/Create",
            "/TN",
            TASK_NAME,
            "/TR",
            &tr,
            "/SC",
            "ONLOGON",
            "/RL",
            "HIGHEST",
            "/F",
        ]);
        create.creation_flags(CREATE_NO_WINDOW);
        if let Ok(out) = create.output() {
            if out.status.success() {
                return Ok(());
            }
        }

        // Fallback to HKCU Run key if schtasks is restricted.
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let (key, _) = hkcu.create_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Run")?;
        key.set_value(RUN_VALUE_NAME, &tr)?;
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (enabled, exe_override);
        bail!("Autostart is only supported on Windows")
    }
}
