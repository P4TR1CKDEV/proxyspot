use anyhow::{ensure, Context, Result};
use proxyspot_core::RoutingConfig;
use std::{
    fs::OpenOptions,
    io::{Read, Write},
    net::Ipv4Addr,
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    process::Command,
};
use tokio::{
    io::unix::AsyncFd,
    sync::{mpsc, watch},
    task::JoinHandle,
};

// Only hotspot ingress uses this device. Host sockets (including the upstream
// proxy connection) keep using the main routing table.
pub struct TunBridge {
    pub rx_from_tun: mpsc::Receiver<Vec<u8>>,
    pub tx_to_tun: mpsc::Sender<Vec<u8>>,
    pub index: u32,
    worker: JoinHandle<()>,
}

impl TunBridge {
    pub fn start(
        _: &RoutingConfig,
        _: Option<Ipv4Addr>,
        mut stop: watch::Receiver<bool>,
    ) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open("/dev/net/tun")
            .context("Open Linux TUN device")?;
        // The kernel expects a zero-filled ifreq and writes the interface name back.
        let mut req: libc::ifreq = unsafe { std::mem::zeroed() };
        for (dst, src) in req.ifr_name.iter_mut().zip(b"pstun0") {
            *dst = *src as _;
        }
        req.ifr_ifru.ifru_flags = (libc::IFF_TUN | libc::IFF_NO_PI | libc::IFF_TUN_EXCL) as _;
        let rc = unsafe { libc::ioctl(file.as_raw_fd(), libc::TUNSETIFF as _, &mut req) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error())
                .context("Create pstun0 (requires CAP_NET_ADMIN)");
        }
        ensure!(
            Command::new("ip")
                .args(["link", "set", "dev", "pstun0", "mtu", "1500", "up"])
                .status()?
                .success(),
            "Cannot bring up pstun0"
        );
        let index = std::fs::read_to_string("/sys/class/net/pstun0/ifindex")?
            .trim()
            .parse()?;
        // SAFETY: AsyncFd owns this nonblocking file. Its descriptor is never
        // replaced, closed separately or exposed to the packet engine.
        let tun = unsafe { AsyncFd::register(file)? };
        let (rx, rx_from_tun) = mpsc::channel(2048);
        let (tx_to_tun, mut tx) = mpsc::channel::<Vec<u8>>(2048);
        let worker = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            loop {
                tokio::select! {
                    _ = stop.changed()=>break,
                    result=tun.async_io(tokio::io::Interest::READABLE,|mut f| f.read(&mut buf))=>{
                        match result {
                            Ok(0)|Err(_)=>break,
                            Ok(n)=>{ let _ = rx.try_send(buf[..n].to_vec()); }
                        }
                    }
                    packet=tx.recv()=>{
                        let Some(packet)=packet else {break};
                        match tun.async_io(tokio::io::Interest::WRITABLE,|mut f| f.write(&packet)).await {
                            Ok(n) if n==packet.len()=>{},
                            Err(e) if e.raw_os_error()==Some(libc::ENOBUFS)=>continue,
                            _=>break,
                        }
                    }
                }
            }
        });
        Ok(Self {
            rx_from_tun,
            tx_to_tun,
            index,
            worker,
        })
    }
}
impl Drop for TunBridge {
    fn drop(&mut self) {
        self.worker.abort();
    }
}
