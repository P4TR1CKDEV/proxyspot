use anyhow::{bail, Result};
use proxyspot_core::DiagnosticsReport;
use std::net::Ipv4Addr;
use std::process::Command;
use tracing::{info, warn};

use crate::diagnostics::run_diagnostics;

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

fn run_cmd(program: &str, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    #[cfg(target_os = "windows")]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let out = cmd.output()?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    if out.status.success() {
        Ok(stdout)
    } else {
        bail!(
            "{} {:?} failed ({}): {} {}",
            program,
            args,
            out.status,
            stdout.trim(),
            stderr.trim()
        )
    }
}

/// Runs the built-in Hotspot Self-Healer:
/// 1. Starts `WlanSvc` if stopped.
/// 2. Stops any stale legacy hosted network.
/// 3. Resets stuck Microsoft Wi-Fi Direct Virtual Adapters.
pub fn run_self_healer() -> (Vec<String>, DiagnosticsReport) {
    let mut actions = Vec::new();

    match run_cmd("sc", &["start", "WlanSvc"]) {
        Ok(_) => actions.push("Started WlanSvc service.".into()),
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("1056") || msg.to_ascii_lowercase().contains("already running") {
                actions.push("WlanSvc is already running.".into());
            } else {
                warn!("Could not start WlanSvc: {}", msg);
                actions.push(format!("WlanSvc check: {}", msg));
            }
        }
    }

    match run_cmd("netsh", &["wlan", "stop", "hostednetwork"]) {
        Ok(_) => actions.push("Cleared any stale legacy hostednetwork state.".into()),
        Err(_) => actions.push("No stale legacy hostednetwork active.".into()),
    }

    // Bounce any stuck Microsoft Wi-Fi Direct Virtual Adapters via PowerShell.
    let ps_script = r#"
        $adapters = Get-NetAdapter -IncludeHidden -ErrorAction SilentlyContinue |
            Where-Object { $_.InterfaceDescription -like '*Microsoft Wi-Fi Direct Virtual Adapter*' -and $_.Status -eq 'Disabled' }
        foreach ($a in $adapters) {
            Enable-NetAdapter -Name $a.Name -Confirm:$false -ErrorAction SilentlyContinue
        }
        Write-Output "Checked $($adapters.Count) disabled Wi-Fi Direct virtual adapter(s)."
    "#;
    match run_cmd(
        "powershell",
        &["-NoProfile", "-NonInteractive", "-Command", ps_script],
    ) {
        Ok(out) => actions.push(out.trim().to_string()),
        Err(e) => actions.push(format!("Virtual adapter check skipped: {}", e)),
    }

    let report = run_diagnostics();
    (actions, report)
}

/// Assigns a static IPv4 gateway address (`10.88.0.1/24`) and enables IPv4 forwarding
/// on the SoftAP virtual interface, completely replacing Windows ICS (`SharedAccess`).
pub fn configure_ap_interface(
    interface_name: &str,
    gateway_ip: Ipv4Addr,
    subnet_mask: Ipv4Addr,
) -> Result<()> {
    info!(
        "Configuring SoftAP interface '{}' with static IP {}/{}",
        interface_name, gateway_ip, subnet_mask
    );

    let gw = gateway_ip.to_string();
    let mask = subnet_mask.to_string();

    run_cmd(
        "netsh",
        &[
            "interface",
            "ip",
            "set",
            "address",
            &format!("name={}", interface_name),
            "source=static",
            &format!("addr={}", gw),
            &format!("mask={}", mask),
        ],
    )?;

    // Enable IPv4 forwarding on the SoftAP interface so packets route into Wintun.
    run_cmd(
        "netsh",
        &[
            "interface",
            "ipv4",
            "set",
            "interface",
            interface_name,
            "forwarding=enabled",
        ],
    )?;

    Ok(())
}

/// Locates the active Microsoft Wi-Fi Direct Virtual Adapter name (e.g., `Local Area Connection* 12`).
pub fn find_wifi_direct_interface_name() -> Option<String> {
    let ps_script = r#"
        $a = Get-NetAdapter -ErrorAction SilentlyContinue |
            Where-Object { $_.InterfaceDescription -like '*Microsoft Wi-Fi Direct Virtual Adapter*' } |
            Sort-Object -Property Status |
            Select-Object -First 1 -ExpandProperty Name
        if ($a) { Write-Output $a }
    "#;
    let out = run_cmd(
        "powershell",
        &["-NoProfile", "-NonInteractive", "-Command", ps_script],
    )
    .ok()?;
    let trimmed = out.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}
