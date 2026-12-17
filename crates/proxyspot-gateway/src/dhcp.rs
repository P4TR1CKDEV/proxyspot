use anyhow::{Context, Result};
use proxyspot_core::HotspotConfig;
use std::net::{Ipv4Addr, SocketAddrV4};
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::device_table::DeviceTable;

const DHCP_MAGIC_COOKIE: [u8; 4] = [99, 130, 83, 99];
const DHCP_DISCOVER: u8 = 1;
const DHCP_OFFER: u8 = 2;
const DHCP_REQUEST: u8 = 3;
const DHCP_ACK: u8 = 5;
const DHCP_RELEASE: u8 = 7;

#[derive(Debug)]
pub struct DhcpRequest {
    pub xid: [u8; 4],
    pub flags: [u8; 2],
    pub chaddr: [u8; 6],
    pub msg_type: u8,
    pub requested_ip: Option<Ipv4Addr>,
    pub hostname: Option<String>,
}

/// Embedded lightweight DHCPv4 server (UDP 67 -> 68) that replaces Windows ICS.
pub struct DhcpServer {
    config: HotspotConfig,
    devices: DeviceTable,
}

impl DhcpServer {
    pub fn new(config: HotspotConfig, devices: DeviceTable) -> Self {
        Self { config, devices }
    }

    pub async fn run(self, mut shutdown: watch::Receiver<bool>) -> Result<()> {
        let bind_addr = SocketAddrV4::new(self.config.gateway_ip, 67);
        let socket = UdpSocket::bind(bind_addr)
            .await
            .with_context(|| format!("Failed to bind embedded DHCP server on {}", bind_addr))?;
        socket.set_broadcast(true)?;
        info!("Embedded DHCPv4 server listening on {}", bind_addr);

        let mut buf = [0u8; 1500];
        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        info!("Embedded DHCPv4 server stopping");
                        break;
                    }
                }
                recv = socket.recv_from(&mut buf) => {
                    match recv {
                        Ok((len, _src)) => {
                            if let Some(req) = parse_dhcp_packet(&buf[..len]) {
                                if let Some(reply) = self.handle_request(&req) {
                                    let dest = SocketAddrV4::new(Ipv4Addr::BROADCAST, 68);
                                    if let Err(e) = socket.send_to(&reply, dest).await {
                                        warn!("DHCP send_to failed: {}", e);
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            warn!("DHCP recv_from error: {}", e);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn allocate_ip(&self, mac: [u8; 6], requested: Option<Ipv4Addr>) -> Option<Ipv4Addr> {
        if let Some(existing) = self.devices.lookup_ip_for_mac(&mac) {
            return Some(existing);
        }

        let gw = self.config.gateway_ip.octets();
        if let Some(req_ip) = requested {
            let o = req_ip.octets();
            if o[0] == gw[0]
                && o[1] == gw[1]
                && o[2] == gw[2]
                && o[3] >= self.config.dhcp_pool_start
                && o[3] <= self.config.dhcp_pool_end
                && !self.devices.is_ip_leased(req_ip)
            {
                return Some(req_ip);
            }
        }

        for host in self.config.dhcp_pool_start..=self.config.dhcp_pool_end {
            let candidate = Ipv4Addr::new(gw[0], gw[1], gw[2], host);
            if !self.devices.is_ip_leased(candidate) {
                return Some(candidate);
            }
        }
        None
    }

    pub fn handle_request(&self, req: &DhcpRequest) -> Option<Vec<u8>> {
        match req.msg_type {
            DHCP_DISCOVER => {
                let offered = self.allocate_ip(req.chaddr, req.requested_ip)?;
                debug!(
                    "DHCPDISCOVER from {:02X?} -> offering {}",
                    req.chaddr, offered
                );
                Some(build_dhcp_reply(
                    req,
                    DHCP_OFFER,
                    offered,
                    self.config.gateway_ip,
                    self.config.subnet_mask,
                ))
            }
            DHCP_REQUEST => {
                let assigned = self.allocate_ip(req.chaddr, req.requested_ip)?;
                self.devices
                    .register_or_update_lease(req.chaddr, assigned, req.hostname.clone());
                info!(
                    "DHCPACK leased {} to {:02X?} ({:?})",
                    assigned, req.chaddr, req.hostname
                );
                Some(build_dhcp_reply(
                    req,
                    DHCP_ACK,
                    assigned,
                    self.config.gateway_ip,
                    self.config.subnet_mask,
                ))
            }
            DHCP_RELEASE => {
                self.devices.release_mac(&req.chaddr);
                info!("DHCPRELEASE from {:02X?}", req.chaddr);
                None
            }
            _ => None,
        }
    }
}

pub fn parse_dhcp_packet(data: &[u8]) -> Option<DhcpRequest> {
    if data.len() < 240 || data[0] != 1 {
        return None;
    }
    if data[236..240] != DHCP_MAGIC_COOKIE {
        return None;
    }

    let xid = [data[4], data[5], data[6], data[7]];
    let flags = [data[10], data[11]];
    let chaddr = [data[28], data[29], data[30], data[31], data[32], data[33]];

    let mut msg_type = 0u8;
    let mut requested_ip = None;
    let mut hostname = None;

    let mut i = 240;
    while i < data.len() {
        let opt = data[i];
        if opt == 255 {
            break;
        }
        if opt == 0 {
            i += 1;
            continue;
        }
        if i + 1 >= data.len() {
            break;
        }
        let len = data[i + 1] as usize;
        if i + 2 + len > data.len() {
            break;
        }
        let val = &data[i + 2..i + 2 + len];
        match opt {
            53 if len == 1 => msg_type = val[0],
            50 if len == 4 => requested_ip = Some(Ipv4Addr::new(val[0], val[1], val[2], val[3])),
            12 => hostname = Some(String::from_utf8_lossy(val).trim().to_string()),
            _ => {}
        }
        i += 2 + len;
    }

    if msg_type == 0 {
        return None;
    }

    Some(DhcpRequest {
        xid,
        flags,
        chaddr,
        msg_type,
        requested_ip,
        hostname,
    })
}

pub fn build_dhcp_reply(
    req: &DhcpRequest,
    reply_type: u8,
    yiaddr: Ipv4Addr,
    server_ip: Ipv4Addr,
    subnet_mask: Ipv4Addr,
) -> Vec<u8> {
    let mut pkt = vec![0u8; 240];
    pkt[0] = 2; // BOOTREPLY
    pkt[1] = 1; // Ethernet
    pkt[2] = 6; // MAC length
    pkt[4..8].copy_from_slice(&req.xid);
    pkt[10..12].copy_from_slice(&req.flags);
    pkt[16..20].copy_from_slice(&yiaddr.octets());
    pkt[20..24].copy_from_slice(&server_ip.octets());
    pkt[28..34].copy_from_slice(&req.chaddr);
    pkt[236..240].copy_from_slice(&DHCP_MAGIC_COOKIE);

    // Option 53: DHCP Message Type
    pkt.extend_from_slice(&[53, 1, reply_type]);
    // Option 54: Server Identifier
    pkt.extend_from_slice(&[54, 4]);
    pkt.extend_from_slice(&server_ip.octets());
    // Option 51: Lease Time (3600s)
    pkt.extend_from_slice(&[51, 4]);
    pkt.extend_from_slice(&3600u32.to_be_bytes());
    // Option 1: Subnet Mask
    pkt.extend_from_slice(&[1, 4]);
    pkt.extend_from_slice(&subnet_mask.octets());
    // Option 3: Default Router (Gateway)
    pkt.extend_from_slice(&[3, 4]);
    pkt.extend_from_slice(&server_ip.octets());
    // Option 6: DNS Server (our embedded FakeIP DNS)
    pkt.extend_from_slice(&[6, 4]);
    pkt.extend_from_slice(&server_ip.octets());
    // Option 255: End
    pkt.push(255);

    pkt
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_discover_and_request_and_records_device() {
        let cfg = HotspotConfig::default();
        let table = DeviceTable::new();
        let server = DhcpServer::new(cfg.clone(), table.clone());

        let mut discover = vec![0u8; 240];
        discover[0] = 1;
        discover[4..8].copy_from_slice(&[0x12, 0x34, 0x56, 0x78]);
        discover[28..34].copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
        discover[236..240].copy_from_slice(&DHCP_MAGIC_COOKIE);
        discover.extend_from_slice(&[53, 1, DHCP_DISCOVER]);
        discover.extend_from_slice(&[12, 6, b'i', b'P', b'h', b'o', b'n', b'e']);
        discover.push(255);

        let parsed = parse_dhcp_packet(&discover).unwrap();
        let offer = server.handle_request(&parsed).unwrap();
        assert_eq!(offer[0], 2);
        assert_eq!(&offer[16..20], &[10, 88, 0, 10]);

        // Now send DHCPREQUEST
        let mut request = discover.clone();
        request[242] = DHCP_REQUEST;
        let parsed_req = parse_dhcp_packet(&request).unwrap();
        let ack = server.handle_request(&parsed_req).unwrap();
        assert_eq!(&ack[16..20], &[10, 88, 0, 10]);

        let devices = table.snapshot();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].hostname, "iPhone");
        assert_eq!(devices[0].ip, Ipv4Addr::new(10, 88, 0, 10));
    }
}
