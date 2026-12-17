use anyhow::{anyhow, Context, Result};
use proxyspot_core::HotspotConfig;
use tracing::{info, warn};

use crate::healer::{configure_ap_interface, find_wifi_direct_interface_name};

#[cfg(target_os = "windows")]
use windows::{
    core::HSTRING,
    Devices::WiFiDirect::{
        WiFiDirectAdvertisementListenStateDiscoverability, WiFiDirectAdvertisementPublisher,
        WiFiDirectAdvertisementPublisherStatus, WiFiDirectConnectionListener,
    },
    Security::Credentials::PasswordCredential,
};

/// Direct Windows SoftAP controller using WinRT `WiFiDirectAdvertisementPublisher`.
/// Bypasses Windows Settings Mobile Hotspot UI and Windows ICS (`SharedAccess`).
pub struct SoftApController {
    #[cfg(target_os = "windows")]
    publisher: Option<WiFiDirectAdvertisementPublisher>,
    #[cfg(target_os = "windows")]
    _listener: Option<WiFiDirectConnectionListener>,
    interface_name: Option<String>,
    active_ssid: Option<String>,
}

// WiFiDirectAdvertisementPublisher is an agile WinRT object safe to move across threads.
unsafe impl Send for SoftApController {}

impl Default for SoftApController {
    fn default() -> Self {
        Self::new()
    }
}

impl SoftApController {
    pub fn new() -> Self {
        Self {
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

    /// Starts broadcasting the Wi-Fi Direct SoftAP with the configured SSID and passphrase,
    /// then assigns the static gateway IP (`10.88.0.1/24`) to the virtual adapter.
    pub fn start(&mut self, cfg: &HotspotConfig) -> Result<String> {
        if cfg.ssid.trim().is_empty() {
            return Err(anyhow!("SSID cannot be empty"));
        }
        if cfg.passphrase.len() < 8 {
            return Err(anyhow!("WPA2 passphrase must be at least 8 characters"));
        }

        self.stop();

        #[cfg(target_os = "windows")]
        {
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

            let cred = PasswordCredential::new()
                .context("Failed to create PasswordCredential")?;
            cred.SetPassword(&HSTRING::from(&cfg.passphrase))
                .context("Failed to set passphrase on PasswordCredential")?;
            legacy
                .SetPassphrase(&cred)
                .context("Failed to apply passphrase to LegacySettings")?;

            // Keep a connection listener alive so legacy Wi-Fi clients can associate cleanly.
            let listener = WiFiDirectConnectionListener::new().ok();

            publisher
                .Start()
                .context("Failed to start Wi-Fi Direct SoftAP publisher")?;

            self.publisher = Some(publisher);
            self._listener = listener;
            self.active_ssid = Some(cfg.ssid.clone());

            // Give Windows a brief moment to bring up the virtual adapter, then configure its IP.
            std::thread::sleep(std::time::Duration::from_millis(600));

            let iface = cfg
                .preferred_adapter
                .clone()
                .or_else(find_wifi_direct_interface_name)
                .unwrap_or_else(|| "Local Area Connection* 1".to_string());

            if let Err(e) = configure_ap_interface(&iface, cfg.gateway_ip, cfg.subnet_mask) {
                warn!(
                    "SoftAP started, but static IP configuration on '{}' returned: {}",
                    iface, e
                );
            }

            self.interface_name = Some(iface.clone());
            Ok(iface)
        }

        #[cfg(not(target_os = "windows"))]
        {
            Err(anyhow!("SoftApController is only supported on Windows"))
        }
    }

    pub fn stop(&mut self) {
        #[cfg(target_os = "windows")]
        {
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
