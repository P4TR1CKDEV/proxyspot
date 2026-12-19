use anyhow::{anyhow, Context, Result};
use proxyspot_core::HotspotConfig;
use std::net::Ipv4Addr;
use tracing::{info, warn};

use crate::healer::{
    configure_ap_interface, find_wifi_direct_interface_name, heal_disabled_wifi_direct_pnp_devices,
};

#[cfg(target_os = "windows")]
use windows::{
    core::HSTRING,
    Devices::WiFiDirect::{
        WiFiDirectAdvertisementListenStateDiscoverability, WiFiDirectAdvertisementPublisher,
        WiFiDirectAdvertisementPublisherStatus, WiFiDirectConnectionListener,
        WiFiDirectConnectionRequestedEventArgs,
    },
    Foundation::TypedEventHandler,
    Networking::Connectivity::NetworkInformation,
    Networking::NetworkOperators::{
        NetworkOperatorTetheringManager, TetheringOperationStatus, TetheringOperationalState,
    },
    Security::Credentials::PasswordCredential,
};

#[derive(Debug, Clone)]
pub struct TetheringClientInfo {
    pub mac: [u8; 6],
    pub ip: Ipv4Addr,
    pub hostname: String,
}

fn parse_mac_str(s: &str) -> Option<[u8; 6]> {
    let parts: Vec<&str> = s.trim().split(|c| c == ':' || c == '-').collect();
    if parts.len() != 6 {
        return None;
    }
    let mut out = [0u8; 6];
    for (i, part) in parts.iter().enumerate() {
        out[i] = u8::from_str_radix(part, 16).ok()?;
    }
    Some(out)
}

#[cfg(target_os = "windows")]
fn sharing_profile(
    index: Option<u32>,
) -> Result<windows::Networking::Connectivity::ConnectionProfile> {
    use windows::Win32::NetworkManagement::IpHelper::{
        ConvertInterfaceIndexToLuid, ConvertInterfaceLuidToGuid,
    };
    let Some(index) = index else {
        return NetworkInformation::GetInternetConnectionProfile()
            .context("No Windows internet profile");
    };
    let mut luid = Default::default();
    let mut guid = windows::core::GUID::default();
    // Both API calls write to initialized, stack-owned output buffers.
    unsafe {
        ConvertInterfaceIndexToLuid(index, &mut luid).ok()?;
        ConvertInterfaceLuidToGuid(&luid, &mut guid).ok()?;
    }
    // Windows may take a few seconds to publish a newly created tunnel.
    for _ in 0..20 {
        for profile in NetworkInformation::GetConnectionProfiles()? {
            if profile
                .NetworkAdapter()
                .and_then(|a| a.NetworkAdapterId())
                .ok()
                == Some(guid)
            {
                return Ok(profile);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    Err(anyhow!(
        "Windows did not expose a profile for tunnel interface {index}. Proxy sharing stopped."
    ))
}

/// Queries live connected clients directly from Windows `NetworkOperatorTetheringManager::GetTetheringClients()`.
pub fn poll_tethering_clients(index: Option<u32>) -> Vec<TetheringClientInfo> {
    #[cfg(target_os = "windows")]
    {
        let mut results = Vec::new();
        let Ok(profile) = sharing_profile(index) else {
            return results;
        };
        let Ok(manager) = NetworkOperatorTetheringManager::CreateFromConnectionProfile(&profile)
        else {
            return results;
        };
        let Ok(clients) = manager.GetTetheringClients() else {
            return results;
        };
        let count = clients.Size().unwrap_or(0);
        for i in 0..count {
            let Ok(client) = clients.GetAt(i) else {
                continue;
            };
            let mac_str = client
                .MacAddress()
                .map(|h| h.to_string())
                .unwrap_or_default();
            let Some(mac) = parse_mac_str(&mac_str) else {
                continue;
            };

            let mut ip: Option<Ipv4Addr> = None;
            let mut hostname: Option<String> = None;

            if let Ok(hosts) = client.HostNames() {
                let hcount = hosts.Size().unwrap_or(0);
                for j in 0..hcount {
                    if let Ok(h) = hosts.GetAt(j) {
                        let name = h
                            .DisplayName()
                            .or_else(|_| h.RawName())
                            .map(|s| s.to_string())
                            .unwrap_or_default();
                        if let Ok(parsed_ip) = name.trim().parse::<Ipv4Addr>() {
                            ip = Some(parsed_ip);
                        } else if !name.trim().is_empty()
                            && !name.eq_ignore_ascii_case("unknown")
                            && hostname.is_none()
                        {
                            hostname = Some(name.trim().to_string());
                        }
                    }
                }
            }

            if let Some(ipv4) = ip {
                let label = hostname.unwrap_or_else(|| format!("Device-{}", ipv4.octets()[3]));
                results.push(TetheringClientInfo {
                    mac,
                    ip: ipv4,
                    hostname: label,
                });
            }
        }
        results
    }
    #[cfg(not(target_os = "windows"))]
    {
        Vec::new()
    }
}

#[derive(Debug, Clone)]
pub struct StartedApInfo {
    pub interface_name: String,
    pub gateway_ip: Ipv4Addr,
    /// True when Windows TetheringManager is handling the radio + DHCP (192.168.137.x).
    /// False when Wi-Fi Direct standalone SoftAP is active (uses ProxySpot's embedded DHCP on 10.88.0.1).
    pub managed_by_tethering: bool,
}

/// Direct Windows SoftAP controller:
/// 1. Primary: WinRT `NetworkOperatorTetheringManager` — turns on the real hardware 2.4/5 GHz
///    WPA2 beacon so every nearby phone/laptop discovers the SSID immediately.
/// 2. Fallback: WinRT `WiFiDirectAdvertisementPublisher` (Autonomous Group Owner + Legacy AP)
///    with verified `Started` state and active `ConnectionRequested` handler.
pub struct SoftApController {
    manager: Option<(std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>)>,
    #[cfg(target_os = "windows")]
    publisher: Option<WiFiDirectAdvertisementPublisher>,
    #[cfg(target_os = "windows")]
    _listener: Option<WiFiDirectConnectionListener>,
    interface_name: Option<String>,
    active_ssid: Option<String>,
}

unsafe impl Send for SoftApController {}

impl Default for SoftApController {
    fn default() -> Self {
        Self::new()
    }
}

impl SoftApController {
    pub fn new() -> Self {
        Self {
            manager: None,
            #[cfg(target_os = "windows")]
            publisher: None,
            #[cfg(target_os = "windows")]
            _listener: None,
            interface_name: None,
            active_ssid: None,
        }
    }

    pub fn is_running(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            if self.manager.is_some() {
                return true;
            }
            if let Some(ref pub_handle) = self.publisher {
                if let Ok(status) = pub_handle.Status() {
                    return status == WiFiDirectAdvertisementPublisherStatus::Started;
                }
            }
            false
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }

    pub fn interface_name(&self) -> Option<&str> {
        self.interface_name.as_deref()
    }

    pub fn active_ssid(&self) -> Option<&str> {
        self.active_ssid.as_deref()
    }

    pub fn start(&mut self, cfg: &HotspotConfig, index: Option<u32>) -> Result<StartedApInfo> {
        if cfg.ssid.trim().is_empty() {
            return Err(anyhow!("SSID cannot be empty"));
        }
        if cfg.passphrase.len() < 8 {
            return Err(anyhow!("WPA2 passphrase must be at least 8 characters"));
        }

        self.stop();

        #[cfg(target_os = "windows")]
        {
            // Try Primary: Windows NetworkOperatorTetheringManager (guaranteed visible SSID beacon).
            let tethering_err = match self.start_via_tethering_manager(cfg, index) {
                Ok(info) => return Ok(info),
                Err(e) => {
                    if index.is_some() {
                        return Err(e);
                    }
                    let msg = e.to_string();
                    // Never fall back to Wi-Fi Direct if TetheringManager is busy/transitioning,
                    // because Wi-Fi Direct conflicts with active Windows Mobile Hotspot tethering.
                    if msg.contains("OperationInProgress") || msg.contains("InTransition") {
                        return Err(anyhow!(
                            "Windows Mobile Hotspot is still transitioning ({}). Wait 2 seconds and click Start Hotspot again.",
                            msg
                        ));
                    }
                    warn!(
                        "NetworkOperatorTetheringManager failed ({}), falling back to WiFiDirectAdvertisementPublisher...",
                        msg
                    );
                    msg
                }
            };

            // Fallback: Direct Wi-Fi Direct Autonomous Group Owner SoftAP
            self.start_via_wifi_direct(cfg).map_err(|wfd_err| {
                anyhow!(
                    "Hotspot failed ({}). Wi-Fi Direct fallback also failed ({}).",
                    tethering_err,
                    wfd_err
                )
            })
        }

        #[cfg(not(target_os = "windows"))]
        {
            Err(anyhow!("SoftApController is only supported on Windows"))
        }
    }

    #[cfg(target_os = "windows")]
    fn start_windows_sharing(
        ssid: String,
        passphrase: String,
        index: Option<u32>,
    ) -> Result<(String, NetworkOperatorTetheringManager)> {
        // Ensure icssvc is running so TetheringManager can control the Wi-Fi radio.
        let _ = std::process::Command::new("sc")
            .args(["start", "icssvc"])
            .output();

        let profile = sharing_profile(index)?;

        let manager = NetworkOperatorTetheringManager::CreateFromConnectionProfile(&profile)
            .context("Failed to create NetworkOperatorTetheringManager")?;

        // Helper: wait up to 6s if Windows Mobile Hotspot is currently InTransition.
        let wait_until_settled = |mgr: &NetworkOperatorTetheringManager| {
            for _ in 0..20 {
                match mgr.TetheringOperationalState() {
                    Ok(TetheringOperationalState::InTransition) => {
                        std::thread::sleep(std::time::Duration::from_millis(300));
                    }
                    _ => break,
                }
            }
        };

        wait_until_settled(&manager);

        let ap_cfg = manager
            .GetCurrentAccessPointConfiguration()
            .context("Failed to read current AP configuration")?;
        let cur_ssid = ap_cfg.Ssid().map(|h| h.to_string()).unwrap_or_default();
        let cur_pass = ap_cfg
            .Passphrase()
            .map(|h| h.to_string())
            .unwrap_or_default();
        let config_matches = cur_ssid == ssid && cur_pass == passphrase;

        // Matching credentials alone cannot identify which uplink Windows is sharing.
        anyhow::ensure!(
            manager.TetheringOperationalState()? != TetheringOperationalState::InTransition,
            "Windows hotspot is InTransition"
        );
        if let Ok(TetheringOperationalState::On) = manager.TetheringOperationalState() {
            if config_matches && index.is_none() {
                info!(
                    "Windows Mobile Hotspot is already broadcasting '{}' — attaching directly.",
                    ssid
                );
                let iface = find_wifi_direct_interface_name()
                    .unwrap_or_else(|| "Local Area Connection* 1".to_string());
                return Ok((iface, manager));
            }
            // Otherwise stop cleanly and wait until Off before reconfiguring.
            manager.StopTetheringAsync()?.get()?;
            wait_until_settled(&manager);
            anyhow::ensure!(
                manager.TetheringOperationalState()? == TetheringOperationalState::Off,
                "Could not stop previous Windows sharing session"
            );
        }

        // Only call ConfigureAccessPointAsync if SSID or passphrase actually changed.
        if !config_matches {
            ap_cfg
                .SetSsid(&HSTRING::from(&ssid))
                .context("Failed to set AP SSID")?;
            ap_cfg
                .SetPassphrase(&HSTRING::from(&passphrase))
                .context("Failed to set AP Passphrase")?;
            manager
                .ConfigureAccessPointAsync(&ap_cfg)
                .context("ConfigureAccessPointAsync failed")?
                .get()
                .context("Applying SSID/Passphrase failed")?;
            std::thread::sleep(std::time::Duration::from_millis(300));
        }

        info!(
            "Starting Windows NetworkOperatorTetheringManager for SSID '{}'",
            ssid
        );

        // Retry cleanly up to 3 times if Windows reports OperationInProgress or WiFiDeviceOff.
        let mut last_status = TetheringOperationStatus::Unknown;
        for attempt in 1..=3 {
            wait_until_settled(&manager);
            if let Ok(TetheringOperationalState::On) = manager.TetheringOperationalState() {
                anyhow::ensure!(
                    attempt > 1 || index.is_none(),
                    "Windows started a different sharing session"
                );
                last_status = TetheringOperationStatus::Success;
                break;
            }

            let result = manager
                .StartTetheringAsync()
                .context("StartTetheringAsync call failed")?
                .get()
                .context("StartTetheringAsync wait failed")?;

            last_status = result.Status().unwrap_or(TetheringOperationStatus::Unknown);
            if last_status == TetheringOperationStatus::Success {
                break;
            }

            if last_status == TetheringOperationStatus::WiFiDeviceOff {
                warn!(
                    "Attempt {}: StartTetheringAsync returned WiFiDeviceOff — healing disabled Wi-Fi Direct PnP adapters...",
                    attempt
                );
                let _ = heal_disabled_wifi_direct_pnp_devices();
                std::thread::sleep(std::time::Duration::from_millis(1800));
            } else if last_status == TetheringOperationStatus::OperationInProgress {
                warn!(
                    "Attempt {}: StartTetheringAsync returned OperationInProgress — waiting for Windows to settle...",
                    attempt
                );
                std::thread::sleep(std::time::Duration::from_millis(1200));
            } else {
                break;
            }
        }

        if last_status != TetheringOperationStatus::Success {
            // One final check in case it finished transitioning to On.
            if !matches!(
                manager.TetheringOperationalState(),
                Ok(TetheringOperationalState::On)
            ) {
                return Err(anyhow!(
                    "Windows Mobile Hotspot returned {:?}. Try clicking 'Run Self-Healer' in Settings.",
                    last_status
                ));
            }
        }

        // Wait briefly for the virtual AP interface to come up
        std::thread::sleep(std::time::Duration::from_millis(600));
        let iface = find_wifi_direct_interface_name()
            .unwrap_or_else(|| "Local Area Connection* 1".to_string());

        // Enable IPv4 forwarding on the virtual AP interface so Wintun can route traffic
        let _ = std::process::Command::new("netsh")
            .args([
                "interface",
                "ipv4",
                "set",
                "interface",
                &iface,
                "forwarding=enabled",
            ])
            .output();

        Ok((iface, manager))
    }

    #[cfg(target_os = "windows")]
    fn start_via_tethering_manager(
        &mut self,
        cfg: &HotspotConfig,
        index: Option<u32>,
    ) -> Result<StartedApInfo> {
        // WinRT IAsyncOperation::get() MUST NOT be called from a COM STA thread (like the egui/winit UI thread).
        // Execute the WinRT TetheringManager setup on a fresh MTA worker thread!
        let ssid = cfg.ssid.clone();
        let passphrase = cfg.passphrase.clone();

        let (ready, started) = std::sync::mpsc::channel();
        let (stop, stopped) = std::sync::mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("proxyspot-tethering".into())
            .spawn(
                move || match Self::start_windows_sharing(ssid, passphrase, index) {
                    Err(e) => {
                        let _ = ready.send(Err(e));
                    }
                    Ok((iface, manager)) => {
                        if ready.send(Ok(iface)).is_ok() {
                            let _ = stopped.recv();
                        }
                        if let Err(e) = manager.StopTetheringAsync().and_then(|op| op.get()) {
                            warn!("Could not stop Windows hotspot: {e}");
                        }
                    }
                },
            )
            .context("Failed to spawn tethering worker thread")?;
        let iface = started.recv().context("Tethering worker exited")??;
        self.manager = Some((stop, worker));
        self.interface_name = Some(iface.clone());
        self.active_ssid = Some(cfg.ssid.clone());

        info!(
            "SoftAP broadcasting '{}' via NetworkOperatorTetheringManager on '{}'",
            cfg.ssid, iface
        );

        Ok(StartedApInfo {
            interface_name: iface,
            gateway_ip: Ipv4Addr::new(192, 168, 137, 1),
            managed_by_tethering: true,
        })
    }

    #[cfg(target_os = "windows")]
    fn start_via_wifi_direct(&mut self, cfg: &HotspotConfig) -> Result<StartedApInfo> {
        info!(
            "Starting WinRT WiFiDirectAdvertisementPublisher for SSID '{}'",
            cfg.ssid
        );

        let publisher = WiFiDirectAdvertisementPublisher::new()
            .context("Failed to create WiFiDirectAdvertisementPublisher")?;

        let advertisement = publisher
            .Advertisement()
            .context("Failed to get WiFiDirectAdvertisement")?;

        advertisement
            .SetIsAutonomousGroupOwnerEnabled(true)
            .context("Failed to enable Autonomous Group Owner (SoftAP mode)")?;

        advertisement
            .SetListenStateDiscoverability(
                WiFiDirectAdvertisementListenStateDiscoverability::Normal,
            )
            .context("Failed to set ListenStateDiscoverability")?;

        let legacy = advertisement
            .LegacySettings()
            .context("Failed to access WiFiDirectLegacySettings")?;

        legacy
            .SetIsEnabled(true)
            .context("Failed to enable Legacy SoftAP settings")?;
        legacy
            .SetSsid(&HSTRING::from(&cfg.ssid))
            .context("Failed to set SoftAP SSID")?;

        let cred = PasswordCredential::new().context("Failed to create PasswordCredential")?;
        cred.SetPassword(&HSTRING::from(&cfg.passphrase))
            .context("Failed to set passphrase on PasswordCredential")?;
        legacy
            .SetPassphrase(&cred)
            .context("Failed to apply passphrase to LegacySettings")?;

        // Attach a ConnectionListener with a real handler so Windows keeps the Legacy SoftAP beacon alive.
        let listener = WiFiDirectConnectionListener::new().ok();
        if let Some(ref l) = listener {
            let handler = TypedEventHandler::<
                WiFiDirectConnectionListener,
                WiFiDirectConnectionRequestedEventArgs,
            >::new(|_sender, _args| Ok(()));
            let _ = l.ConnectionRequested(&handler);
        }

        publisher
            .Start()
            .context("Failed to start Wi-Fi Direct SoftAP publisher")?;

        // Wait up to 3 seconds for the publisher to reach Started (never silently ignore Aborted!)
        let mut started = false;
        for _ in 0..30 {
            if let Ok(st) = publisher.Status() {
                if st == WiFiDirectAdvertisementPublisherStatus::Started {
                    started = true;
                    break;
                }
                if st == WiFiDirectAdvertisementPublisherStatus::Aborted {
                    return Err(anyhow!(
                        "Wi-Fi Direct SoftAP was aborted by the Wi-Fi driver. Make sure Wi-Fi is turned ON and not in Airplane Mode."
                    ));
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if !started {
            return Err(anyhow!(
                "Timed out waiting for Wi-Fi Direct SoftAP to start broadcasting."
            ));
        }

        self.publisher = Some(publisher);
        self._listener = listener;
        self.active_ssid = Some(cfg.ssid.clone());

        std::thread::sleep(std::time::Duration::from_millis(600));

        // ONLY configure static IP on the Microsoft Wi-Fi Direct Virtual Adapter — never overwrite the main Wi-Fi adapter!
        let iface = find_wifi_direct_interface_name()
            .unwrap_or_else(|| "Local Area Connection* 1".to_string());

        if let Err(e) = configure_ap_interface(&iface, cfg.gateway_ip, cfg.subnet_mask) {
            warn!(
                "SoftAP started, but static IP configuration on '{}' returned: {}",
                iface, e
            );
        }

        self.interface_name = Some(iface.clone());
        Ok(StartedApInfo {
            interface_name: iface,
            gateway_ip: cfg.gateway_ip,
            managed_by_tethering: false,
        })
    }

    pub fn stop(&mut self) {
        #[cfg(target_os = "windows")]
        {
            if let Some((stop, worker)) = self.manager.take() {
                let _ = stop.send(());
                let _ = worker.join();
                info!("Stopped Windows NetworkOperatorTetheringManager SoftAP");
            }
            if let Some(publisher) = self.publisher.take() {
                if let Err(e) = publisher.Stop() {
                    warn!("Error stopping WiFiDirectAdvertisementPublisher: {}", e);
                } else {
                    info!("Stopped Wi-Fi Direct SoftAP");
                }
            }
            self._listener = None;
        }
        self.interface_name = None;
        self.active_ssid = None;
    }
}

impl Drop for SoftApController {
    fn drop(&mut self) {
        self.stop();
    }
}
