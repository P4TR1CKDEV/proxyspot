use crate::HotspotController;
use anyhow::Result;
use proxyspot_core::{DaemonCommand, DaemonResponse, IPC_PIPE_NAME};
use std::{os::unix::fs::PermissionsExt, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
    sync::watch,
    time::timeout,
};

pub async fn run_ipc_server(
    controller: Arc<HotspotController>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    // systemd owns the runtime directory. Only root and trusted members of the
    // service group may read Wi-Fi and upstream credentials or control sharing.
    let listener = UnixListener::bind(IPC_PIPE_NAME)?;
    std::fs::set_permissions(IPC_PIPE_NAME, std::fs::Permissions::from_mode(0o660))?;
    loop {
        tokio::select! {
            _=shutdown.changed()=>break,
            incoming=listener.accept()=>{
                let (mut stream,_)=incoming?;
                let mut line=String::new();
                let mut read=BufReader::new((&mut stream).take(65536));
                if !matches!(timeout(Duration::from_secs(2),read.read_line(&mut line)).await,Ok(Ok(_))) || !line.ends_with('\n'){continue;}
                let response=match serde_json::from_str::<DaemonCommand>(&line){
                    Ok(cmd)=>controller.handle_command(cmd).await,
                    Err(_)=>DaemonResponse::Error("Invalid command".into()),
                };
                let mut data=serde_json::to_vec(&response)?;
                data.push(b'\n');
                let _=timeout(Duration::from_secs(2),stream.write_all(&data)).await;
            }
        }
    }
    Ok(())
}
