use anyhow::Result;
#[cfg(windows)]
use anyhow::Context;
use proxyspot_daemon::{run_ipc_server, HotspotController};
#[cfg(windows)]
use std::ffi::OsString;
#[cfg(windows)]
use std::process::Command;
use std::sync::Arc;
#[cfg(windows)]
use std::time::Duration;
use tokio::sync::watch;
use tracing::{error, info};
#[cfg(windows)]
use windows_service::{
    define_windows_service,
    service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
        ServiceType,
    },
    service_control_handler::{self, ServiceControlHandlerResult},
    service_dispatcher,
};

#[cfg(windows)]
const SERVICE_NAME: &str = "ProxySpotDaemon";

#[cfg(windows)]
define_windows_service!(ffi_service_main, windows_service_main);

#[cfg(windows)]
fn windows_service_main(_arguments: Vec<OsString>) {
    if let Err(e) = run_service() {
        error!("ProxySpot Windows service error: {}", e);
    }
}

#[cfg(windows)]
fn run_service() -> Result<()> {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let tx_for_handler = shutdown_tx.clone();

    let status_handle =
        service_control_handler::register(
            SERVICE_NAME,
            move |control_event| match control_event {
                ServiceControl::Stop | ServiceControl::Shutdown => {
                    let _ = tx_for_handler.send(true);
                    ServiceControlHandlerResult::NoError
                }
                ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
                _ => ServiceControlHandlerResult::NotImplemented,
            },
        )?;

    status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Running,
        controls_accepted: ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    })?;

    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async move {
        let controller = Arc::new(HotspotController::new());
        if let Err(e) = run_ipc_server(Arc::clone(&controller), shutdown_rx).await {
            error!("IPC server exited with error: {}", e);
        }
        controller.stop_hotspot().await;
    });

    let _ = status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Stopped,
        controls_accepted: ServiceControlAccept::empty(),
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    });

    Ok(())
}

#[cfg(windows)]
fn install_service() -> Result<()> {
    let exe = std::env::current_exe().context("Cannot resolve daemon exe path")?;
    let bin_path = format!("\"{}\" --service", exe.display());
    let status = Command::new("sc")
        .args([
            "create",
            SERVICE_NAME,
            &format!("binPath= {}", bin_path),
            "start=",
            "auto",
            "DisplayName=",
            "ProxySpot Transparent Proxy Hotspot Daemon",
        ])
        .status()?;
    if !status.success() {
        anyhow::bail!("sc create failed (run as Administrator)");
    }
    println!(
        "Installed Windows service '{}'. Start it with: sc start {}",
        SERVICE_NAME, SERVICE_NAME
    );
    Ok(())
}

#[cfg(windows)]
fn uninstall_service() -> Result<()> {
    let _ = Command::new("sc").args(["stop", SERVICE_NAME]).status();
    let status = Command::new("sc").args(["delete", SERVICE_NAME]).status()?;
    if !status.success() {
        anyhow::bail!("sc delete failed (run as Administrator)");
    }
    println!("Uninstalled Windows service '{}'.", SERVICE_NAME);
    Ok(())
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    #[cfg(windows)]
    {
        let args: Vec<String> = std::env::args().collect();
        if args.iter().any(|a| a == "--install") {
            return install_service();
        }
        if args.iter().any(|a| a == "--uninstall") {
            return uninstall_service();
        }
        if args.iter().any(|a| a == "--service") {
            service_dispatcher::start(SERVICE_NAME, ffi_service_main)
                .context("Failed to start Windows service dispatcher")?;
            return Ok(());
        }
    }
    #[cfg(target_os = "linux")]
    if std::env::args().any(|a| a == "--cleanup") {
        return proxyspot_ap::cleanup();
    }

    // Default: foreground elevated daemon mode
    info!("Running ProxySpot daemon in foreground mode (Ctrl+C to exit)");
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async move {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let controller = Arc::new(HotspotController::new());

        let tx_ctrlc = shutdown_tx.clone();
        tokio::spawn(async move {
            #[cfg(target_os = "linux")]
            {
                use tokio::signal::unix::{signal, SignalKind};
                let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
                tokio::select! { _ = tokio::signal::ctrl_c()=>{}, _ = term.recv()=>{} }
            }
            #[cfg(windows)]
            let _ = tokio::signal::ctrl_c().await;
            info!("Shutdown requested, shutting down daemon...");
            let _ = tx_ctrlc.send(true);
        });

        if let Err(e) = run_ipc_server(Arc::clone(&controller), shutdown_rx).await {
            error!("IPC server error: {}", e);
        }
        controller.stop_hotspot().await;
    });

    Ok(())
}
