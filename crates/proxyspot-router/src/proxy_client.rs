use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use proxyspot_core::{ProxyProfile, ProxyProtocol};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::time::timeout;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetAddr {
    Domain(String, u16),
    Ipv4(Ipv4Addr, u16),
}

impl TargetAddr {
    pub fn host_port(&self) -> String {
        match self {
            TargetAddr::Domain(d, p) => format!("{}:{}", d, p),
            TargetAddr::Ipv4(ip, p) => format!("{}:{}", ip, p),
        }
    }
}

/// Quick reachability check used by the Proxy Kill Switch monitor.
pub async fn probe_proxy(profile: &ProxyProfile) -> bool {
    let addr = profile.addr();
    timeout(Duration::from_secs(2), TcpStream::connect(&addr))
        .await
        .map(|r| r.is_ok())
        .unwrap_or(false)
}

/// Opens a direct TCP connection (used when a device is set to `RoutingPolicy::Direct`).
pub async fn connect_direct(target: &TargetAddr) -> Result<TcpStream> {
    let addr = target.host_port();
    let stream = timeout(Duration::from_secs(10), TcpStream::connect(&addr))
        .await
        .context("Direct connect timed out")??;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

/// Connects to `target` through the configured upstream SOCKS5 or HTTP CONNECT proxy.
pub async fn connect_tcp(profile: &ProxyProfile, target: &TargetAddr) -> Result<TcpStream> {
    let proxy_addr = profile.addr();
    let mut stream = timeout(Duration::from_secs(10), TcpStream::connect(&proxy_addr))
        .await
        .with_context(|| format!("Timed out connecting to proxy {}", proxy_addr))?
        .with_context(|| format!("Failed to connect to proxy {}", proxy_addr))?;
    let _ = stream.set_nodelay(true);

    match profile.protocol {
        ProxyProtocol::Socks5 => socks5_handshake(&mut stream, profile, target).await?,
        ProxyProtocol::Http => http_connect_handshake(&mut stream, profile, target).await?,
    }

    Ok(stream)
}

async fn socks5_handshake(
    stream: &mut TcpStream,
    profile: &ProxyProfile,
    target: &TargetAddr,
) -> Result<()> {
    let has_auth = profile
        .username
        .as_deref()
        .map(|u| !u.is_empty())
        .unwrap_or(false);

    // 1. Greeting
    if has_auth {
        stream.write_all(&[0x05, 0x02, 0x00, 0x02]).await?;
    } else {
        stream.write_all(&[0x05, 0x01, 0x00]).await?;
    }

    let mut greeting_resp = [0u8; 2];
    stream.read_exact(&mut greeting_resp).await?;
    if greeting_resp[0] != 0x05 {
        bail!("Invalid SOCKS5 version: {}", greeting_resp[0]);
    }

    // 2. Optional RFC 1929 Username/Password authentication
    match greeting_resp[1] {
        0x00 => {}
        0x02 => {
            let user = profile.username.as_deref().unwrap_or("");
            let pass = profile.password.as_deref().unwrap_or("");
            if user.len() > 255 || pass.len() > 255 {
                bail!("SOCKS5 credentials exceed 255 bytes");
            }
            let mut auth = Vec::with_capacity(3 + user.len() + pass.len());
            auth.push(0x01);
            auth.push(user.len() as u8);
            auth.extend_from_slice(user.as_bytes());
            auth.push(pass.len() as u8);
            auth.extend_from_slice(pass.as_bytes());
            stream.write_all(&auth).await?;

            let mut auth_resp = [0u8; 2];
            stream.read_exact(&mut auth_resp).await?;
            if auth_resp[1] != 0x00 {
                bail!("SOCKS5 username/password authentication rejected");
            }
        }
        0xFF => bail!("SOCKS5 proxy rejected all offered auth methods"),
        other => bail!("Unsupported SOCKS5 auth method: {}", other),
    }

    // 3. CONNECT request
    let mut req = Vec::with_capacity(32);
    req.extend_from_slice(&[0x05, 0x01, 0x00]); // VER=5, CMD=CONNECT, RSV=0
    match target {
        TargetAddr::Ipv4(ip, port) => {
            req.push(0x01);
            req.extend_from_slice(&ip.octets());
            req.extend_from_slice(&port.to_be_bytes());
        }
        TargetAddr::Domain(domain, port) => {
            let bytes = domain.as_bytes();
            if bytes.len() > 255 {
                bail!("Domain name exceeds 255 bytes");
            }
            req.push(0x03);
            req.push(bytes.len() as u8);
            req.extend_from_slice(bytes);
            req.extend_from_slice(&port.to_be_bytes());
        }
    }
    stream.write_all(&req).await?;

    // 4. Read CONNECT reply header
    let mut head = [0u8; 4];
    stream.read_exact(&mut head).await?;
    if head[0] != 0x05 || head[1] != 0x00 {
        bail!("SOCKS5 CONNECT failed with reply code 0x{:02X}", head[1]);
    }
    match head[3] {
        0x01 => {
            let mut skip = [0u8; 6];
            stream.read_exact(&mut skip).await?;
        }
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).await?;
            let mut skip = vec![0u8; len[0] as usize + 2];
            stream.read_exact(&mut skip).await?;
        }
        0x04 => {
            let mut skip = [0u8; 18];
            stream.read_exact(&mut skip).await?;
        }
        atyp => bail!("Unexpected SOCKS5 ATYP in reply: {}", atyp),
    }

    Ok(())
}

async fn http_connect_handshake(
    stream: &mut TcpStream,
    profile: &ProxyProfile,
    target: &TargetAddr,
) -> Result<()> {
    let dest = target.host_port();
    let mut req = format!("CONNECT {0} HTTP/1.1\r\nHost: {0}\r\n", dest);

    if let Some(ref user) = profile.username {
        if !user.is_empty() {
            let pass = profile.password.as_deref().unwrap_or("");
            let token = base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", user, pass));
            req.push_str(&format!("Proxy-Authorization: Basic {}\r\n", token));
        }
    }
    req.push_str("Proxy-Connection: Keep-Alive\r\n\r\n");

    stream.write_all(req.as_bytes()).await?;

    // Read response headers until \r\n\r\n
    let mut buf = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    while buf.len() < 8192 {
        stream.read_exact(&mut byte).await?;
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let header_str = String::from_utf8_lossy(&buf);
    let status_line = header_str.lines().next().unwrap_or("");
    if !status_line.contains(" 200") {
        return Err(anyhow!("HTTP CONNECT rejected: {}", status_line));
    }
    Ok(())
}

/// Establishes a SOCKS5 UDP ASSOCIATE session (RFC 1928 CMD=0x03) for UDP forwarding.
pub struct Socks5UdpSession {
    _control: TcpStream,
    pub udp: UdpSocket,
    pub relay_addr: SocketAddr,
}

impl Socks5UdpSession {
    pub async fn establish(profile: &ProxyProfile) -> Result<Self> {
        if profile.protocol != ProxyProtocol::Socks5 {
            bail!("UDP Associate requires a SOCKS5 upstream proxy");
        }
        let mut control = TcpStream::connect(profile.addr()).await?;
        control.write_all(&[0x05, 0x01, 0x00]).await?;
        let mut resp = [0u8; 2];
        control.read_exact(&mut resp).await?;
        if resp != [0x05, 0x00] {
            bail!("SOCKS5 UDP Associate auth handshake failed");
        }

        // CMD = 0x03 (UDP ASSOCIATE), ATYP = IPv4, 0.0.0.0:0
        control
            .write_all(&[0x05, 0x03, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await?;

        let mut head = [0u8; 4];
        control.read_exact(&mut head).await?;
        if head[1] != 0x00 || head[3] != 0x01 {
            bail!("SOCKS5 UDP ASSOCIATE failed (rep={})", head[1]);
        }
        let mut addr_buf = [0u8; 6];
        control.read_exact(&mut addr_buf).await?;
        let mut ip = Ipv4Addr::new(addr_buf[0], addr_buf[1], addr_buf[2], addr_buf[3]);
        let port = u16::from_be_bytes([addr_buf[4], addr_buf[5]]);
        if ip.is_unspecified() {
            if let Ok(parsed) = profile.host.parse::<Ipv4Addr>() {
                ip = parsed;
            } else {
                ip = Ipv4Addr::LOCALHOST;
            }
        }
        let relay_addr = SocketAddr::V4(SocketAddrV4::new(ip, port));
        let udp = UdpSocket::bind("0.0.0.0:0").await?;

        Ok(Self {
            _control: control,
            udp,
            relay_addr,
        })
    }

    /// Encapsulates a UDP payload into a SOCKS5 UDP request datagram (RSV=0, FRAG=0).
    pub fn encode_udp_packet(target: &TargetAddr, payload: &[u8]) -> Vec<u8> {
        let mut pkt = Vec::with_capacity(16 + payload.len());
        pkt.extend_from_slice(&[0x00, 0x00, 0x00]); // RSV(2) + FRAG(1)
        match target {
            TargetAddr::Ipv4(ip, port) => {
                pkt.push(0x01);
                pkt.extend_from_slice(&ip.octets());
                pkt.extend_from_slice(&port.to_be_bytes());
            }
            TargetAddr::Domain(domain, port) => {
                let bytes = domain.as_bytes();
                pkt.push(0x03);
                pkt.push(bytes.len() as u8);
                pkt.extend_from_slice(bytes);
                pkt.extend_from_slice(&port.to_be_bytes());
            }
        }
        pkt.extend_from_slice(payload);
        pkt
    }
}
