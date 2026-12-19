use proxyspot_core::{DaemonCommand, DaemonResponse, IPC_PIPE_NAME};
use proxyspot_daemon::HotspotController;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::ClientOptions;
use tokio::runtime::Runtime;

/// Connects to the privileged `proxyspot-daemon` over Named Pipe IPC if running,
/// or seamlessly falls back to an in-process `HotspotController` for standalone use.
pub struct BackendClient {
    rt: Runtime,
    local_controller: Arc<HotspotController>,
    using_daemon: bool,
}

impl BackendClient {
    pub fn new() -> Self {
        let rt = Runtime::new().expect("Failed to create Tokio runtime for UI backend");
        let local_controller = rt.block_on(async { Arc::new(HotspotController::new()) });
        Self {
            rt,
            local_controller,
            using_daemon: false,
        }
    }

    pub fn is_using_daemon(&self) -> bool {
        self.using_daemon
    }

    pub fn send(&mut self, cmd: DaemonCommand) -> DaemonResponse {
        // Try Named Pipe daemon first
        if let Ok(resp) = self.rt.block_on(send_via_named_pipe(&cmd)) {
            self.using_daemon = true;
            return resp;
        }
        // Fallback to in-process controller
        self.using_daemon = false;
        let ctrl = Arc::clone(&self.local_controller);
        self.rt.block_on(async move { ctrl.handle_command(cmd).await })
    }

    pub fn shutdown_local(&self) {
        self.rt.block_on(self.local_controller.stop_hotspot());
    }
}

async fn send_via_named_pipe(cmd: &DaemonCommand) -> anyhow::Result<DaemonResponse> {
    let client = ClientOptions::new().open(IPC_PIPE_NAME)?;
    let (rd, mut wr) = tokio::io::split(client);
    let mut payload = serde_json::to_string(cmd)?;
    payload.push('\n');
    wr.write_all(payload.as_bytes()).await?;

    let mut lines = BufReader::new(rd).lines();
    if let Some(line) = lines.next_line().await? {
        let resp: DaemonResponse = serde_json::from_str(&line)?;
        return Ok(resp);
    }
    anyhow::bail!("Daemon closed pipe without response")
}
