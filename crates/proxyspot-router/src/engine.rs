use anyhow::Result;
use parking_lot::RwLock;
use proxyspot_core::{ProxyProfile, RoutingConfig, RoutingPolicy};
use proxyspot_gateway::{DeviceTable, FakeIpPool};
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
/// Reads raw IPv4 packets from Wintun, enforces per-device Proxy/Direct/Block policy,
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
        let mut bridge = WintunBridge::start(&cfg_snapshot, shutdown.clone())?;

        // Spawn Kill Switch upstream proxy health monitor.
        let proxy_ref = Arc::clone(&self.active_proxy);
        let reachable_ref = Arc::clone(&self.proxy_reachable);
        let mut monitor_shutdown = shutdown.clone();
        tokio::spawn(async move {
            loop {
                let maybe_profile = proxy_ref.read().clone();
                if let Some(profile) = maybe_profile {
                    let ok = probe_proxy(&profile).await;
                    reachable_ref.store(ok, Ordering::Relaxed);
                } else {
                    reachable_ref.store(false, Ordering::Relaxed);
                }
                tokio::select! {
                    _ = monitor_shutdown.changed() => {
                        if *monitor_shutdown.borrow() { break; }
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_secs(3)) => {}
                }
            }
        });

        let mut device = VirtualTunDevice::new(1500);
        let mut iface_cfg = IfaceConfig::new(HardwareAddress::Ip);
        iface_cfg.random_seed = 0x5052_4F58_5953_504F;
        let mut iface = Interface::new(iface_cfg, &mut device, SmolInstant::now());
        iface.set_any_ip(true);
        let tun_octets = cfg_snapshot.tun_ip.octets();
        iface.update_ip_addrs(|addrs| {
            let _ = addrs.push(IpCidr::new(
                IpAddress::Ipv4(Ipv4Address::new(
                    tun_octets[0],
                    tun_octets[1],
                    tun_octets[2],
                    tun_octets[3],
                )),
                24,
            ));
        });

        let mut sockets = SocketSet::new(vec![]);
        let mut flows: HashMap<TcpFlowKey, ActiveTcpFlow> = HashMap::new();
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(5));

        info!("TransparentProxyEngine (Wintun + smoltcp any_ip) started");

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
                    self.ingest_packet(pkt, &mut device, &mut sockets, &mut flows);
                }
                _ = tick.tick() => {}
            }

            // Drain any additional queued packets without blocking.
            while let Ok(pkt) = bridge.rx_from_tun.try_recv() {
                self.ingest_packet(pkt, &mut device, &mut sockets, &mut flows);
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

            // Flush outbound packets generated by smoltcp back into Wintun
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

        // 2. Enforce Proxy Kill Switch
        let routing_cfg = self.routing_cfg.read().clone();
        if policy == RoutingPolicy::Proxy
            && routing_cfg.kill_switch
            && !self.proxy_reachable.load(Ordering::Relaxed)
        {
            return;
        }

        // 3. Smart QUIC (UDP/443) drop so apps gracefully fall back to TCP
        if proto == 17 && pkt.len() >= ihl + 8 {
            let dst_port = u16::from_be_bytes([pkt[ihl + 2], pkt[ihl + 3]]);
            if dst_port == 443 && routing_cfg.block_quic_udp_443 {
                debug!("Dropping QUIC UDP/443 packet from {} -> {}", src_ip, dst_ip);
                return;
            }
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
