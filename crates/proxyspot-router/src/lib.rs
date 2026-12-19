pub mod engine;
pub mod proxy_client;
#[cfg(windows)]
pub mod wintun_iface;
#[cfg(target_os="linux")]
mod linux_tun;

pub use engine::TransparentProxyEngine;
pub use proxy_client::{connect_direct, connect_tcp, probe_proxy, TargetAddr};
#[cfg(windows)]
pub use wintun_iface::{WintunBridge, WintunBridge as TunBridge};
#[cfg(target_os="linux")]
pub use linux_tun::TunBridge;
