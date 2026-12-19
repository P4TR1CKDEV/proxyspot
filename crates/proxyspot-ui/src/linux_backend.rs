use proxyspot_core::{DaemonCommand, DaemonResponse, IPC_PIPE_NAME};
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    time::Duration,
};

pub struct BackendClient;
impl BackendClient {
    pub fn new() -> Self {
        Self
    }
    pub fn is_using_daemon(&self) -> bool {
        true
    }
    pub fn shutdown_local(&self) {}
    pub fn send(&mut self, cmd: DaemonCommand) -> DaemonResponse {
        if matches!(cmd, DaemonCommand::DetectSystemProxy) {
            return DaemonResponse::DetectedProxy(proxyspot_core::detect_windows_system_proxy());
        }
        self.request(cmd).unwrap_or_else(|e|DaemonResponse::Error(format!("Linux service unavailable ({e}). Check proxyspot.service and your proxyspot group membership.")))
    }
    fn request(&self, mut cmd: DaemonCommand) -> anyhow::Result<DaemonResponse> {
        // The system daemon does not inherit the desktop session's proxy variables.
        if let DaemonCommand::UpdateConfig(cfg) = &mut cmd {
            if cfg.routing.auto_hook_system_proxy {
                if let Some(profile) = proxyspot_core::detect_windows_system_proxy() {
                    cfg.profiles.retain(|p| p.id != profile.id);
                    cfg.active_profile_id = Some(profile.id.clone());
                    cfg.profiles.push(profile);
                }
            }
        }
        let mut stream = UnixStream::connect(IPC_PIPE_NAME)?;
        stream.set_read_timeout(Some(Duration::from_secs(90)))?;
        stream.set_write_timeout(Some(Duration::from_secs(3)))?;
        let mut request = serde_json::to_vec(&cmd)?;
        request.push(b'\n');
        stream.write_all(&request)?;
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line)?;
        Ok(serde_json::from_str(&line)?)
    }
}
