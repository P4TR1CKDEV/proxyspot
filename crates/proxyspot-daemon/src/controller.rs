use parking_lot::{Mutex, RwLock};
use proxyspot_ap::{poll_tethering_clients, run_diagnostics, run_self_healer, SoftApController};
use proxyspot_core::{
    detect_windows_system_proxy, AppConfig, DaemonCommand, DaemonResponse, HotspotState,
    ProxyProfile, RoutingConfig, RoutingPolicy, ServiceStatusSnapshot, ShareMode,
};
use proxyspot_gateway::{DeviceTable, DhcpServer, DnsServer, FakeIpPool};
use proxyspot_router::TransparentProxyEngine;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::watch;
use tracing::{error, info, warn};

/// Orchestrates Layer 1 (SoftAP), Layer 2 (DHCP + FakeIP DNS), and Layer 3 (Wintun Proxy Engine).
pub struct HotspotController {
    config: Arc<RwLock<AppConfig>>,
    routing_cfg: Arc<RwLock<RoutingConfig>>,
    active_proxy: Arc<RwLock<Option<ProxyProfile>>>,
    devices: DeviceTable,
    fake_ip_pool: FakeIpPool,
    proxy_reachable: Arc<AtomicBool>,
    state: Arc<RwLock<HotspotState>>,
    last_error: Arc<RwLock<Option<String>>>,
    ap_interface_name: Arc<RwLock<Option<String>>>,
    ap_controller: Arc<Mutex<SoftApController>>,
    shutdown_tx: Arc<Mutex<Option<watch::Sender<bool>>>>,
}

impl Default for HotspotController {
    fn default() -> Self {
        Self::new()
    }
}

impl HotspotController {
    pub fn new() -> Self {
        let config = AppConfig::load_or_default();
        let routing_cfg = config.routing.clone();
        let initial_proxy = resolve_active_proxy(&config);
        let devices = DeviceTable::new();

        // Spawn 1-second bandwidth rate ticker
        let devices_for_tick = devices.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
            loop {
                interval.tick().await;
                devices_for_tick.tick_rates();
            }
        });

        Self {
            config: Arc::new(RwLock::new(config)),
            routing_cfg: Arc::new(RwLock::new(routing_cfg)),
            active_proxy: Arc::new(RwLock::new(initial_proxy)),
            devices,
            fake_ip_pool: FakeIpPool::new(),
            proxy_reachable: Arc::new(AtomicBool::new(false)),
            state: Arc::new(RwLock::new(HotspotState::Stopped)),
            last_error: Arc::new(RwLock::new(None)),
            ap_interface_name: Arc::new(RwLock::new(None)),
            ap_controller: Arc::new(Mutex::new(SoftApController::new())),
            shutdown_tx: Arc::new(Mutex::new(None)),
        }
    }

    pub async fn handle_command(&self, cmd: DaemonCommand) -> DaemonResponse {
        match cmd {
            DaemonCommand::GetStatus => DaemonResponse::Status(self.status_snapshot()),
            DaemonCommand::UpdateConfig(new_cfg) => {
                if let Err(e) = new_cfg.save() {
                    warn!("Failed to persist config: {}", e);
                }
                let resolved = resolve_active_proxy(&new_cfg);
                *self.routing_cfg.write() = new_cfg.routing.clone();
                *self.active_proxy.write() = resolved;
                *self.config.write() = new_cfg;
                DaemonResponse::Status(self.status_snapshot())
            }
            DaemonCommand::StartHotspot => match self.start_hotspot().await {
                Ok(()) => DaemonResponse::Status(self.status_snapshot()),
                Err(e) => {
                    *self.state.write() = HotspotState::Error;
                    *self.last_error.write() = Some(e.clone());
                    DaemonResponse::Error(e)
                }
            },
            DaemonCommand::StopHotspot => {
                self.stop_hotspot();
                DaemonResponse::Status(self.status_snapshot())
            }
            DaemonCommand::SetDevicePolicy { ip, policy } => {
                self.set_device_policy(ip, policy);
                DaemonResponse::Status(self.status_snapshot())
            }
            DaemonCommand::RunDiagnostics => DaemonResponse::Diagnostics(run_diagnostics()),
            DaemonCommand::RunSelfHealer => {
                let (actions, report) = run_self_healer();
                DaemonResponse::HealResult { actions, report }
            }
            DaemonCommand::DetectSystemProxy => {
                let detected = detect_windows_system_proxy();
                DaemonResponse::DetectedProxy(detected)
            }
        }
    }

    pub fn set_device_policy(&self, ip: Ipv4Addr, policy: RoutingPolicy) {
        self.devices.set_policy(ip, policy);
    }

    pub async fn start_hotspot(&self) -> Result<(), String> {
        self.stop_hotspot();

        *self.state.write() = HotspotState::Starting;
        *self.last_error.write() = None;

        let cfg = self.config.read().clone();
        let resolved_proxy = resolve_active_proxy(&cfg);
        *self.active_proxy.write() = resolved_proxy.clone();
        *self.routing_cfg.write() = cfg.routing.clone();

        // Layer 1: Start SoftAP (TetheringManager primary -> Wi-Fi Direct fallback)
        let ap_info = {
            let mut ap = self.ap_controller.lock();
            ap.start(&cfg.hotspot).map_err(|e| format!("SoftAP failed: {}", e))?
        };
        *self.ap_interface_name.write() = Some(ap_info.interface_name.clone());
        info!(
            "Layer 1 SoftAP active on '{}' (gateway={}, tethering_managed={})",
            ap_info.interface_name, ap_info.gateway_ip, ap_info.managed_by_tethering
        );

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        *self.shutdown_tx.lock() = Some(shutdown_tx);

        // Layer 2: Embedded DHCP+DNS (Wi-Fi Direct mode) OR live Windows Tethering client poller
        if ap_info.managed_by_tethering {
            let devices_poller = self.devices.clone();
            let mut poll_rx = shutdown_rx.clone();
            tokio::spawn(async move {
                loop {
                    let clients = tokio::task::spawn_blocking(poll_tethering_clients)
                        .await
                        .unwrap_or_default();
                    let tuples: Vec<([u8; 6], Ipv4Addr, String)> = clients
                        .into_iter()
                        .map(|c| (c.mac, c.ip, c.hostname))
                        .collect();
                    devices_poller.sync_active_clients(&tuples);

                    tokio::select! {
                        _ = poll_rx.changed() => {
                            if *poll_rx.borrow() { break; }
                        }
                        _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {}
                    }
                }
            });
        } else {
            let dhcp = DhcpServer::new(cfg.hotspot.clone(), self.devices.clone());
            let dhcp_rx = shutdown_rx.clone();
            let err_ref = Arc::clone(&self.last_error);
            tokio::spawn(async move {
                if let Err(e) = dhcp.run(dhcp_rx).await {
                    error!("DHCP server error: {}", e);
                    *err_ref.write() = Some(format!("DHCP server: {}", e));
                }
            });

            // Layer 2b: Embedded FakeIP DNS Server
            let dns = DnsServer::new(
                ap_info.gateway_ip,
                self.fake_ip_pool.clone(),
                cfg.routing.enable_fake_ip_dns,
            );
            let dns_rx = shutdown_rx.clone();
            let err_ref2 = Arc::clone(&self.last_error);
            tokio::spawn(async move {
                if let Err(e) = dns.run(dns_rx).await {
                    error!("DNS server error: {}", e);
                    *err_ref2.write() = Some(format!("DNS server: {}", e));
                }
            });
        }

        // Layer 3: Wintun + smoltcp Transparent Proxy Engine (only in Proxy ShareMode)
        if cfg.routing.share_mode == ShareMode::Proxy {
            let engine = TransparentProxyEngine::new(
                Arc::clone(&self.routing_cfg),
                Arc::clone(&self.active_proxy),
                self.devices.clone(),
                self.fake_ip_pool.clone(),
                Arc::clone(&self.proxy_reachable),
            );
            let engine_rx = shutdown_rx.clone();
            let err_ref3 = Arc::clone(&self.last_error);
            tokio::spawn(async move {
                if let Err(e) = engine.run(engine_rx).await {
                    error!("TransparentProxyEngine error: {}", e);
                    *err_ref3.write() = Some(format!("Proxy engine: {}", e));
                }
            });
        } else {
            info!("Direct Wi-Fi Sharing mode active — sharing internet directly without proxy.");
        }

        *self.state.write() = HotspotState::Running;
        Ok(())
    }

    pub fn stop_hotspot(&self) {
        if let Some(tx) = self.shutdown_tx.lock().take() {
            let _ = tx.send(true);
        }
        self.ap_controller.lock().stop();
        *self.ap_interface_name.write() = None;
        *self.state.write() = HotspotState::Stopped;
        info!("Hotspot stopped cleanly");
    }

    pub fn status_snapshot(&self) -> ServiceStatusSnapshot {
        let cfg = self.config.read().clone();
        let proxy_reachable = self.proxy_reachable.load(Ordering::Relaxed);
        let mut state = *self.state.read();
        if state == HotspotState::Running
            && cfg.routing.share_mode == ShareMode::Proxy
            && cfg.routing.kill_switch
            && !proxy_reachable
        {
            state = HotspotState::KillSwitchTripped;
        }
        let active_proxy_label = if cfg.routing.share_mode == ShareMode::Direct {
            Some("Direct Wi-Fi Sharing (No Proxy)".to_string())
        } else {
            self.active_proxy
                .read()
                .as_ref()
                .map(|p| format!("{} ({})", p.name, p.protocol.as_str()))
        };
        let (total_rx_bytes, total_tx_bytes) = self.devices.totals();

        ServiceStatusSnapshot {
            state,
            last_error: self.last_error.read().clone(),
            active_proxy_label,
            proxy_reachable,
            ap_interface_name: self.ap_interface_name.read().clone(),
            fake_ip_entries: self.fake_ip_pool.len(),
            total_rx_bytes,
            total_tx_bytes,
            devices: self.devices.snapshot(),
            config: cfg,
        }
    }
}

fn resolve_active_proxy(cfg: &AppConfig) -> Option<ProxyProfile> {
    if cfg.routing.auto_hook_system_proxy {
        if let Some(sys) = detect_windows_system_proxy() {
            return Some(sys);
        }
    }
    cfg.active_profile().cloned()
}
