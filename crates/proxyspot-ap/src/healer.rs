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

/// Re-enables any disabled `Microsoft Wi-Fi Direct Virtual Adapter*` PnP devices
/// (Windows ProblemCode=22 / `CM_PROB_DISABLED`, which causes `StartTetheringAsync`
/// to fail with `WiFiDeviceOff` even when the main Wi-Fi card is ON).
pub fn heal_disabled_wifi_direct_pnp_devices() -> Result<String> {
    let ps_script = r#"
        $devs = Get-PnpDevice -Class Net -ErrorAction SilentlyContinue |
            Where-Object { $_.FriendlyName -like '*Microsoft Wi-Fi Direct Virtual Adapter*' -and $_.Status -ne 'OK' }
        $count = 0
        foreach ($d in $devs) {
            Enable-PnpDevice -InstanceId $d.InstanceId -Confirm:$false -ErrorAction SilentlyContinue
            $count++
        }
        # Also ensure icssvc is running after re-enabling the virtual adapter(s)
        if ($count -gt 0) {
            Restart-Service -Name icssvc -Force -ErrorAction SilentlyContinue
        }
        Write-Output "Re-enabled $count disabled Microsoft Wi-Fi Direct Virtual Adapter PnP device(s)."
    "#;
    let out = run_cmd(
        "powershell",
        &["-NoProfile", "-NonInteractive", "-Command", ps_script],
    )?;
    Ok(out.trim().to_string())
}

/// Runs the built-in Hotspot Self-Healer:
/// 1. Starts `WlanSvc` & `icssvc` if stopped.
/// 2. Re-enables any disabled `Microsoft Wi-Fi Direct Virtual Adapter*` PnP devices (ProblemCode 22).
/// 3. Stops any stale legacy hosted network.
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

    match run_cmd("sc", &["start", "icssvc"]) {
        Ok(_) => actions.push("Started Windows Mobile Hotspot Service (icssvc).".into()),
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("1056") || msg.to_ascii_lowercase().contains("already running") {
                actions.push("icssvc is already running.".into());
            } else {
                actions.push(format!("icssvc check: {}", msg));
            }
        }
    }

    match heal_disabled_wifi_direct_pnp_devices() {
        Ok(msg) => actions.push(msg),
        Err(e) => actions.push(format!("PnP Wi-Fi Direct adapter heal skipped: {}", e)),
    }

    match run_cmd("netsh", &["wlan", "stop", "hostednetwork"]) {
        Ok(_) => actions.push("Cleared any stale legacy hostednetwork state.".into()),
        Err(_) => actions.push("No stale legacy hostednetwork active.".into()),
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
        $a = Get-NetAdapter -IncludeHidden -ErrorAction SilentlyContinue |
            Where-Object { $_.InterfaceDescription -like '*Microsoft Wi-Fi Direct Virtual Adapter*' } |
            Sort-Object -Property @{Expression={ $_.Status -eq 'Up' };Descending=$true} |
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

/// Query only the active Wi-Fi Direct adapter. Windows can use a non-default ICS subnet.
pub fn hotspot_gateway() -> Option<Ipv4Addr> {
    let script=r#"
        Get-NetAdapter -IncludeHidden -ErrorAction SilentlyContinue |
          Where-Object { $_.Status -eq 'Up' -and $_.InterfaceDescription -like '*Microsoft Wi-Fi Direct Virtual Adapter*' } |
          ForEach-Object { Get-NetIPAddress -InterfaceIndex $_.ifIndex -AddressFamily IPv4 -ErrorAction SilentlyContinue } |
          Where-Object { $_.IPAddress -notlike '169.254.*' } |
          Select-Object -First 1 -ExpandProperty IPAddress
    "#;
    run_cmd("powershell",&["-NoProfile","-NonInteractive","-Command",script]).ok()?.trim().parse().ok()
}
