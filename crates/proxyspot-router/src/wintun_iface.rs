use anyhow::{anyhow, Context, Result};
use proxyspot_core::RoutingConfig;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

/// Async packet bridge around a Wintun virtual network interface (`ProxySpotTUN`).
pub struct WintunBridge {
    pub rx_from_tun: mpsc::Receiver<Vec<u8>>,
    pub tx_to_tun: mpsc::Sender<Vec<u8>>,
    _session: Arc<wintun::Session>,
    _adapter: Arc<wintun::Adapter>,
}

impl WintunBridge {
    /// Opens or creates the Wintun adapter, configures its IPv4 address + FakeIP route,
    /// and starts the RX/TX packet pump threads.
    pub fn start(cfg: &RoutingConfig, shutdown: watch::Receiver<bool>) -> Result<Self> {
        let dll_path = locate_wintun_dll().ok_or_else(|| {
            anyhow!(
                "wintun.dll not found. Place wintun.dll (amd64 from wintun.net) next to the executable or in System32."
            )
        })?;

        info!("Loading Wintun from {}", dll_path.display());
        let wintun = unsafe {
            wintun::load_from_path(&dll_path)
                .with_context(|| format!("Failed to load wintun.dll from {}", dll_path.display()))?
        };

        let adapter = match wintun::Adapter::open(&wintun, &cfg.tun_adapter_name) {
            Ok(a) => {
                info!("Opened existing Wintun adapter '{}'", cfg.tun_adapter_name);
                a
            }
            Err(_) => {
                info!("Creating new Wintun adapter '{}'", cfg.tun_adapter_name);
                wintun::Adapter::create(&wintun, &cfg.tun_adapter_name, "ProxySpot", None)
                    .context("Failed to create Wintun adapter (are you running as Administrator?)")?
            }
        };

        let session = Arc::new(
            adapter
                .start_session(wintun::MAX_RING_CAPACITY)
                .context("Failed to start Wintun ring session")?,
        );

        configure_tun_ip_and_routes(&cfg.tun_adapter_name, cfg.tun_ip)?;

        let (rx_tx, rx_from_tun) = mpsc::channel::<Vec<u8>>(2048);
        let (tx_to_tun, mut tx_rx) = mpsc::channel::<Vec<u8>>(2048);

        // RX thread: reads raw IP packets from Wintun and sends them into Tokio.
        let session_rx = Arc::clone(&session);
        let shutdown_rx = shutdown.clone();
        std::thread::Builder::new()
            .name("wintun-rx".into())
            .spawn(move || {
                while !*shutdown_rx.borrow() {
                    match session_rx.receive_blocking() {
                        Ok(packet) => {
                            let bytes = packet.bytes().to_vec();
                            if rx_tx.blocking_send(bytes).is_err() {
                                break;
                            }
                        }
                        Err(_) => {
                            if *shutdown_rx.borrow() {
                                break;
                            }
                        }
                    }
                }
                info!("Wintun RX thread exited");
            })?;

        // TX thread: receives raw IP packets from our userspace stack and writes them to Wintun.
        let session_tx = Arc::clone(&session);
        std::thread::Builder::new()
            .name("wintun-tx".into())
            .spawn(move || {
                while let Some(buf) = tx_rx.blocking_recv() {
                    match session_tx.allocate_send_packet(buf.len() as u16) {
                        Ok(mut pkt) => {
                            pkt.bytes_mut().copy_from_slice(&buf);
                            session_tx.send_packet(pkt);
                        }
                        Err(e) => {
                            warn!("Wintun allocate_send_packet failed: {}", e);
                        }
                    }
                }
                info!("Wintun TX thread exited");
            })?;

        Ok(Self {
            rx_from_tun,
            tx_to_tun,
            _session: session,
            _adapter: adapter,
        })
    }
}

#[cfg(target_arch = "x86_64")]
const EMBEDDED_WINTUN_DLL: &[u8] = include_bytes!("../../../wintun/bin/amd64/wintun.dll");
#[cfg(target_arch = "x86")]
const EMBEDDED_WINTUN_DLL: &[u8] = include_bytes!("../../../wintun/bin/x86/wintun.dll");
#[cfg(target_arch = "aarch64")]
const EMBEDDED_WINTUN_DLL: &[u8] = include_bytes!("../../../wintun/bin/arm64/wintun.dll");
#[cfg(not(any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")))]
const EMBEDDED_WINTUN_DLL: &[u8] = &[];

fn wintun_arch_dir() -> &'static str {
    #[cfg(target_arch = "x86_64")]
    {
        "amd64"
    }
    #[cfg(target_arch = "x86")]
    {
        "x86"
    }
    #[cfg(target_arch = "aarch64")]
    {
        "arm64"
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")))]
    {
        "amd64"
    }
}

/// Ensures the architecture-matching `wintun.dll` is extracted from the standalone binary
/// into `%LOCALAPPDATA%\ProxySpot\bin\wintun.dll` if not already present.
pub fn ensure_embedded_wintun_dll() -> Option<PathBuf> {
    if EMBEDDED_WINTUN_DLL.is_empty() {
        return None;
    }
    let base = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    let dir = base.join("ProxySpot").join("bin");
    let target = dir.join("wintun.dll");

    let needs_write = match std::fs::metadata(&target) {
        Ok(m) => m.len() != EMBEDDED_WINTUN_DLL.len() as u64,
        Err(_) => true,
    };

    if needs_write {
        if std::fs::create_dir_all(&dir).is_ok() {
            if let Err(e) = std::fs::write(&target, EMBEDDED_WINTUN_DLL) {
                warn!("Failed to extract embedded wintun.dll to {}: {}", target.display(), e);
                return None;
            }
            info!("Extracted embedded wintun.dll ({}) to {}", wintun_arch_dir(), target.display());
        }
    }

    target.exists().then_some(target)
}

fn locate_wintun_dll() -> Option<PathBuf> {
    let arch = wintun_arch_dir();
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("wintun.dll"));
            candidates.push(dir.join("wintun").join("bin").join(arch).join("wintun.dll"));
        }
    }
    candidates.push(PathBuf::from("wintun.dll"));
    candidates.push(PathBuf::from("wintun").join("bin").join(arch).join("wintun.dll"));
    if let Some(found) = candidates.into_iter().find(|p| p.exists()) {
        return Some(found);
    }
    if let Some(extracted) = ensure_embedded_wintun_dll() {
        return Some(extracted);
    }
    if let Ok(sysroot) = std::env::var("SystemRoot") {
        let sys_dll = PathBuf::from(sysroot).join("System32").join("wintun.dll");
        if sys_dll.exists() {
            return Some(sys_dll);
        }
    }
    None
}

fn run_netsh(args: &[&str]) -> Result<()> {
    let mut cmd = Command::new("netsh");
    cmd.args(args);
    #[cfg(target_os = "windows")]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let out = cmd.output()?;
    if !out.status.success() {
        warn!(
            "netsh {:?} returned {}: {}",
            args,
            out.status,
            String::from_utf8_lossy(&out.stdout).trim()
        );
    }
    Ok(())
}

fn configure_tun_ip_and_routes(adapter_name: &str, tun_ip: Ipv4Addr) -> Result<()> {
    let ip_str = tun_ip.to_string();
    run_netsh(&[
        "interface",
        "ip",
        "set",
        "address",
        &format!("name={}", adapter_name),
        "source=static",
        &format!("addr={}", ip_str),
        "mask=255.255.255.0",
    ])?;

    run_netsh(&[
        "interface",
        "ipv4",
        "set",
        "interface",
        adapter_name,
        "forwarding=enabled",
    ])?;

    // Route the entire FakeIP subnet (198.18.0.0/15) straight into ProxySpotTUN!
    run_netsh(&[
        "interface",
        "ipv4",
        "add",
        "route",
        "198.18.0.0/15",
        adapter_name,
        &ip_str,
        "metric=5",
    ])?;

    Ok(())
}
