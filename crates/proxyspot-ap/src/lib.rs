#[cfg(windows)]
pub mod diagnostics;
#[cfg(windows)]
pub mod healer;
#[cfg(windows)]
pub mod softap;

#[cfg(windows)]
pub use diagnostics::{is_process_elevated, list_network_adapters, run_diagnostics};
#[cfg(windows)]
pub use healer::{configure_ap_interface, run_self_healer};
#[cfg(windows)]
pub use softap::{poll_tethering_clients, SoftApController, StartedApInfo, TetheringClientInfo};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;
