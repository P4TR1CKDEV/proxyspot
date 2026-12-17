use anyhow::Result;
use proxyspot_core::{DaemonCommand, DaemonResponse, IPC_PIPE_NAME};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::ServerOptions;
use tokio::sync::watch;
use tracing::{info, warn};

use crate::controller::HotspotController;

/// Serves newline-delimited JSON IPC commands over `\\.\pipe\proxyspot-daemon`.
pub async fn run_ipc_server(
    controller: Arc<HotspotController>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    info!("Starting Named Pipe IPC server at {}", IPC_PIPE_NAME);

    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(IPC_PIPE_NAME)?;

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    info!("Named Pipe IPC server stopping");
                    break;
                }
            }
            connected = server.connect() => {
                connected?;
                let connected_pipe = server;
                // Immediately prepare the next pipe instance for concurrent clients.
                server = ServerOptions::new().create(IPC_PIPE_NAME)?;

                let ctrl = Arc::clone(&controller);
                tokio::spawn(async move {
                    let (rd, mut wr) = tokio::io::split(connected_pipe);
                    let mut lines = BufReader::new(rd).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        if line.trim().is_empty() {
                            continue;
                        }
                        let resp = match serde_json::from_str::<DaemonCommand>(&line) {
                            Ok(cmd) => ctrl.handle_command(cmd).await,
                            Err(e) => DaemonResponse::Error(format!("Invalid IPC command: {}", e)),
                        };
                        if let Ok(mut out) = serde_json::to_string(&resp) {
                            out.push('\n');
                            if let Err(e) = wr.write_all(out.as_bytes()).await {
                                warn!("IPC write failed: {}", e);
                                break;
                            }
                        }
                    }
                });
            }
        }
    }
    Ok(())
}
