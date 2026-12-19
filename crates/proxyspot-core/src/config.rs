use anyhow::Result;
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProxyProtocol {
    Socks5,
    Http,
}

impl ProxyProtocol {
    pub fn as_str(&self) -> &'static str {
        match self {
            ProxyProtocol::Socks5 => "SOCKS5",
            ProxyProtocol::Http => "HTTP CONNECT",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyProfile {
    pub id: String,
    pub name: String,
    pub protocol: ProxyProtocol,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
}

impl ProxyProfile {
    pub fn addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotspotConfig {
    pub ssid: String,
    pub passphrase: String,
    pub gateway_ip: Ipv4Addr,
    pub subnet_mask: Ipv4Addr,
    pub dhcp_pool_start: u8,
    pub dhcp_pool_end: u8,
    pub preferred_adapter: Option<String>,
}

impl Default for HotspotConfig {
    fn default() -> Self {
        Self {
            #[cfg(target_os = "linux")]
            ssid: "ProxySpot".to_owned(),
            #[cfg(target_os = "linux")]
            passphrase: std::fs::read_to_string("/proc/sys/kernel/random/uuid")
                .map(|s| s.trim().replace('-', "").chars().take(16).collect())
                .unwrap_or_default(),
            #[cfg(windows)]
            ssid: "ProxySpot-5G".to_string(),
            #[cfg(windows)]
            passphrase: "ProxySpot123!".to_string(),
            gateway_ip: Ipv4Addr::new(10, 88, 0, 1),
            subnet_mask: Ipv4Addr::new(255, 255, 255, 0),
            dhcp_pool_start: 10,
            dhcp_pool_end: 250,
            preferred_adapter: None,
        }
    }
}

impl HotspotConfig {
    /// Generates a standard Wi-Fi QR code payload (WPA/WPA2).
    pub fn wifi_qr_payload(&self) -> String {
        let escape = |s: &str| {
            s.replace('\\', "\\\\")
                .replace(';', "\\;")
                .replace(',', "\\,")
                .replace(':', "\\:")
        };
        format!(
            "WIFI:T:WPA;S:{};P:{};;",
            escape(&self.ssid),
            escape(&self.passphrase)
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShareMode {
    /// Share PC internet + transparently tunnel all hotspot traffic through the upstream proxy.
    Proxy,
    /// Share PC internet directly like a normal Wi-Fi hotspot (no proxy required).
    Direct,
}

impl Default for ShareMode {
    fn default() -> Self {
        ShareMode::Proxy
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoutingConfig {
    #[serde(default)]
    pub share_mode: ShareMode,
    pub kill_switch: bool,
    pub block_quic_udp_443: bool,
    pub enable_fake_ip_dns: bool,
    pub auto_hook_system_proxy: bool,
    pub tun_adapter_name: String,
    pub tun_ip: Ipv4Addr,
    pub fake_ip_base: Ipv4Addr,
}

impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            share_mode: ShareMode::Proxy,
            kill_switch: true,
            block_quic_udp_443: true,
            enable_fake_ip_dns: true,
            auto_hook_system_proxy: true,
            tun_adapter_name: "ProxySpotTUN".to_string(),
            tun_ip: Ipv4Addr::new(10, 88, 1, 1),
            fake_ip_base: Ipv4Addr::new(198, 18, 0, 1),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub hotspot: HotspotConfig,
    pub routing: RoutingConfig,
    pub profiles: Vec<ProxyProfile>,
    pub active_profile_id: Option<String>,
    #[serde(default)]
    pub auto_start_hotspot: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        let default_socks = ProxyProfile {
            id: "local-socks5".to_string(),
            name: "Local SOCKS5 (127.0.0.1:10808)".to_string(),
            protocol: ProxyProtocol::Socks5,
            host: "127.0.0.1".to_string(),
            port: 10808,
            username: None,
            password: None,
        };
        let default_http = ProxyProfile {
            id: "local-http".to_string(),
            name: "Local HTTP Proxy (127.0.0.1:7890)".to_string(),
            protocol: ProxyProtocol::Http,
            host: "127.0.0.1".to_string(),
            port: 7890,
            username: None,
            password: None,
        };
        Self {
            hotspot: HotspotConfig::default(),
            routing: RoutingConfig::default(),
            profiles: vec![default_socks, default_http],
            active_profile_id: Some("local-socks5".to_string()),
            auto_start_hotspot: false,
        }
    }
}

impl AppConfig {
    pub fn resolved_proxy(&self) -> Option<ProxyProfile> {
        if self.routing.auto_hook_system_proxy {
            if let Some(profile) = crate::detect_system_proxy() {
                return Some(profile);
            }
        }
        self.active_profile().cloned()
    }

    pub fn active_profile(&self) -> Option<&ProxyProfile> {
        let id = self.active_profile_id.as_deref()?;
        self.profiles.iter().find(|p| p.id == id)
    }

    pub fn config_path() -> PathBuf {
        #[cfg(target_os = "linux")]
        if let Some(dir) = std::env::var_os("STATE_DIRECTORY") {
            return PathBuf::from(dir).join("config.json");
        }
        if let Some(dirs) = ProjectDirs::from("com", "ProxySpot", "ProxySpot") {
            dirs.config_dir().join("config.json")
        } else {
            PathBuf::from("proxyspot-config.json")
        }
    }

    pub fn load_or_default() -> Self {
        let path = Self::config_path();
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(cfg) = serde_json::from_str::<Self>(&raw) {
                return cfg;
            }
        }
        Self::default()
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)?;
        #[cfg(target_os = "linux")]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let temp = path.with_extension("tmp");
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .mode(0o600)
                .open(&temp)?;
            file.write_all(json.as_bytes())?;
            std::fs::rename(temp, path)?;
        }
        #[cfg(windows)]
        std::fs::write(path, json)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wifi_qr_escapes_special_chars() {
        let cfg = HotspotConfig {
            ssid: "My:Spot;1".into(),
            passphrase: "Pass,word\\!".into(),
            ..Default::default()
        };
        assert_eq!(
            cfg.wifi_qr_payload(),
            "WIFI:T:WPA;S:My\\:Spot\\;1;P:Pass\\,word\\\\!;;"
        );
    }
}
