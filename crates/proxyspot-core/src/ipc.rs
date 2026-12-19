use crate::config::AppConfig;
use crate::device::{DeviceInfo, RoutingPolicy};
use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;

#[cfg(target_os="linux")]
pub const IPC_PIPE_NAME: &str = "/run/proxyspot/control.sock";
#[cfg(windows)]
pub const IPC_PIPE_NAME: &str = r"\\.\pipe\proxyspot-daemon";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HotspotState {
    Stopped,
    Starting,
    Running,
    KillSwitchTripped,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdapterInfo {
    pub name: String,
    pub description: String,
    pub is_wireless: bool,
    pub is_up: bool,
    pub ipv4: Option<Ipv4Addr>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticCheck {
    pub name: String,
    pub passed: bool,
    pub detail: String,
    pub healable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticsReport {
    pub checks: Vec<DiagnosticCheck>,
    pub adapters: Vec<AdapterInfo>,
    pub wifi_direct_supported: bool,
    pub is_elevated: bool,
    pub wintun_dll_found: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceStatusSnapshot {
    pub state: HotspotState,
    pub last_error: Option<String>,
    pub active_proxy_label: Option<String>,
    pub proxy_reachable: bool,
    pub ap_interface_name: Option<String>,
    pub fake_ip_entries: usize,
    pub total_rx_bytes: u64,
    pub total_tx_bytes: u64,
    pub devices: Vec<DeviceInfo>,
    pub config: AppConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DaemonCommand {
    GetStatus,
    UpdateConfig(AppConfig),
    StartHotspot,
    StopHotspot,
    SetDevicePolicy { ip: Ipv4Addr, policy: RoutingPolicy },
    RunDiagnostics,
    RunSelfHealer,
    DetectSystemProxy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DaemonResponse {
    Status(ServiceStatusSnapshot),
    Diagnostics(DiagnosticsReport),
    HealResult { actions: Vec<String>, report: DiagnosticsReport },
    DetectedProxy(Option<crate::config::ProxyProfile>),
    Ok,
    Error(String),
}
