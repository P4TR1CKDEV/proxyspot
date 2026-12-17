use anyhow::{Context, Result};
use std::net::{Ipv4Addr, SocketAddrV4};
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::fake_ip::FakeIpPool;

const QTYPE_A: u16 = 1;
const QTYPE_AAAA: u16 = 28;

/// Lightweight embedded DNS server (UDP 53) with FakeIP support.
/// Prevents DNS leaks by mapping queried hostnames to `198.18.0.0/15` FakeIPs
/// so the transparent proxy engine can send the domain name directly to the upstream proxy.
pub struct DnsServer {
    bind_ip: Ipv4Addr,
    fake_ip_pool: FakeIpPool,
    enable_fake_ip: bool,
}

impl DnsServer {
    pub fn new(bind_ip: Ipv4Addr, fake_ip_pool: FakeIpPool, enable_fake_ip: bool) -> Self {
        Self {
            bind_ip,
            fake_ip_pool,
            enable_fake_ip,
        }
    }

    pub async fn run(self, mut shutdown: watch::Receiver<bool>) -> Result<()> {
        let bind_addr = SocketAddrV4::new(self.bind_ip, 53);
        let socket = UdpSocket::bind(bind_addr)
            .await
            .with_context(|| format!("Failed to bind embedded DNS server on {}", bind_addr))?;
        info!("Embedded DNS/FakeIP server listening on {}", bind_addr);

        let mut buf = [0u8; 512];
        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        info!("Embedded DNS/FakeIP server stopping");
                        break;
                    }
                }
                recv = socket.recv_from(&mut buf) => {
                    match recv {
                        Ok((len, src)) => {
                            if let Some(reply) = self.handle_query(&buf[..len]) {
                                if let Err(e) = socket.send_to(&reply, src).await {
                                    warn!("DNS send_to {} failed: {}", src, e);
                                }
                            }
                        }
                        Err(e) => {
                            warn!("DNS recv_from error: {}", e);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub fn handle_query(&self, query: &[u8]) -> Option<Vec<u8>> {
        let (domain, qtype, q_end) = parse_dns_question(query)?;
        debug!("DNS query: {} (qtype={})", domain, qtype);

        if self.enable_fake_ip {
            match qtype {
                QTYPE_A => {
                    let fake_ip = self.fake_ip_pool.allocate(&domain);
                    return Some(build_a_response(query, q_end, fake_ip, 5));
                }
                QTYPE_AAAA => {
                    // Return NODATA so dual-stack phones immediately use the IPv4 FakeIP path.
                    return Some(build_empty_response(query, q_end));
                }
                _ => {
                    return Some(build_empty_response(query, q_end));
                }
            }
        }

        // If FakeIP is disabled, return NODATA (upstream proxy DNS-over-TCP can be added here).
        Some(build_empty_response(query, q_end))
    }
}

/// Parses the first question in a DNS query packet, returning `(domain, qtype, end_of_question_offset)`.
pub fn parse_dns_question(pkt: &[u8]) -> Option<(String, u16, usize)> {
    if pkt.len() < 12 {
        return None;
    }
    let qdcount = u16::from_be_bytes([pkt[4], pkt[5]]);
    if qdcount == 0 {
        return None;
    }

    let mut pos = 12;
    let mut labels = Vec::new();
    while pos < pkt.len() {
        let len = pkt[pos] as usize;
        pos += 1;
        if len == 0 {
            break;
        }
        if pos + len > pkt.len() {
            return None;
        }
        let label = String::from_utf8_lossy(&pkt[pos..pos + len]).to_string();
        labels.push(label);
        pos += len;
    }

    if pos + 4 > pkt.len() {
        return None;
    }
    let qtype = u16::from_be_bytes([pkt[pos], pkt[pos + 1]]);
    let q_end = pos + 4;
    Some((labels.join("."), qtype, q_end))
}

fn build_a_response(query: &[u8], q_end: usize, ip: Ipv4Addr, ttl: u32) -> Vec<u8> {
    let mut resp = Vec::with_capacity(q_end + 16);
    resp.extend_from_slice(&query[..q_end]);

    // Standard response, RD=1, RA=1, RCODE=0 (NOERROR)
    resp[2] = 0x81;
    resp[3] = 0x80;
    // ANCOUNT = 1, NSCOUNT = 0, ARCOUNT = 0
    resp[6] = 0x00;
    resp[7] = 0x01;
    resp[8] = 0x00;
    resp[9] = 0x00;
    resp[10] = 0x00;
    resp[11] = 0x00;

    // Answer: pointer to QNAME at offset 12 (0xC00C)
    resp.extend_from_slice(&[0xC0, 0x0C]);
    resp.extend_from_slice(&QTYPE_A.to_be_bytes()); // TYPE A
    resp.extend_from_slice(&1u16.to_be_bytes()); // CLASS IN
    resp.extend_from_slice(&ttl.to_be_bytes());
    resp.extend_from_slice(&4u16.to_be_bytes()); // RDLENGTH = 4
    resp.extend_from_slice(&ip.octets());
    resp
}

fn build_empty_response(query: &[u8], q_end: usize) -> Vec<u8> {
    let mut resp = Vec::with_capacity(q_end);
    resp.extend_from_slice(&query[..q_end]);
    resp[2] = 0x81;
    resp[3] = 0x80;
    resp[6..12].fill(0);
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fake_ip_dns_responds_with_198_18_address() {
        let pool = FakeIpPool::new();
        let dns = DnsServer::new(Ipv4Addr::new(10, 88, 0, 1), pool.clone(), true);

        // Minimal DNS query for "example.com" TYPE A
        let mut q = vec![
            0xAB, 0xCD, // ID
            0x01, 0x00, // RD=1
            0x00, 0x01, // QDCOUNT=1
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        q.push(7);
        q.extend_from_slice(b"example");
        q.push(3);
        q.extend_from_slice(b"com");
        q.push(0);
        q.extend_from_slice(&QTYPE_A.to_be_bytes());
        q.extend_from_slice(&1u16.to_be_bytes());

        let resp = dns.handle_query(&q).unwrap();
        assert_eq!(&resp[0..2], &[0xAB, 0xCD]);
        assert_eq!(resp[7], 1); // 1 answer
        let ip = Ipv4Addr::new(
            resp[resp.len() - 4],
            resp[resp.len() - 3],
            resp[resp.len() - 2],
            resp[resp.len() - 1],
        );
        assert!(FakeIpPool::is_fake_ip(ip));
        assert_eq!(pool.lookup_domain(ip).as_deref(), Some("example.com"));
    }
}
