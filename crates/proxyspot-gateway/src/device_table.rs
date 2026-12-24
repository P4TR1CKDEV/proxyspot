use parking_lot::RwLock;
use proxyspot_core::{DeviceInfo, RoutingPolicy};
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[derive(Default)]
struct Inner {
    interface_meter: bool,
    last_tick: Option<Instant>,
    rx: u64,
    tx: u64,
    by_ip: HashMap<Ipv4Addr, DeviceEntry>,
    mac_to_ip: HashMap<[u8; 6], Ipv4Addr>,
}

struct DeviceEntry {
    info: DeviceInfo,
    prev_rx: u64,
    prev_tx: u64,
    station: Option<(u64, u64, Instant)>,
}

#[derive(Clone, Default)]
pub struct DeviceTable {
    inner: Arc<RwLock<Inner>>,
}

impl DeviceTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_or_update_lease(&self, mac: [u8; 6], ip: Ipv4Addr, hostname: Option<String>) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let mut inner = self.inner.write();
        let interface_meter = inner.interface_meter;
        if let Some(old) = inner.mac_to_ip.insert(mac, ip) {
            if old != ip {
                inner.by_ip.remove(&old);
            }
        }
        if inner
            .by_ip
            .get(&ip)
            .is_some_and(|e| e.info.mac != DeviceInfo::format_mac(mac))
        {
            inner.by_ip.remove(&ip);
            inner
                .mac_to_ip
                .retain(|key, value| *value != ip || *key == mac);
        }

        let entry = inner.by_ip.entry(ip).or_insert_with(|| DeviceEntry {
            info: DeviceInfo {
                ip,
                mac: DeviceInfo::format_mac(mac),
                hostname: hostname
                    .clone()
                    .unwrap_or_else(|| format!("Device-{}", ip.octets()[3])),
                policy: RoutingPolicy::Proxy,
                traffic_available: interface_meter,
                rx_bytes: 0,
                tx_bytes: 0,
                rx_bps: 0,
                tx_bps: 0,
                connected_since_epoch_secs: now,
            },
            prev_rx: 0,
            prev_tx: 0,
            station: None,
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
        let interface_meter = inner.interface_meter;
        let peers: HashMap<_, _> = active.iter().map(|(mac, ip, _)| (*ip, *mac)).collect();
        inner.by_ip.retain(|ip, entry| {
            peers
                .get(ip)
                .is_some_and(|mac| DeviceInfo::format_mac(*mac) == entry.info.mac)
        });
        inner.mac_to_ip.clear();

        for (mac, ip, hostname) in active {
            inner.mac_to_ip.insert(*mac, *ip);
            let entry = inner.by_ip.entry(*ip).or_insert_with(|| DeviceEntry {
                info: DeviceInfo {
                    ip: *ip,
                    mac: DeviceInfo::format_mac(*mac),
                    hostname: hostname.clone(),
                    policy: RoutingPolicy::Proxy,
                    traffic_available: interface_meter,
                    rx_bytes: 0,
                    tx_bytes: 0,
                    rx_bps: 0,
                    tx_bps: 0,
                    connected_since_epoch_secs: now,
                },
                prev_rx: 0,
                prev_tx: 0,
                station: None,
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
        // Never add proxy payload bytes to link-level counters.
        if inner.interface_meter || inner.by_ip.get(&ip).is_some_and(|e| e.station.is_some()) {
            return;
        }
        inner.rx = inner.rx.saturating_add(rx_delta);
        inner.tx = inner.tx.saturating_add(tx_delta);
        if let Some(entry) = inner.by_ip.get_mut(&ip) {
            entry.info.traffic_available = true;
            entry.info.rx_bytes = entry.info.rx_bytes.saturating_add(rx_delta);
            entry.info.tx_bytes = entry.info.tx_bytes.saturating_add(tx_delta);
        }
    }

    pub fn set_interface_meter(&self, active: bool) {
        let mut inner = self.inner.write();
        inner.interface_meter = active;
        for entry in inner.by_ip.values_mut() {
            entry.info.traffic_available = active;
        }
    }

    /// The hotspot sees the client's original IPv4 address before NAT.
    pub fn record_ipv4(&self, packet: &[u8]) {
        if packet.len() < 20 || packet[0] >> 4 != 4 {
            return;
        }
        let header = usize::from(packet[0] & 15) * 4;
        let len = usize::from(u16::from_be_bytes([packet[2], packet[3]]));
        if header < 20 || len < header || len > packet.len() {
            return;
        }
        let src = Ipv4Addr::new(packet[12], packet[13], packet[14], packet[15]);
        let dst = Ipv4Addr::new(packet[16], packet[17], packet[18], packet[19]);
        let mut inner = self.inner.write();
        if !inner.interface_meter {
            return;
        }
        if let Some(e) = inner.by_ip.get_mut(&src) {
            e.info.tx_bytes = e.info.tx_bytes.saturating_add(len as u64);
            inner.tx = inner.tx.saturating_add(len as u64);
        }
        if let Some(e) = inner.by_ip.get_mut(&dst) {
            e.info.rx_bytes = e.info.rx_bytes.saturating_add(len as u64);
            inner.rx = inner.rx.saturating_add(len as u64);
        }
    }

    /// Linux station counters are cumulative. The first reading is a baseline,
    /// so data from before the session is never reported as a speed spike.
    pub fn station_sample(&self, ip: Ipv4Addr, down: u64, up: u64, now: Instant) {
        let mut inner = self.inner.write();
        let Some(entry) = inner.by_ip.get_mut(&ip) else {
            return;
        };
        entry.info.traffic_available = true;
        let Some((old_down, old_up, at)) = entry.station.replace((down, up, now)) else {
            return;
        };
        let elapsed = now.saturating_duration_since(at).as_secs_f64();
        let rx = down.saturating_sub(old_down);
        let tx = up.saturating_sub(old_up);
        entry.info.rx_bps = rate(rx, elapsed);
        entry.info.tx_bps = rate(tx, elapsed);
        entry.info.rx_bytes = entry.info.rx_bytes.saturating_add(rx);
        entry.info.tx_bytes = entry.info.tx_bytes.saturating_add(tx);
        inner.rx = inner.rx.saturating_add(rx);
        inner.tx = inner.tx.saturating_add(tx);
    }

    pub fn tick_rates(&self) {
        self.tick_at(Instant::now());
    }

    fn tick_at(&self, now: Instant) {
        let mut inner = self.inner.write();
        let Some(previous) = inner.last_tick.replace(now) else {
            return;
        };
        let elapsed = now.saturating_duration_since(previous).as_secs_f64();
        for entry in inner.by_ip.values_mut() {
            if let Some((_, _, at)) = entry.station {
                if now.saturating_duration_since(at).as_secs_f64() > 3.0 {
                    entry.info.traffic_available = false;
                    entry.info.rx_bps = 0;
                    entry.info.tx_bps = 0;
                    entry.station = None;
                    entry.prev_rx = entry.info.rx_bytes;
                    entry.prev_tx = entry.info.tx_bytes;
                }
                continue;
            }
            entry.info.rx_bps = rate(entry.info.rx_bytes.saturating_sub(entry.prev_rx), elapsed);
            entry.info.tx_bps = rate(entry.info.tx_bytes.saturating_sub(entry.prev_tx), elapsed);
            entry.prev_rx = entry.info.rx_bytes;
            entry.prev_tx = entry.info.tx_bytes;
        }
    }

    pub fn clear(&self) {
        *self.inner.write() = Inner {
            last_tick: Some(Instant::now()),
            ..Inner::default()
        };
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

fn rate(bytes: u64, seconds: f64) -> u64 {
    if seconds > 0.0 {
        (bytes as f64 / seconds).round() as u64
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const PC: Ipv4Addr = Ipv4Addr::new(192, 168, 137, 2);
    const PHONE: Ipv4Addr = Ipv4Addr::new(192, 168, 137, 3);
    const INTERNET: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 7);

    fn packet(source: Ipv4Addr, destination: Ipv4Addr, len: u16) -> Vec<u8> {
        let mut data = vec![0; len as usize];
        data[0] = 0x45;
        data[2..4].copy_from_slice(&len.to_be_bytes());
        data[12..16].copy_from_slice(&source.octets());
        data[16..20].copy_from_slice(&destination.octets());
        data
    }

    #[test]
    fn independent_rates_and_totals_survive_polling_and_decay_when_idle() {
        let t = Instant::now();
        let table = DeviceTable::new();
        table.set_interface_meter(true);
        let clients = [([1; 6], PC, "PC".into()), ([2; 6], PHONE, "Phone".into())];
        table.sync_active_clients(&clients);
        table.tick_at(t);
        table.record_ipv4(&packet(INTERNET, PC, 1400));
        table.record_ipv4(&packet(PC, INTERNET, 100));
        table.record_ipv4(&packet(PHONE, INTERNET, 900));
        table.record_ipv4(&packet(INTERNET, PHONE, 400));
        table.record_ipv4(&packet(INTERNET, PC, 400)[..25]);
        table.record_traffic(PC, 1400, 100);
        table.record_traffic(Ipv4Addr::new(10, 88, 1, 1), 400, 900);
        table.sync_active_clients(&clients);
        table.tick_at(t + Duration::from_secs(2));
        let peers = table.snapshot();
        assert_eq!((peers[0].rx_bps, peers[0].tx_bps), (700, 50));
        assert_eq!((peers[1].rx_bps, peers[1].tx_bps), (200, 450));
        assert_eq!(table.totals(), (1800, 1000));
        table.tick_at(t + Duration::from_secs(3));
        assert!(table
            .snapshot()
            .iter()
            .all(|d| d.rx_bps == 0 && d.tx_bps == 0));
        assert_eq!(table.snapshot()[0].rx_bytes, 1400);
    }

    #[test]
    fn station_counter_reset_and_ip_reuse_never_mix_clients() {
        let table = DeviceTable::new();
        let t = Instant::now();
        table.register_or_update_lease([1; 6], PC, None);
        table.station_sample(PC, 10000, 5000, t);
        assert_eq!(table.totals(), (0, 0));
        table.record_traffic(PC, 500, 700);
        table.station_sample(PC, 10600, 5200, t + Duration::from_millis(500));
        let d = table.snapshot().remove(0);
        assert_eq!((d.rx_bps, d.tx_bps), (1200, 400));
        table.station_sample(PC, 0, 0, t + Duration::from_secs(1));
        assert_eq!(table.totals(), (600, 200));
        table.set_policy(PC, RoutingPolicy::Block);
        table.sync_active_clients(&[([2; 6], PC, "New".into())]);
        let d = table.snapshot().remove(0);
        assert_eq!((d.rx_bytes, d.tx_bytes), (0, 0));
        assert_eq!(d.policy, RoutingPolicy::Proxy);
        assert!(table.lookup_ip_for_mac(&[1; 6]).is_none());
    }

    #[test]
    fn proxy_fallback_and_interface_cleanup() {
        let table = DeviceTable::new();
        table.register_or_update_lease([1; 6], PC, None);
        table.set_interface_meter(true);
        table.record_ipv4(&packet(INTERNET, PC, 500));
        table.set_interface_meter(false);
        table.record_traffic(PC, 60, 80);
        assert_eq!(table.totals(), (560, 80));
        table.clear();
        assert_eq!(table.totals(), (0, 0));
        assert!(table.snapshot().is_empty());
    }
}
