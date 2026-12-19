use parking_lot::RwLock;
use proxyspot_core::{DeviceInfo, RoutingPolicy};
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Default)]
struct Inner {
    rx: u64,
    tx: u64,
    by_ip: HashMap<Ipv4Addr, DeviceEntry>,
    mac_to_ip: HashMap<[u8; 6], Ipv4Addr>,
}

struct DeviceEntry {
    info: DeviceInfo,
    prev_rx: u64,
    prev_tx: u64,
}

#[derive(Clone, Default)]
pub struct DeviceTable {
    inner: Arc<RwLock<Inner>>,
}

impl DeviceTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_or_update_lease(
        &self,
        mac: [u8; 6],
        ip: Ipv4Addr,
        hostname: Option<String>,
    ) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let mut inner = self.inner.write();
        inner.mac_to_ip.insert(mac, ip);

        let entry = inner.by_ip.entry(ip).or_insert_with(|| DeviceEntry {
            info: DeviceInfo {
                ip,
                mac: DeviceInfo::format_mac(mac),
                hostname: hostname
                    .clone()
                    .unwrap_or_else(|| format!("Device-{}", ip.octets()[3])),
                policy: RoutingPolicy::Proxy,
                rx_bytes: 0,
                tx_bytes: 0,
                rx_bps: 0,
                tx_bps: 0,
                connected_since_epoch_secs: now,
            },
            prev_rx: 0,
            prev_tx: 0,
        });

        entry.info.mac = DeviceInfo::format_mac(mac);
        if let Some(name) = hostname {
            if !name.trim().is_empty() {
                entry.info.hostname = name;
            }
        }
    }

    pub fn lookup_ip_for_mac(&self, mac: &[u8; 6]) -> Option<Ipv4Addr> {
        self.inner.read().mac_to_ip.get(mac).copied()
    }

    pub fn is_ip_leased(&self, ip: Ipv4Addr) -> bool {
        self.inner.read().by_ip.contains_key(&ip)
    }

    pub fn release_mac(&self, mac: &[u8; 6]) {
        let mut inner = self.inner.write();
        if let Some(ip) = inner.mac_to_ip.remove(mac) {
            inner.by_ip.remove(&ip);
        }
    }

    /// Synchronizes the live device table with Windows `GetTetheringClients()`,
    /// preserving per-device routing policies and traffic counters for connected devices
    /// while removing devices that have disconnected.
    pub fn sync_active_clients(&self, active: &[([u8; 6], Ipv4Addr, String)]) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let mut inner = self.inner.write();
        let active_ips: std::collections::HashSet<Ipv4Addr> =
            active.iter().map(|(_, ip, _)| *ip).collect();

        inner.by_ip.retain(|ip, _| active_ips.contains(ip));
        inner.mac_to_ip.retain(|_, ip| active_ips.contains(ip));

        for (mac, ip, hostname) in active {
            inner.mac_to_ip.insert(*mac, *ip);
            let entry = inner.by_ip.entry(*ip).or_insert_with(|| DeviceEntry {
                info: DeviceInfo {
                    ip: *ip,
                    mac: DeviceInfo::format_mac(*mac),
                    hostname: hostname.clone(),
                    policy: RoutingPolicy::Proxy,
                    rx_bytes: 0,
                    tx_bytes: 0,
                    rx_bps: 0,
                    tx_bps: 0,
                    connected_since_epoch_secs: now,
                },
                prev_rx: 0,
                prev_tx: 0,
            });
            entry.info.mac = DeviceInfo::format_mac(*mac);
            if !hostname.trim().is_empty() {
                entry.info.hostname = hostname.clone();
            }
        }
    }

    pub fn set_policy(&self, ip: Ipv4Addr, policy: RoutingPolicy) -> bool {
        let mut inner = self.inner.write();
        if let Some(entry) = inner.by_ip.get_mut(&ip) {
            entry.info.policy = policy;
            true
        } else {
            false
        }
    }

    pub fn get_policy(&self, ip: Ipv4Addr) -> RoutingPolicy {
        self.inner
            .read()
            .by_ip
            .get(&ip)
            .map(|e| e.info.policy)
            .unwrap_or(RoutingPolicy::Proxy)
    }

    pub fn record_traffic(&self, ip: Ipv4Addr, rx_delta: u64, tx_delta: u64) {
        let mut inner = self.inner.write();
        // Windows ICS may already have translated the source to the tunnel address.
        inner.rx = inner.rx.saturating_add(rx_delta);
        inner.tx = inner.tx.saturating_add(tx_delta);
        if let Some(entry) = inner.by_ip.get_mut(&ip) {
            entry.info.rx_bytes = entry.info.rx_bytes.saturating_add(rx_delta);
            entry.info.tx_bytes = entry.info.tx_bytes.saturating_add(tx_delta);
        }
    }

    /// Call every 1 second to refresh live per-device byte/sec rates.
    pub fn tick_rates(&self) {
        let mut inner = self.inner.write();
        for entry in inner.by_ip.values_mut() {
            entry.info.rx_bps = entry.info.rx_bytes.saturating_sub(entry.prev_rx);
            entry.info.tx_bps = entry.info.tx_bytes.saturating_sub(entry.prev_tx);
            entry.prev_rx = entry.info.rx_bytes;
            entry.prev_tx = entry.info.tx_bytes;
        }
    }

    pub fn clear(&self) {
        *self.inner.write() = Inner::default();
    }

    pub fn totals(&self) -> (u64, u64) {
        let inner = self.inner.read();
        (inner.rx, inner.tx)
    }

    pub fn snapshot(&self) -> Vec<DeviceInfo> {
        let mut list: Vec<DeviceInfo> = self
            .inner
            .read()
            .by_ip
            .values()
            .map(|e| e.info.clone())
            .collect();
        list.sort_by_key(|d| d.ip);
        list
    }
}
