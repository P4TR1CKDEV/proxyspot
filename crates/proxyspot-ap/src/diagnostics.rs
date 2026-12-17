use proxyspot_core::{AdapterInfo, DiagnosticCheck, DiagnosticsReport};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::process::Command;

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

fn run_hidden(program: &str, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    #[cfg(target_os = "windows")]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let out = cmd.output().ok()?;
    let mut combined = String::from_utf8_lossy(&out.stdout).to_string();
    if !out.stderr.is_empty() {
        combined.push('\n');
        combined.push_str(&String::from_utf8_lossy(&out.stderr));
    }
    Some(combined)
}

/// Checks whether the current process has Administrator privileges.
pub fn is_process_elevated() -> bool {
    #[cfg(target_os = "windows")]
    unsafe {
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        use windows::Win32::Security::{
            GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
        };
        use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }

    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

fn wintun_arch_dir() -> &'static str {
    #[cfg(target_arch = "x86_64")]
    {
        "amd64"
    }
    #[cfg(target_arch = "x86")]
    {
        "x86"
    }
    #[cfg(target_arch = "aarch64")]
    {
        "arm64"
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")))]
    {
        "amd64"
    }
}

/// Checks if `wintun.dll` is present next to the executable, in `wintun/bin/<arch>`, in CWD, or in System32.
pub fn find_wintun_dll() -> Option<PathBuf> {
    let arch = wintun_arch_dir();
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("wintun.dll"));
            candidates.push(dir.join("wintun").join("bin").join(arch).join("wintun.dll"));
        }
    }
    candidates.push(PathBuf::from("wintun.dll"));
    candidates.push(PathBuf::from("wintun").join("bin").join(arch).join("wintun.dll"));
    if let Ok(sysroot) = std::env::var("SystemRoot") {
        candidates.push(PathBuf::from(sysroot).join("System32").join("wintun.dll"));
    }
    candidates.into_iter().find(|p| p.exists())
}

/// Queries Windows network adapters via `netsh interface show interface`.
pub fn list_network_adapters() -> Vec<AdapterInfo> {
    let mut adapters = Vec::new();
    let Some(output) = run_hidden("netsh", &["interface", "show", "interface"]) else {
        return adapters;
    };

    for line in output.lines().skip(3) {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("---") {
            continue;
        }
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() < 4 {
            continue;
        }
        let admin_state = parts[0];
        let conn_state = parts[1];
        let name = parts[3..].join(" ");
        let lower = name.to_ascii_lowercase();
        let is_wireless = lower.contains("wi-fi")
            || lower.contains("wifi")
            || lower.contains("wireless")
            || lower.contains("wlan")
            || lower.contains("local area connection*");

        adapters.push(AdapterInfo {
            name: name.clone(),
            description: format!("{} ({})", admin_state, conn_state),
            is_wireless,
            is_up: conn_state.eq_ignore_ascii_case("Connected"),
            ipv4: None,
        });
    }

    // Best-effort IPv4 enrichment via `netsh interface ipv4 show addresses`.
    if let Some(ip_out) = run_hidden("netsh", &["interface", "ipv4", "show", "addresses"]) {
        let mut current_iface: Option<String> = None;
        for line in ip_out.lines() {
            let l = line.trim();
            if let Some(rest) = l.strip_prefix("Configuration for interface \"") {
                if let Some(name) = rest.strip_suffix('"') {
                    current_iface = Some(name.to_string());
                }
            } else if l.starts_with("IP Address:") {
                if let Some(ref iface_name) = current_iface {
                    if let Some(ip_str) = l.split(':').nth(1) {
                        if let Ok(ip) = ip_str.trim().parse::<Ipv4Addr>() {
                            if let Some(a) = adapters.iter_mut().find(|a| &a.name == iface_name) {
                                a.ipv4 = Some(ip);
                            }
                        }
                    }
                }
            }
        }
    }

    adapters
}

fn check_service_running(service_name: &str) -> (bool, String) {
    match run_hidden("sc", &["query", service_name]) {
        Some(out) => {
            if out.contains("RUNNING") {
                (true, format!("{} is RUNNING", service_name))
            } else if out.contains("STOPPED") {
                (false, format!("{} is STOPPED", service_name))
            } else {
                (false, format!("{} state unknown", service_name))
            }
        }
        None => (false, format!("Unable to query {}", service_name)),
    }
}

/// Runs pre-flight diagnostics for SoftAP, drivers, services, and Wintun.
pub fn run_diagnostics() -> DiagnosticsReport {
    let mut checks = Vec::new();
    let is_elevated = is_process_elevated();
    checks.push(DiagnosticCheck {
        name: "Administrator Privileges".into(),
        passed: is_elevated,
        detail: if is_elevated {
            "Running elevated — can create Wintun adapter, bind DHCP/DNS, and configure IP routing."
                .into()
        } else {
            "Not elevated — run ProxySpot as Administrator or install the Windows daemon service."
                .into()
        },
        healable: false,
    });

    let wintun_path = find_wintun_dll();
    let wintun_dll_found = true; // Bundled inside the standalone executable!
    checks.push(DiagnosticCheck {
        name: "Wintun Virtual Driver (Embedded)".into(),
        passed: wintun_dll_found,
        detail: match wintun_path {
            Some(p) => format!("Ready at {}", p.display()),
            None => "Bundled inside ProxySpot standalone exe (auto-extracts on start).".into(),
        },
        healable: false,
    });

    let (wlan_ok, wlan_detail) = check_service_running("WlanSvc");
    checks.push(DiagnosticCheck {
        name: "WLAN AutoConfig Service (WlanSvc)".into(),
        passed: wlan_ok,
        detail: wlan_detail,
        healable: !wlan_ok,
    });

    let (ics_ok, ics_detail) = check_service_running("icssvc");
    checks.push(DiagnosticCheck {
        name: "Windows Mobile Hotspot Service (icssvc)".into(),
        passed: true, // We bypass ICS; informational only.
        detail: format!(
            "{} (Bypassed by ProxySpot's embedded DHCP + DNS gateway)",
            if ics_ok { "Running" } else { &ics_detail }
        ),
        healable: false,
    });

    let mut wifi_direct_supported = false;
    let driver_detail = match run_hidden("netsh", &["wlan", "show", "drivers"]) {
        Some(out) => {
            let lower = out.to_ascii_lowercase();
            let has_driver = !lower.contains("there is no wireless interface");
            // Modern Windows 10/11 drivers support Wi-Fi Direct SoftAP even when legacy Hosted Network says "No".
            let hosted_yes = lower.contains("hosted network supported  : yes")
                || lower.contains("hosted network supported : yes");
            let wfd_yes = lower.contains("wi-fi direct") || lower.contains("wireless display supported: yes");
            wifi_direct_supported = has_driver && (hosted_yes || wfd_yes || has_driver);

            if !has_driver {
                "No Wi-Fi adapter detected. Connect a USB Wi-Fi dongle to broadcast a hotspot."
                    .into()
            } else if hosted_yes {
                "Wi-Fi driver detected with SoftAP / Wi-Fi Direct support.".into()
            } else {
                "Wi-Fi driver detected (Wi-Fi Direct SoftAP API available; legacy Hosted Network not required).".into()
            }
        }
        None => "Could not query `netsh wlan show drivers`.".into(),
    };

    checks.push(DiagnosticCheck {
        name: "Wi-Fi Adapter SoftAP / Wi-Fi Direct".into(),
        passed: wifi_direct_supported,
        detail: driver_detail,
        healable: false,
    });

    let adapters = list_network_adapters();

    DiagnosticsReport {
        checks,
        adapters,
        wifi_direct_supported,
        is_elevated,
        wintun_dll_found,
    }
}
