#[cfg_attr(target_os = "linux", path = "linux_autostart.rs")]
pub mod autostart;
pub mod config;
pub mod device;
pub mod ipc;
pub mod sysproxy;
pub mod updater;

pub use autostart::{is_autostart_enabled, set_autostart};
pub use config::{AppConfig, HotspotConfig, ProxyProfile, ProxyProtocol, RoutingConfig, ShareMode};
pub use device::{DeviceInfo, RoutingPolicy};
pub use ipc::{
    AdapterInfo, DaemonCommand, DaemonResponse, DiagnosticCheck, DiagnosticsReport, HotspotState,
    ServiceStatusSnapshot, IPC_PIPE_NAME,
};
#[cfg(windows)]
pub use sysproxy::detect_system_proxy as detect_windows_system_proxy;
pub use sysproxy::{detect_system_proxy, parse_proxy_spec};
pub use updater::{check_for_update, download_and_apply_update, UpdateInfo};
