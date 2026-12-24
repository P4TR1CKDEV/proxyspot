use parking_lot::{Mutex, RwLock};
use proxyspot_ap::{poll_tethering_clients, run_diagnostics, run_self_healer, SoftApController};
use proxyspot_core::{
    detect_system_proxy, AppConfig, DaemonCommand, DaemonResponse, HotspotState, ProxyProfile,
    RoutingConfig, RoutingPolicy, ServiceStatusSnapshot, ShareMode,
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
    lifecycle: tokio::sync::Mutex<()>,
    #[cfg(windows)]
    meter: Mutex<Option<tokio::task::JoinHandle<()>>>,
    engine: Mutex<Option<tokio::task::JoinHandle<()>>>,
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
        #[cfg(target_os = "linux")]
        if std::env::var_os("STATE_DIRECTORY").is_some() && !AppConfig::config_path().exists() {
            if let Err(e) = config.save() {
                warn!("Could not save initial Linux settings: {e}");
            }
        }
        let routing_cfg = config.routing.clone();
        let initial_proxy = config.resolved_proxy();
        let devices = DeviceTable::new();

        // Spawn 1-second bandwidth rate ticker
        let devices_for_tick = devices.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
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
            lifecycle: Default::default(),
            #[cfg(windows)]
            meter: Default::default(),
            engine: Default::default(),
            shutdown_tx: Arc::new(Mutex::new(None)),
        }
    }

    pub async fn handle_command(&self, cmd: DaemonCommand) -> DaemonResponse {
        let _guard = match &cmd {
            DaemonCommand::StartHotspot
            | DaemonCommand::StopHotspot
            | DaemonCommand::UpdateConfig(_) => Some(self.lifecycle.lock().await),
            _ => None,
        };
        match cmd {
            DaemonCommand::GetStatus => DaemonResponse::Status(self.status_snapshot()),
            DaemonCommand::UpdateConfig(new_cfg) => {
                if let Err(e) = new_cfg.save() {
                    warn!("Failed to persist config: {}", e);
                }
                let resolved = new_cfg.resolved_proxy();
                let old = self.config.read().clone();
                let restart = *self.state.read() == HotspotState::Running
                    && (old.hotspot != new_cfg.hotspot
                        || old.routing.share_mode != new_cfg.routing.share_mode
                        || (new_cfg.routing.share_mode == ShareMode::Proxy
                            && (old.active_profile() != new_cfg.active_profile()
                                || old.routing.auto_hook_system_proxy
                                    != new_cfg.routing.auto_hook_system_proxy
                                || old.routing.tun_ip != new_cfg.routing.tun_ip
                                || old.routing.tun_adapter_name
                                    != new_cfg.routing.tun_adapter_name
                                || *self.active_proxy.read() != resolved)));
                *self.routing_cfg.write() = new_cfg.routing.clone();
                if restart || *self.state.read() != HotspotState::Running {
                    *self.active_proxy.write() = resolved;
                }
                *self.config.write() = new_cfg;
                if restart {
                    return self.start_response().await;
                }
                DaemonResponse::Status(self.status_snapshot())
            }
            DaemonCommand::StartHotspot => self.start_response().await,
            DaemonCommand::StopHotspot => {
                self.stop_hotspot().await;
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
                let detected = detect_system_proxy();
                DaemonResponse::DetectedProxy(detected)
            }
        }
    }

    pub fn set_device_policy(&self, ip: Ipv4Addr, policy: RoutingPolicy) {
        self.devices.set_policy(ip, policy);
    }

    async fn start_response(&self) -> DaemonResponse {
        match self.start_hotspot().await {
            Ok(()) => DaemonResponse::Status(self.status_snapshot()),
            Err(e) => {
                self.stop_hotspot().await;
                *self.state.write() = HotspotState::Error;
                *self.last_error.write() = Some(e.clone());
                DaemonResponse::Error(e)
            }
        }
    }

    async fn start_hotspot(&self) -> Result<(), String> {
        self.stop_hotspot().await;

        *self.state.write() = HotspotState::Starting;
        *self.last_error.write() = None;

        let cfg = self.config.read().clone();
        let resolved_proxy = cfg.resolved_proxy();
        *self.active_proxy.write() = resolved_proxy.clone();
        *self.routing_cfg.write() = cfg.routing.clone();

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        *self.shutdown_tx.lock() = Some(shutdown_tx.clone());
        let tunnel = if cfg.routing.share_mode == ShareMode::Proxy {
            let engine = TransparentProxyEngine::new(
                Arc::clone(&self.routing_cfg),
                Arc::new(RwLock::new(resolved_proxy)),
                self.devices.clone(),
                self.fake_ip_pool.clone(),
                Arc::clone(&self.proxy_reachable),
            );
            let bridge = engine
                .prepare(shutdown_rx.clone())
                .await
                .map_err(|e| format!("Proxy startup: {e:#}"))?;
            let index = bridge.index;
            let engine_rx = shutdown_rx.clone();
            let errors = self.last_error.clone();
            let state = self.state.clone();
            let ap = self.ap_controller.clone();
            *self.engine.lock() = Some(tokio::spawn(async move {
                if let Err(e) = engine.run(bridge, engine_rx).await {
                    let _ = shutdown_tx.send(true);
                    ap.lock().stop();
                    *errors.write() = Some(format!("Proxy engine: {e:#}"));
                    *state.write() = HotspotState::Error;
                }
            }));
            Some(index)
        } else {
            None
        };
        let ap_info = {
            let mut ap = self.ap_controller.lock();
            if *shutdown_rx.borrow() {
                return Err("Tunnel stopped before sharing began".into());
            }
            ap.start(&cfg.hotspot, tunnel)
                .map_err(|e| format!("SoftAP failed: {e:#}"))?
        };
        *self.ap_interface_name.write() = Some(ap_info.interface_name.clone());
        info!(
            "Layer 1 SoftAP active on '{}' (gateway={}, tethering_managed={})",
            ap_info.interface_name, ap_info.gateway_ip, ap_info.managed_by_tethering
        );

        #[cfg(windows)]
        {
            let devices = self.devices.clone();
            let stop = shutdown_rx.clone();
            let gateway = ap_info.gateway_ip;
            *self.meter.lock() = Some(tokio::task::spawn_blocking(move || {
                crate::windows_meter::run(gateway, devices, stop);
            }));
        }
        // Refresh the client list and any station counters in the same sample.
        if ap_info.managed_by_tethering {
            #[cfg(target_os = "linux")]
            let interface = ap_info.interface_name.clone();
            let devices_poller = self.devices.clone();
            let mut poll_rx = shutdown_rx.clone();
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        _ = poll_rx.changed() => break,
                        _ = interval.tick() => {}
                    }
                    #[cfg(windows)]
                    let source = tunnel;
                    #[cfg(target_os = "linux")]
                    let source = interface.clone();
                    // A transient query failure is not a disconnect. Keep session
                    // totals and policies until a successful client list replaces them.
                    let Ok(Ok(clients)) =
                        tokio::task::spawn_blocking(move || poll_tethering_clients(source)).await
                    else {
                        continue;
                    };
                    let tuples: Vec<([u8; 6], Ipv4Addr, String)> = clients
                        .iter()
                        .map(|c| (c.mac, c.ip, c.hostname.clone()))
                        .collect();
                    if *poll_rx.borrow() {
                        break;
                    }
                    devices_poller.sync_active_clients(&tuples);
                    #[cfg(target_os = "linux")]
                    for client in clients {
                        if let Some((down, up)) = client.bytes {
                            devices_poller.station_sample(
                                client.ip,
                                down,
                                up,
                                std::time::Instant::now(),
                            );
                        }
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

        let mut state = self.state.write();
        if *shutdown_rx.borrow() {
            return Err("Tunnel stopped during startup".into());
        }
        *state = HotspotState::Running;
        Ok(())
    }

    pub async fn stop_hotspot(&self) {
        self.ap_controller.lock().stop();
        if let Some(tx) = self.shutdown_tx.lock().take() {
            let _ = tx.send(true);
        }
        #[cfg(windows)]
        {
            let meter = self.meter.lock().take();
            if let Some(worker) = meter {
                let _ = worker.await;
            }
        }
        let engine = self.engine.lock().take();
        if let Some(task) = engine {
            let _ = task.await;
        }
        self.proxy_reachable.store(false, Ordering::Relaxed);
        self.devices.clear();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn missing_proxy_never_starts_normal_sharing() {
        let ctrl = HotspotController::new();
        let mut cfg = AppConfig::default();
        cfg.routing.auto_hook_system_proxy = false;
        cfg.active_profile_id = None;
        *ctrl.config.write() = cfg;
        let result = ctrl.handle_command(DaemonCommand::StartHotspot).await;
        assert!(matches!(result, DaemonResponse::Error(_)));
        let status = ctrl.status_snapshot();
        assert_eq!(status.state, HotspotState::Error);
        assert!(status.ap_interface_name.is_none());
        assert!(!status.proxy_reachable);
        assert!(ctrl.shutdown_tx.lock().is_none());
    }
}
