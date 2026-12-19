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

use crate::proxy_client::{connect_direct, connect_tcp, probe_proxy, Socks5UdpSession, TargetAddr};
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
    type RxToken<'a>
        = VecRxToken
    where
        Self: 'a;
    type TxToken<'a>
        = VecTxToken<'a>
    where
        Self: 'a;

    fn receive(
        &mut self,
        _timestamp: SmolInstant,
    ) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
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
struct FlowKey {
    src_ip: Ipv4Addr,
    src_port: u16,
    dst_ip: Ipv4Addr,
    dst_port: u16,
}

fn tcp_interface(device: &mut VirtualTunDevice, tun_ip: Ipv4Addr) -> Interface {
    let mut iface = Interface::new(
        IfaceConfig::new(HardwareAddress::Ip),
        device,
        SmolInstant::now(),
    );
    let [a, b, c, d] = tun_ip.octets();
    let local = Ipv4Address::new(a, b, c, if d == 2 { 3 } else { 2 });
    iface.update_ip_addrs(|ips| ips.push(IpCidr::new(IpAddress::Ipv4(local), 24)).unwrap());
    // AnyIP accepts foreign destinations only if the route points at a local IP.
    iface.routes_mut().add_default_ipv4_route(local).unwrap();
    iface.set_any_ip(true);
    iface
}

type Datagram = (FlowKey, Vec<u8>);

async fn relay_udp(
    key: FlowKey,
    profile: ProxyProfile,
    target: TargetAddr,
    mut outgoing: mpsc::Receiver<Vec<u8>>,
    replies: mpsc::Sender<Datagram>,
    devices: DeviceTable,
) -> Result<()> {
    use tokio::time::{timeout, Duration};
    let mut session = timeout(
        Duration::from_secs(8),
        Socks5UdpSession::establish(&profile),
    )
    .await??;
    let mut buf = vec![0; 2048];
    loop {
        tokio::select! {
            data = outgoing.recv() => {
                let Some(data) = data else { break };
                let packet = Socks5UdpSession::encode_udp_packet(&target, &data);
                session.udp.send(&packet).await?;
                devices.record_traffic(key.src_ip,0,data.len() as u64);
            }
            result = session.receive(&mut buf) => {
                if let Some(data) = Socks5UdpSession::payload(&buf[..result?], &target) {
                    if data.len() <= 1472 && replies.send((key,data.to_vec())).await.is_err() { break; }
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(60)) => break,
        }
    }
    Ok(())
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
    udp: HashMap<FlowKey, mpsc::Sender<Vec<u8>>>,
    replies: mpsc::Sender<Datagram>,
    responses: mpsc::Receiver<Datagram>,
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
        let (replies, responses) = mpsc::channel(256);
        Self {
            udp: HashMap::new(),
            replies,
            responses,
            routing_cfg,
            active_proxy,
            devices,
            fake_ip_pool,
            proxy_reachable,
        }
    }

    pub async fn prepare(&self, shutdown: watch::Receiver<bool>) -> Result<WintunBridge> {
        let cfg = self.routing_cfg.read().clone();
        let mut profile = self
            .active_proxy
            .read()
            .clone()
            .ok_or_else(|| anyhow::anyhow!("Select an upstream proxy first"))?;
        let ip = tokio::net::lookup_host(profile.addr())
            .await?
            .find_map(|a| match a.ip() {
                std::net::IpAddr::V4(ip) => Some(ip),
                _ => None,
            })
            .ok_or_else(|| anyhow::anyhow!("Proxy needs an IPv4 address"))?;
        profile.host = ip.to_string();
        anyhow::ensure!(
            probe_proxy(&profile).await,
            "Cannot reach proxy {}. Check its address and port.",
            profile.addr()
        );
        *self.active_proxy.write() = Some(profile);
        let bridge = WintunBridge::start(&cfg, Some(ip), shutdown)?;
        self.proxy_reachable.store(true, Ordering::Relaxed);
        Ok(bridge)
    }

    pub async fn run(
        mut self,
        mut bridge: WintunBridge,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<()> {
        let cfg_snapshot = self.routing_cfg.read().clone();
        // Poll health alongside the packet loop so the monitor ends with this session.
        let proxy_ref = Arc::clone(&self.active_proxy);
        let reachable_ref = Arc::clone(&self.proxy_reachable);
        let mut monitor_shutdown = shutdown.clone();
        let monitor = async move {
            loop {
                tokio::select! {
                    _ = monitor_shutdown.changed() => break,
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
        };
        tokio::pin!(monitor);

        // In-TUN FakeIP DNS responder (handles all UDP/53 queries entering ProxySpotTUN)
        let in_tun_dns = DnsServer::new(
            Ipv4Addr::new(198, 18, 0, 2),
            self.fake_ip_pool.clone(),
            true,
        );

        let mut device = VirtualTunDevice::new(1500);
        let mut iface = tcp_interface(&mut device, cfg_snapshot.tun_ip);

        let mut sockets = SocketSet::new(vec![]);
        let mut flows: HashMap<FlowKey, ActiveTcpFlow> = HashMap::new();
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(5));

        info!("TransparentProxyEngine (Wintun + smoltcp any_ip + In-TUN FakeIP DNS) started");

        loop {
            tokio::select! {
                _ = &mut monitor => break,
                _ = shutdown.changed() => break,
                maybe_pkt = bridge.rx_from_tun.recv() => {
                    let Some(pkt) = maybe_pkt else { anyhow::bail!("Tunnel disconnected"); };
                    self.ingest_packet(pkt, &in_tun_dns, &mut device, &mut sockets, &mut flows);
                }
                _ = tick.tick() => {}
            }

            // Drain any additional queued packets without blocking.
            for _ in 0..128 {
                let Ok(pkt) = bridge.rx_from_tun.try_recv() else {
                    break;
                };
                self.ingest_packet(pkt, &in_tun_dns, &mut device, &mut sockets, &mut flows);
            }

            self.pump(&mut iface, &mut device, &mut sockets, &mut flows);
            // Flush outbound packets (both smoltcp TCP replies and in-TUN FakeIP DNS replies) back into Wintun
            iface.poll(SmolInstant::now(), &mut device, &mut sockets);
            while let Some(tx_pkt) = device.tx_queue.pop_front() {
                let _ = bridge.tx_to_tun.try_send(tx_pkt);
            }
        }

        Ok(())
    }

    fn pump(
        &mut self,
        iface: &mut Interface,
        device: &mut VirtualTunDevice,
        sockets: &mut SocketSet<'static>,
        flows: &mut HashMap<FlowKey, ActiveTcpFlow>,
    ) {
        for _ in 0..256 {
            let Ok((key, data)) = self.responses.try_recv() else {
                break;
            };
            if self.udp_allowed(key.src_ip, key.dst_port) {
                device.tx_queue.push_back(build_ipv4_udp_reply(
                    key.dst_ip,
                    key.dst_port,
                    key.src_ip,
                    key.src_port,
                    &data,
                ));
                self.devices
                    .record_traffic(key.src_ip, data.len() as u64, 0);
            }
        }
        // Poll smoltcp interface
        let now = SmolInstant::now();
        iface.poll(now, device, sockets);

        // Pump data between smoltcp TCP sockets and async upstream proxy tasks
        let mut closed_keys = Vec::new();
        for (key, flow) in flows.iter_mut() {
            let sock = sockets.get_mut::<tcp::Socket>(flow.handle);

            // Client -> Upstream
            if sock.can_recv() && (flow.to_upstream.capacity() > 0 || flow.to_upstream.is_closed())
            {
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
    }

    fn udp_allowed(&self, src: Ipv4Addr, port: u16) -> bool {
        let cfg = self.routing_cfg.read();
        self.devices.get_policy(src) == RoutingPolicy::Proxy
            && !(port == 443 && cfg.block_quic_udp_443)
            && (!cfg.kill_switch || self.proxy_reachable.load(Ordering::Relaxed))
    }

    fn ingest_packet(
        &mut self,
        pkt: Vec<u8>,
        in_tun_dns: &DnsServer,
        device: &mut VirtualTunDevice,
        sockets: &mut SocketSet<'static>,
        flows: &mut HashMap<FlowKey, ActiveTcpFlow>,
    ) {
        // Basic IPv4 header validation
        if pkt.len() < 20 || (pkt[0] >> 4) != 4 {
            return;
        }
        let ihl = ((pkt[0] & 0x0F) as usize) * 4;
        if ihl < 20 || pkt.len() < ihl || u16::from_be_bytes([pkt[6], pkt[7]]) & 0x3fff != 0 {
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

            let len = u16::from_be_bytes([pkt[ihl + 4], pkt[ihl + 5]]) as usize;
            if len < 8 || ihl + len != pkt.len() || pkt.len() > 1500 {
                return;
            }
            if dst_port == 53 {
                let dns_payload = &pkt[ihl + 8..];
                if let Some(dns_reply) = in_tun_dns.handle_query(dns_payload) {
                    let reply_pkt =
                        build_ipv4_udp_reply(dst_ip, dst_port, src_ip, src_port, &dns_reply);
                    device.tx_queue.push_back(reply_pkt);
                }
                return;
            }

            if !self.udp_allowed(src_ip, dst_port) {
                return;
            }
            let key = FlowKey {
                src_ip,
                src_port,
                dst_ip,
                dst_port,
            };
            if !self.udp.get(&key).is_some_and(|tx| !tx.is_closed()) {
                let Some(profile) = self.active_proxy.read().clone() else {
                    return;
                };
                if profile.protocol != proxyspot_core::ProxyProtocol::Socks5 {
                    return;
                }
                self.udp.retain(|_, tx| !tx.is_closed());
                if self.udp.len() >= 256 {
                    return;
                }
                let target = match self.fake_ip_pool.lookup_domain(dst_ip) {
                    Some(domain) => TargetAddr::Domain(domain, dst_port),
                    None => TargetAddr::Ipv4(dst_ip, dst_port),
                };
                let (tx, rx) = mpsc::channel(32);
                self.udp.insert(key, tx);
                let replies = self.replies.clone();
                let devices = self.devices.clone();
                tokio::spawn(async move {
                    if let Err(e) = relay_udp(key, profile, target, rx, replies, devices).await {
                        debug!("UDP relay ended: {e}");
                    }
                });
            }
            let _ = self.udp[&key].try_send(pkt[ihl + 8..].to_vec());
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

            let key = FlowKey {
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
                        let read = tokio::select! {
                            _ = from_up_tx.closed() => break,
                            read = rd.read(&mut buf) => read,
                        };
                        match read {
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

    fn fixture(spec: &str) -> (TransparentProxyEngine, DnsServer) {
        let pool = FakeIpPool::new();
        let dns = DnsServer::new(Ipv4Addr::LOCALHOST, pool.clone(), true);
        let engine = TransparentProxyEngine::new(
            Arc::new(RwLock::new(RoutingConfig::default())),
            Arc::new(RwLock::new(Some(
                proxyspot_core::parse_proxy_spec(spec).unwrap(),
            ))),
            DeviceTable::new(),
            pool,
            Arc::new(AtomicBool::new(true)),
        );
        (engine, dns)
    }

    #[tokio::test]
    async fn browser_round_trip_through_http_connect() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut engine, dns) = fixture(&format!("http://{}", listener.local_addr().unwrap()));
        let proxy = tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut headers = Vec::new();
            while !headers.ends_with(b"\r\n\r\n") {
                headers.push(conn.read_u8().await.unwrap());
            }
            assert!(headers.starts_with(b"CONNECT example.test:443 HTTP/1.1\r\n"));
            conn.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
            let mut request = [0; 4];
            conn.read_exact(&mut request).await.unwrap();
            assert_eq!(&request, b"ping");
            conn.write_all(b"pong").await.unwrap();
        });
        let mut device = VirtualTunDevice::new(1500);
        let mut iface = tcp_interface(&mut device, RoutingConfig::default().tun_ip);
        let mut sockets = SocketSet::new(vec![]);
        let mut flows = HashMap::new();
        let mut client = VirtualTunDevice::new(1500);
        let mut phone = tcp_interface(&mut client, "192.168.137.1".parse().unwrap());
        let mut app = SocketSet::new(vec![]);
        let buf = || tcp::SocketBuffer::new(vec![0; 4096]);
        let handle = app.add(tcp::Socket::new(buf(), buf()));
        let query = b"\x01\x02\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x07example\x04test\x00\x00\x01\x00\x01";
        let pkt = build_ipv4_udp_reply(
            "192.168.137.2".parse().unwrap(),
            45678,
            "198.18.0.2".parse().unwrap(),
            53,
            query,
        );
        engine.ingest_packet(pkt, &dns, &mut device, &mut sockets, &mut flows);
        let answer = device.tx_queue.pop_front().unwrap();
        let fake = Ipv4Addr::from(<[u8; 4]>::try_from(&answer[answer.len() - 4..]).unwrap());
        assert!(FakeIpPool::is_fake_ip(fake));
        app.get_mut::<tcp::Socket>(handle)
            .connect(phone.context(), (fake, 443), 40123)
            .unwrap();
        let mut sent = false;
        tokio::time::timeout(std::time::Duration::from_secs(4), async {
            loop {
                phone.poll(SmolInstant::now(), &mut client, &mut app);
                let sock = app.get_mut::<tcp::Socket>(handle);
                if !sent && sock.can_send() {
                    sock.send_slice(b"ping").unwrap();
                    sent = true;
                }
                if sock.can_recv() {
                    let mut response = [0; 4];
                    sock.recv_slice(&mut response).unwrap();
                    assert_eq!(&response, b"pong");
                    break;
                }
                for pkt in client.tx_queue.drain(..) {
                    engine.ingest_packet(pkt, &dns, &mut device, &mut sockets, &mut flows);
                }
                engine.pump(&mut iface, &mut device, &mut sockets, &mut flows);
                client.rx_queue.append(&mut device.tx_queue);
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        proxy.await.unwrap();
        assert_eq!(engine.devices.totals(), (4, 4));
    }

    #[tokio::test]
    async fn authenticated_udp_round_trip_with_fake_ip() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut engine, dns) =
            fixture(&format!("socks5://u:p@{}", listener.local_addr().unwrap()));
        let relay = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let proxy = tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut bytes = [0; 10];
            conn.read_exact(&mut bytes[..4]).await.unwrap();
            conn.write_all(&[5, 2]).await.unwrap();
            conn.read_exact(&mut bytes[..5]).await.unwrap();
            assert_eq!(&bytes[..5], &[1, 1, b'u', 1, b'p']);
            conn.write_all(&[1, 0]).await.unwrap();
            conn.read_exact(&mut bytes).await.unwrap();
            assert_eq!(bytes, [5, 3, 0, 1, 0, 0, 0, 0, 0, 0]);
            let [a, b] = relay.local_addr().unwrap().port().to_be_bytes();
            conn.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, a, b])
                .await
                .unwrap();
            let mut buf = [0; 128];
            let (n, peer) = relay.recv_from(&mut buf).await.unwrap();
            assert_eq!(
                &buf[..n],
                Socks5UdpSession::encode_udp_packet(
                    &TargetAddr::Domain("voice.test".into(), 9000),
                    b"hello"
                )
            );
            let reply = Socks5UdpSession::encode_udp_packet(
                &TargetAddr::Ipv4(Ipv4Addr::LOCALHOST, 9000),
                b"reply",
            );
            relay.send_to(&reply, peer).await.unwrap();
            conn
        });
        let mut device = VirtualTunDevice::new(1500);
        let mut iface = tcp_interface(&mut device, RoutingConfig::default().tun_ip);
        let mut sockets = SocketSet::new(vec![]);
        let mut flows = HashMap::new();
        let fake = engine.fake_ip_pool.allocate("voice.test");
        let src = "192.168.137.42".parse().unwrap();
        let packet = build_ipv4_udp_reply(src, 40123, fake, 9000, b"hello");
        engine.ingest_packet(packet, &dns, &mut device, &mut sockets, &mut flows);
        tokio::time::timeout(std::time::Duration::from_secs(4), async {
            while device.tx_queue.is_empty() {
                engine.pump(&mut iface, &mut device, &mut sockets, &mut flows);
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        proxy.await.unwrap();
        assert_eq!(
            device.tx_queue.pop_front().unwrap(),
            build_ipv4_udp_reply(fake, 9000, src, 40123, b"reply")
        );
        assert_eq!(engine.devices.totals(), (5, 5));
    }

    #[test]
    fn udp_respects_quic_kill_switch_and_profile() {
        let (mut engine, dns) = fixture("socks5://127.0.0.1:1080");
        let mut device = VirtualTunDevice::new(1500);
        let mut sockets = SocketSet::new(vec![]);
        let mut flows = HashMap::new();
        let packet = |port| {
            build_ipv4_udp_reply(
                Ipv4Addr::LOCALHOST,
                50100,
                Ipv4Addr::new(192, 0, 2, 1),
                port,
                b"data",
            )
        };
        engine.ingest_packet(packet(443), &dns, &mut device, &mut sockets, &mut flows);
        engine.proxy_reachable.store(false, Ordering::Relaxed);
        engine.ingest_packet(packet(9000), &dns, &mut device, &mut sockets, &mut flows);
        engine.proxy_reachable.store(true, Ordering::Relaxed);
        *engine.active_proxy.write() = proxyspot_core::parse_proxy_spec("http://127.0.0.1:8888");
        engine.ingest_packet(packet(9000), &dns, &mut device, &mut sockets, &mut flows);
        assert!(engine.udp.is_empty());
        assert!(device.tx_queue.is_empty());
    }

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
