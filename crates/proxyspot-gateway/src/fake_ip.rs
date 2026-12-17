use parking_lot::RwLock;
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::Arc;

/// Bidirectional FakeIP pool in the RFC 2544 range (`198.18.0.1` – `198.19.255.254`).
/// Lets connected devices resolve domains locally with zero DNS leak while the
/// transparent proxy engine recovers the original domain name before dialing the proxy.
#[derive(Clone)]
pub struct FakeIpPool {
    inner: Arc<RwLock<PoolInner>>,
}

struct PoolInner {
    domain_to_ip: HashMap<String, Ipv4Addr>,
    ip_to_domain: HashMap<Ipv4Addr, String>,
    next_offset: u32,
}

const POOL_START: u32 = u32::from_be_bytes([198, 18, 0, 1]);
const POOL_SIZE: u32 = 131_070; // 198.18.0.1 .. 198.19.255.254

impl Default for FakeIpPool {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeIpPool {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(PoolInner {
                domain_to_ip: HashMap::new(),
                ip_to_domain: HashMap::new(),
                next_offset: 0,
            })),
        }
    }

    pub fn is_fake_ip(ip: Ipv4Addr) -> bool {
        let o = ip.octets();
        o[0] == 198 && (o[1] == 18 || o[1] == 19)
    }

    pub fn allocate(&self, domain: &str) -> Ipv4Addr {
        let key = domain.trim_end_matches('.').to_ascii_lowercase();
        let mut inner = self.inner.write();
        if let Some(&existing) = inner.domain_to_ip.get(&key) {
            return existing;
        }

        let ip = Ipv4Addr::from(POOL_START + (inner.next_offset % POOL_SIZE));
        inner.next_offset = (inner.next_offset + 1) % POOL_SIZE;

        // If we wrapped around and are reusing an IP, evict the old domain mapping.
        if let Some(old_domain) = inner.ip_to_domain.insert(ip, key.clone()) {
            inner.domain_to_ip.remove(&old_domain);
        }
        inner.domain_to_ip.insert(key, ip);
        ip
    }

    pub fn lookup_domain(&self, ip: Ipv4Addr) -> Option<String> {
        self.inner.read().ip_to_domain.get(&ip).cloned()
    }

    pub fn len(&self) -> usize {
        self.inner.read().ip_to_domain.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocates_stable_fake_ip_and_resolves_back() {
        let pool = FakeIpPool::new();
        let ip1 = pool.allocate("Example.COM.");
        let ip2 = pool.allocate("example.com");
        assert_eq!(ip1, ip2);
        assert!(FakeIpPool::is_fake_ip(ip1));
        assert_eq!(pool.lookup_domain(ip1).as_deref(), Some("example.com"));
    }
}
