use anyhow::{bail, ensure, Context, Result};
use proxyspot_core::{AdapterInfo, DiagnosticCheck, DiagnosticsReport, HotspotConfig};
use std::{
    io::Write,
    net::Ipv4Addr,
    path::Path,
    process::{Command, Stdio},
};
use tracing::warn;

const SCRIPT: &str = include_str!("linux-network.sh");
const RUNTIME: &str = "/run/proxyspot";

pub struct StartedApInfo {
    pub interface_name: String,
    pub gateway_ip: Ipv4Addr,
    pub managed_by_tethering: bool,
}
pub struct TetheringClientInfo {
    pub mac: [u8; 6],
    pub ip: Ipv4Addr,
    pub hostname: String,
    pub bytes: Option<(u64, u64)>,
}

fn output(tool: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(tool)
        .env("LC_ALL", "C")
        .args(args)
        .output()
        .with_context(|| format!("Run {tool}"))?;
    ensure!(
        out.status.success(),
        "{tool}: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn valid_iface(name: &str) -> bool {
    !name.is_empty()
        && name.len() < 16
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
}

fn wifi() -> Result<Vec<AdapterInfo>> {
    let devices = output(
        "nmcli",
        &["-t", "-f", "DEVICE,TYPE,STATE", "device", "status"],
    )?;
    Ok(devices
        .lines()
        .filter_map(|s| {
            let mut f = s.split(':');
            let name = f.next()?;
            if !valid_iface(name) || f.next()? != "wifi" {
                return None;
            }
            let state = f.next()?;
            Some(AdapterInfo {
                name: name.into(),
                description: state.into(),
                is_wireless: true,
                is_up: state.starts_with("connected"),
                ipv4: None,
            })
        })
        .collect())
}

fn choose(cfg: &HotspotConfig, devices: &[AdapterInfo]) -> Result<String> {
    for device in devices {
        if device.description != "disconnected"
            || cfg
                .preferred_adapter
                .as_ref()
                .is_some_and(|s| s != &device.name)
        {
            continue;
        }
        if output(
            "nmcli",
            &["-g", "WIFI-PROPERTIES.AP", "device", "show", &device.name],
        )?
        .eq_ignore_ascii_case("yes")
        {
            return Ok(device.name.clone());
        }
    }
    bail!("No idle Wi-Fi adapter with AP support. Use Ethernet for internet or connect a second Wi-Fi adapter.")
}

fn network(args: &[&str], secret: &str) -> Result<()> {
    let mut child = Command::new("/bin/bash")
        .args(["-eu", "-o", "pipefail", "-c", SCRIPT, "proxyspot"])
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let sent = writeln!(child.stdin.take().unwrap(), "{secret}");
    let result = child.wait_with_output()?;
    ensure!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr).trim()
    );
    if !secret.is_empty() {
        sent?;
    }
    Ok(())
}

pub fn cleanup() -> Result<()> {
    network(&["stop"], "")
}

#[derive(Default)]
pub struct SoftApController {
    active: bool,
}
impl SoftApController {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn start(&mut self, cfg: &HotspotConfig, tunnel: Option<u32>) -> Result<StartedApInfo> {
        self.stop();
        ensure!(
            (1..=32).contains(&cfg.ssid.len()) && !cfg.ssid.chars().any(char::is_control),
            "SSID must contain 1-32 bytes"
        );
        ensure!(
            (8..=63).contains(&cfg.passphrase.len())
                && cfg
                    .passphrase
                    .bytes()
                    .all(|b| b.is_ascii_graphic() || b == b' '),
            "Use 8-63 printable ASCII characters for WPA2"
        );
        ensure!(
            cfg.gateway_ip == Ipv4Addr::new(10, 88, 0, 1),
            "Linux uses gateway 10.88.0.1"
        );
        cleanup()?;
        let nic = choose(cfg, &wifi()?)?;
        let mode = if tunnel.is_some() { "proxy" } else { "direct" };
        network(&["start", &nic, mode, &cfg.ssid], &cfg.passphrase)?;
        self.active = true;
        Ok(StartedApInfo {
            interface_name: nic,
            gateway_ip: cfg.gateway_ip,
            managed_by_tethering: true,
        })
    }
    pub fn stop(&mut self) {
        if self.active {
            if let Err(e) = cleanup() {
                warn!("Hotspot cleanup: {e}");
            } else {
                self.active = false;
            }
        }
    }
}
impl Drop for SoftApController {
    fn drop(&mut self) {
        self.stop();
    }
}

fn clients(neighbors: &str, stations: &str) -> Vec<TetheringClientInfo> {
    // iw reports from the AP perspective. AP transmit is client download.
    let connected: std::collections::HashMap<_, _> = stations
        .split("Station ")
        .skip(1)
        .filter_map(|block| {
            let mac = block.split_whitespace().next()?;
            let read = |field: &str| -> Option<u64> {
                block.lines().find_map(|l| {
                    l.trim()
                        .strip_prefix(field)?
                        .split_whitespace()
                        .next()?
                        .parse()
                        .ok()
                })
            };
            Some((mac, read("tx bytes:").zip(read("rx bytes:"))))
        })
        .collect();
    neighbors
        .lines()
        .filter_map(|l| {
            let mut parts = l.split_whitespace();
            let ip = parts.next()?.parse().ok()?;
            parts.find(|s| *s == "lladdr")?;
            let addr = parts.next()?;
            let bytes = *connected.get(addr)?;
            let mac = addr
                .split(':')
                .map(|s| u8::from_str_radix(s, 16))
                .collect::<Result<Vec<_>, _>>()
                .ok()?
                .try_into()
                .ok()?;
            Some(TetheringClientInfo {
                ip,
                mac,
                hostname: String::new(),
                bytes,
            })
        })
        .collect()
}
pub fn poll_tethering_clients(nic: String) -> Result<Vec<TetheringClientInfo>> {
    let neigh = output("ip", &["-4", "neigh", "show", "dev", &nic])?;
    let stations = output("iw", &["dev", &nic, "station", "dump"])?;
    Ok(clients(&neigh, &stations))
}
pub fn run_diagnostics() -> DiagnosticsReport {
    let adapters = wifi().unwrap_or_default();
    let tun = Path::new("/dev/net/tun").exists();
    let mut checks = Vec::new();
    for (name, args) in [
        ("nmcli", vec!["--version"]),
        ("ip", vec!["-V"]),
        ("iw", vec!["--version"]),
        ("dnsmasq", vec!["--version"]),
        ("nft", vec!["--version"]),
    ] {
        let result = output(name, &args);
        checks.push(DiagnosticCheck {
            name: name.into(),
            passed: result.is_ok(),
            detail: result
                .unwrap_or_else(|e| e.to_string())
                .lines()
                .next()
                .unwrap_or("")
                .into(),
            healable: false,
        });
    }
    let available = adapters.iter().any(|a| {
        output(
            "nmcli",
            &["-g", "WIFI-PROPERTIES.AP", "device", "show", &a.name],
        )
        .is_ok_and(|s| s.eq_ignore_ascii_case("yes"))
    });
    for (name, passed, detail) in [
        ("Linux TUN", tun, "/dev/net/tun".into()),
        (
            "Wi-Fi AP support",
            available,
            adapters
                .iter()
                .map(|a| format!("{} ({})", a.name, a.description))
                .collect::<Vec<_>>()
                .join(", "),
        ),
    ] {
        checks.push(DiagnosticCheck {
            name: name.into(),
            passed,
            detail,
            healable: false,
        });
    }
    DiagnosticsReport {
        checks,
        adapters,
        wifi_direct_supported: available,
        is_elevated: Path::new(RUNTIME).exists(),
        wintun_dll_found: tun,
    }
}
pub fn run_self_healer() -> (Vec<String>, DiagnosticsReport) {
    let action = match output("nmcli", &["radio", "wifi", "on"]) {
        Ok(_) => "Enabled Wi-Fi via NetworkManager".into(),
        Err(e) => e.to_string(),
    };
    (vec![action], run_diagnostics())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ignores_stale_neighbors() {
        let devices=clients("10.88.0.2 lladdr 10:22:33:44:55:66 REACHABLE\n10.88.0.3 lladdr 22:33:44:55:66:77 STALE","Station 10:22:33:44:55:66 (on wlan1)\n    rx bytes: 1200\n    tx bytes: 9800");
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].bytes, Some((9800, 1200)));
        assert_eq!(devices[0].mac, [16, 34, 51, 68, 85, 102]);
    }
    #[test]
    fn preserves_active_uplink() {
        let nic = AdapterInfo {
            name: "wlan0".into(),
            description: "connected".into(),
            is_wireless: true,
            is_up: true,
            ipv4: None,
        };
        assert!(choose(&HotspotConfig::default(), &[nic]).is_err());
        assert!(!valid_iface("../all"));
        assert!(!valid_iface("wifi*"));
    }
}
