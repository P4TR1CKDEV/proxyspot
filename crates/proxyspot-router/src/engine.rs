use anyhow::Result;
use parking_lot::RwLock;
use proxyspot_core::{ProxyProfile, RoutingConfig, RoutingPolicy};
use proxyspot_gateway::{DeviceTable, DnsServer, FakeIpPool};
use smoltcp::iface::{Config as IfaceConfig, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp::{self, State as TcpState};
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr, IpEndpoint, Ipv4Address};
use std::collections::{HashMap, VecDeque};
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info};

use crate::proxy_client::{connect_direct, connect_tcp, probe_proxy, TargetAddr};
use crate::wintun_iface::WintunBridge;

/// Virtual IP-layer device feeding `smoltcp` from/to Wintun packet queues.
struct VirtualTunDevice {
    rx_queue: VecDeque<Vec<u8>>,
    tx_queue: VecDeque<Vec<u8>>,
    mtu: usize,
}

impl VirtualTunDevice {
    fn new(mtu: usize) -> Self {
        Self {
            rx_queue: VecDeque::with_capacity(256),
            tx_queue: VecDeque::with_capacity(256),
            mtu,
        }
    }
}

struct VecRxToken(Vec<u8>);
impl RxToken for VecRxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.0)
    }
}

struct VecTxToken<'a>(&'a mut VecDeque<Vec<u8>>);
impl<'a> TxToken for VecTxToken<'a> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buf = vec![0u8; len];
        let res = f(&mut buf);
        self.0.push_back(buf);
        res
    }
}

impl Device for VirtualTunDevice {
    type RxToken<'a> = VecRxToken where Self: 'a;
    type TxToken<'a> = VecTxToken<'a> where Self: 'a;

    fn receive(&mut self, _timestamp: SmolInstant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let pkt = self.rx_queue.pop_front()?;
        Some((VecRxToken(pkt), VecTxToken(&mut self.tx_queue)))
    }

    fn transmit(&mut self, _timestamp: SmolInstant) -> Option<Self::TxToken<'_>> {
        Some(VecTxToken(&mut self.tx_queue))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        caps.max_transmission_unit = self.mtu;
        caps
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct TcpFlowKey {
    src_ip: Ipv4Addr,
    src_port: u16,
    dst_ip: Ipv4Addr,
    dst_port: u16,
}

struct ActiveTcpFlow {
    handle: SocketHandle,
    client_ip: Ipv4Addr,
    to_upstream: mpsc::Sender<Vec<u8>>,
    from_upstream: mpsc::Receiver<Vec<u8>>,
    pending_write: Vec<u8>,
}

/// Layer 3 Transparent Proxy Engine:
/// Reads raw IPv4 packets from Wintun, answers UDP/53 DNS queries directly in-TUN
/// with FakeIPs (`198.18.0.0/15`), enforces per-device Proxy/Direct/Block policy,
/// enforces the Proxy Kill Switch & QUIC UDP/443 block, and terminates TCP flows via
/// `smoltcp` (`any_ip = true`) into the upstream SOCKS5/HTTP CONNECT proxy.
pub struct TransparentProxyEngine {
    routing_cfg: Arc<RwLock<RoutingConfig>>,
    active_proxy: Arc<RwLock<Option<ProxyProfile>>>,
    devices: DeviceTable,
    fake_ip_pool: FakeIpPool,
    proxy_reachable: Arc<AtomicBool>,
}

impl TransparentProxyEngine {
    pub fn new(
        routing_cfg: Arc<RwLock<RoutingConfig>>,
        active_proxy: Arc<RwLock<Option<ProxyProfile>>>,
        devices: DeviceTable,
        fake_ip_pool: FakeIpPool,
        proxy_reachable: Arc<AtomicBool>,
    ) -> Self {
        Self {
            routing_cfg,
            active_proxy,
            devices,
            fake_ip_pool,
            proxy_reachable,
        }
    }

    pub async fn run(self, mut shutdown: watch::Receiver<bool>) -> Result<()> {
        let cfg_snapshot = self.routing_cfg.read().clone();

        // Resolve proxy host IP so WintunBridge can pin a /32 bypass route on the physical NIC.
        let initial_profile = self.active_proxy.read().clone();
        let proxy_host_ip = initial_profile
            .as_ref()
            .and_then(|p| p.host.parse::<Ipv4Addr>().ok());

        // Immediate reachability check before starting packet loop so Kill Switch doesn't drop initial packets.
        if let Some(ref prof) = initial_profile {
            let ok = probe_proxy(prof).await;
            self.proxy_reachable.store(ok, Ordering::Relaxed);
            info!("Initial upstream proxy probe ({}): reachable={}", prof.addr(), ok);
        }

        let mut bridge = WintunBridge::start(&cfg_snapshot, proxy_host_ip, shutdown.clone())?;

        // Spawn Kill Switch upstream proxy health monitor.
        let proxy_ref = Arc::clone(&self.active_proxy);
        let reachable_ref = Arc::clone(&self.proxy_reachable);
        let mut monitor_shutdown = shutdown.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = monitor_shutdown.changed() => {
                        if *monitor_shutdown.borrow() { break; }
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_secs(3)) => {}
                }
                let maybe_profile = proxy_ref.read().clone();
                if let Some(profile) = maybe_profile {
                    let ok = probe_proxy(&profile).await;
                    reachable_ref.store(ok, Ordering::Relaxed);
                } else {
                    reachable_ref.store(false, Ordering::Relaxed);
                }
            }
        });

        // In-TUN FakeIP DNS responder (handles all UDP/53 queries entering ProxySpotTUN)
        let in_tun_dns = DnsServer::new(
            Ipv4Addr::new(198, 18, 0, 2),
            self.fake_ip_pool.clone(),
            true,
        );

        let mut device = VirtualTunDevice::new(1500);
        let mut iface_cfg = IfaceConfig::new(HardwareAddress::Ip);
        iface_cfg.random_seed = 0x5052_4F58_5953_504F;
        let mut iface = Interface::new(iface_cfg, &mut device, SmolInstant::now());
        iface.set_any_ip(true);

        // Use a distinct dummy IP (.2) inside smoltcp so packets NAT'd by Windows ICS from
        // hotspot clients onto Windows' Wintun IP (.1) are never mistaken for self-originated.
        let tun_octets = cfg_snapshot.tun_ip.octets();
        let stack_last = if tun_octets[3] == 2 { 3 } else { 2 };
        iface.update_ip_addrs(|addrs| {
            let _ = addrs.push(IpCidr::new(
                IpAddress::Ipv4(Ipv4Address::new(
                    tun_octets[0],
                    tun_octets[1],
                    tun_octets[2],
                    stack_last,
                )),
                24,
            ));
        });

        let mut sockets = SocketSet::new(vec![]);
        let mut flows: HashMap<TcpFlowKey, ActiveTcpFlow> = HashMap::new();
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(5));

        info!("TransparentProxyEngine (Wintun + smoltcp any_ip + In-TUN FakeIP DNS) started");

        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        info!("TransparentProxyEngine stopping");
                        break;
                    }
                }
                maybe_pkt = bridge.rx_from_tun.recv() => {
                    let Some(pkt) = maybe_pkt else { break; };
                    self.ingest_packet(pkt, &in_tun_dns, &mut device, &mut sockets, &mut flows);
                }
                _ = tick.tick() => {}
            }

            // Drain any additional queued packets without blocking.
            while let Ok(pkt) = bridge.rx_from_tun.try_recv() {
                self.ingest_packet(pkt, &in_tun_dns, &mut device, &mut sockets, &mut flows);
            }

            // Poll smoltcp interface
            let now = SmolInstant::now();
            iface.poll(now, &mut device, &mut sockets);

            // Pump data between smoltcp TCP sockets and async upstream proxy tasks
            let mut closed_keys = Vec::new();
            for (key, flow) in flows.iter_mut() {
                let sock = sockets.get_mut::<tcp::Socket>(flow.handle);

                // Client -> Upstream
                if sock.can_recv() {
                    let mut chunk = vec![0u8; 8192];
                    if let Ok(n) = sock.recv_slice(&mut chunk) {
                        if n > 0 {
                            chunk.truncate(n);
                            self.devices.record_traffic(flow.client_ip, 0, n as u64);
                            if flow.to_upstream.try_send(chunk).is_err() {
                                sock.close();
                            }
                        }
                    }
                }

                // Upstream -> Client
                if !flow.pending_write.is_empty() && sock.can_send() {
                    if let Ok(sent) = sock.send_slice(&flow.pending_write) {
                        self.devices.record_traffic(flow.client_ip, sent as u64, 0);
                        flow.pending_write.drain(..sent);
                    }
                }
                while flow.pending_write.is_empty() && sock.can_send() {
                    match flow.from_upstream.try_recv() {
                        Ok(data) => {
                            if let Ok(sent) = sock.send_slice(&data) {
                                self.devices.record_traffic(flow.client_ip, sent as u64, 0);
                                if sent < data.len() {
                                    flow.pending_write.extend_from_slice(&data[sent..]);
                                }
                            }
                        }
                        Err(mpsc::error::TryRecvError::Empty) => break,
                        Err(mpsc::error::TryRecvError::Disconnected) => {
                            sock.close();
                            break;
                        }
                    }
                }

                if matches!(sock.state(), TcpState::Closed | TcpState::TimeWait) {
                    closed_keys.push(*key);
                }
            }

            for key in closed_keys {
                if let Some(flow) = flows.remove(&key) {
                    sockets.remove(flow.handle);
                }
            }

            // Flush outbound packets (both smoltcp TCP replies and in-TUN FakeIP DNS replies) back into Wintun
            iface.poll(SmolInstant::now(), &mut device, &mut sockets);
            while let Some(tx_pkt) = device.tx_queue.pop_front() {
                let _ = bridge.tx_to_tun.try_send(tx_pkt);
            }
        }

        Ok(())
    }

    fn ingest_packet(
        &self,
        pkt: Vec<u8>,
        in_tun_dns: &DnsServer,
        device: &mut VirtualTunDevice,
        sockets: &mut SocketSet<'static>,
        flows: &mut HashMap<TcpFlowKey, ActiveTcpFlow>,
    ) {
        // Basic IPv4 header validation
        if pkt.len() < 20 || (pkt[0] >> 4) != 4 {
            return;
        }
        let ihl = ((pkt[0] & 0x0F) as usize) * 4;
        if pkt.len() < ihl {
            return;
        }
        let proto = pkt[9];
        let src_ip = Ipv4Addr::new(pkt[12], pkt[13], pkt[14], pkt[15]);
        let dst_ip = Ipv4Addr::new(pkt[16], pkt[17], pkt[18], pkt[19]);

        // 1. Enforce per-device routing policy
        let policy = self.devices.get_policy(src_ip);
        if policy == RoutingPolicy::Block {
            return;
        }

        // 2. Intercept UDP/53 DNS queries directly in-TUN and reply with FakeIP (198.18.x.x)!
        //    Works even when the upstream network blocks all raw UDP/DNS traffic!
        if proto == 17 && pkt.len() >= ihl + 8 {
            let src_port = u16::from_be_bytes([pkt[ihl], pkt[ihl + 1]]);
            let dst_port = u16::from_be_bytes([pkt[ihl + 2], pkt[ihl + 3]]);

            if dst_port == 53 {
                let dns_payload = &pkt[ihl + 8..];
                if let Some(dns_reply) = in_tun_dns.handle_query(dns_payload) {
                    let reply_pkt = build_ipv4_udp_reply(
                        dst_ip,
                        dst_port,
                        src_ip,
                        src_port,
                        &dns_reply,
                    );
                    device.tx_queue.push_back(reply_pkt);
                }
                return;
            }

            // Smart QUIC (UDP/443) drop so browsers/apps gracefully fall back to TCP
            let routing_cfg = self.routing_cfg.read().clone();
            if dst_port == 443 && routing_cfg.block_quic_udp_443 {
                debug!("Dropping QUIC UDP/443 packet from {} -> {}", src_ip, dst_ip);
                return;
            }
            return;
        }

        // 3. Enforce Proxy Kill Switch for TCP
        let routing_cfg = self.routing_cfg.read().clone();
        if policy == RoutingPolicy::Proxy
            && routing_cfg.kill_switch
            && !self.proxy_reachable.load(Ordering::Relaxed)
        {
            return;
        }

        // 4. Intercept new TCP SYN flows
        if proto == 6 && pkt.len() >= ihl + 20 {
            let src_port = u16::from_be_bytes([pkt[ihl], pkt[ihl + 1]]);
            let dst_port = u16::from_be_bytes([pkt[ihl + 2], pkt[ihl + 3]]);
            let tcp_flags = pkt[ihl + 13];
            let is_syn = (tcp_flags & 0x02) != 0 && (tcp_flags & 0x10) == 0;

            let key = TcpFlowKey {
                src_ip,
                src_port,
                dst_ip,
                dst_port,
            };

            if is_syn && !flows.contains_key(&key) {
                let target = match self.fake_ip_pool.lookup_domain(dst_ip) {
                    Some(domain) => TargetAddr::Domain(domain, dst_port),
                    None => TargetAddr::Ipv4(dst_ip, dst_port),
                };

                let rx_buf = tcp::SocketBuffer::new(vec![0u8; 32 * 1024]);
                let tx_buf = tcp::SocketBuffer::new(vec![0u8; 32 * 1024]);
                let mut sock = tcp::Socket::new(rx_buf, tx_buf);
                let listen_ep = IpEndpoint::new(IpAddress::Ipv4(dst_ip), dst_port);
                if sock.listen(listen_ep).is_err() {
                    return;
                }
                let handle = sockets.add(sock);

                let (to_up_tx, mut to_up_rx) = mpsc::channel::<Vec<u8>>(64);
                let (from_up_tx, from_up_rx) = mpsc::channel::<Vec<u8>>(64);

                let proxy_profile = self.active_proxy.read().clone();
                tokio::spawn(async move {
                    let conn = match policy {
                        RoutingPolicy::Direct => connect_direct(&target).await,
                        RoutingPolicy::Proxy => match proxy_profile {
                            Some(ref prof) => connect_tcp(prof, &target).await,
                            None => return,
                        },
                        RoutingPolicy::Block => return,
                    };

                    let Ok(stream) = conn else {
                        debug!("Upstream dial to {:?} failed", target);
                        return;
                    };

                    let (mut rd, mut wr) = stream.into_split();

                    let upload = tokio::spawn(async move {
                        while let Some(data) = to_up_rx.recv().await {
                            if wr.write_all(&data).await.is_err() {
                                break;
                            }
                        }
                    });

                    let mut buf = vec![0u8; 8192];
                    loop {
                        match rd.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if from_up_tx.send(buf[..n].to_vec()).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }

                    upload.abort();
                });

                flows.insert(
                    key,
                    ActiveTcpFlow {
                        handle,
                        client_ip: src_ip,
                        to_upstream: to_up_tx,
                        from_upstream: from_up_rx,
                        pending_write: Vec::new(),
                    },
                );
            }

            device.rx_queue.push_back(pkt);
        }
    }
}

/// Builds a valid IPv4 + UDP packet (with exact IPv4 header checksum) for in-TUN DNS replies.
fn build_ipv4_udp_reply(
    src_ip: Ipv4Addr,
    src_port: u16,
    dst_ip: Ipv4Addr,
    dst_port: u16,
    payload: &[u8],
) -> Vec<u8> {
    let udp_len = (8 + payload.len()) as u16;
    let total_len = (20 + udp_len as usize) as u16;
    let mut pkt = vec![0u8; total_len as usize];

    // IPv4 Header (20 bytes)
    pkt[0] = 0x45; // Version 4, IHL 5
    pkt[1] = 0x00;
    pkt[2..4].copy_from_slice(&total_len.to_be_bytes());
    pkt[4..6].copy_from_slice(&[0x12, 0x34]); // ID
    pkt[6..8].copy_from_slice(&[0x40, 0x00]); // Don't Fragment
    pkt[8] = 64; // TTL
    pkt[9] = 17; // UDP
    pkt[10..12].copy_from_slice(&[0x00, 0x00]); // Checksum placeholder
    pkt[12..16].copy_from_slice(&src_ip.octets());
    pkt[16..20].copy_from_slice(&dst_ip.octets());

    let csum = ipv4_checksum(&pkt[..20]);
    pkt[10..12].copy_from_slice(&csum.to_be_bytes());

    // UDP Header (8 bytes)
    pkt[20..22].copy_from_slice(&src_port.to_be_bytes());
    pkt[22..24].copy_from_slice(&dst_port.to_be_bytes());
    pkt[24..26].copy_from_slice(&udp_len.to_be_bytes());
    pkt[26..28].copy_from_slice(&[0x00, 0x00]); // UDP checksum optional for IPv4

    pkt[28..].copy_from_slice(payload);
    pkt
}

fn ipv4_checksum(header: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut i = 0;
    while i + 1 < header.len() {
        sum += u16::from_be_bytes([header[i], header[i + 1]]) as u32;
        i += 2;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_ipv4_udp_dns_reply_with_checksum() {
        let pkt = build_ipv4_udp_reply(
            Ipv4Addr::new(198, 18, 0, 2),
            53,
            Ipv4Addr::new(10, 88, 1, 1),
            54321,
            b"hello",
        );
        assert_eq!(pkt.len(), 33);
        assert_eq!(pkt[0], 0x45);
        assert_eq!(pkt[9], 17);
        // Verify checksum validates to 0
        assert_eq!(ipv4_checksum(&pkt[..20]), 0);
        assert_eq!(&pkt[28..], b"hello");
    }
}
