#[cfg(windows)]
mod windows_meter;
pub mod controller;
#[cfg_attr(target_os="linux",path="linux_ipc.rs")]
pub mod ipc_server;

pub use controller::HotspotController;
pub use ipc_server::run_ipc_server;
