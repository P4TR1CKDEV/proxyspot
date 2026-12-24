use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RoutingPolicy {
    /// Route all client traffic through the active upstream proxy.
    Proxy,
    /// Bypass the upstream proxy and send traffic directly out the host network.
    Direct,
    /// Drop all packets from this client.
    Block,
}

impl Default for RoutingPolicy {
    fn default() -> Self {
        RoutingPolicy::Proxy
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub ip: Ipv4Addr,
    pub mac: String,
    pub hostname: String,
    pub policy: RoutingPolicy,
    /// Rates are measured from the client's perspective (download, upload).
    #[serde(default)]
    pub traffic_available: bool,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_bps: u64,
    pub tx_bps: u64,
    pub connected_since_epoch_secs: u64,
}

impl DeviceInfo {
    pub fn format_mac(mac: [u8; 6]) -> String {
        format!(
            "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
            mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
        )
    }

    pub fn format_rate(bps: u64) -> String {
        const KB: f64 = 1024.0;
        const MB: f64 = 1024.0 * 1024.0;
        let v = bps as f64;
        if v >= MB {
            format!("{:.1} MB/s", v / MB)
        } else if v >= KB {
            format!("{:.1} KB/s", v / KB)
        } else {
            format!("{} B/s", bps)
        }
    }
}
