//! Client-side IPv4 accounting on the private side of Windows Internet Connection Sharing.
//! RCVALL_IPLEVEL keeps the NIC out of promiscuous mode. Only header lengths and
//! the two known client addresses are used. No packet data is logged or retained.
use proxyspot_gateway::DeviceTable;
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    io::{self, ErrorKind},
    net::{Ipv4Addr, SocketAddrV4, UdpSocket},
    os::windows::io::AsRawSocket,
    time::Duration,
};
use tokio::sync::watch;
use windows_sys::Win32::Networking::WinSock::{
    WSAGetLastError, WSAIoctl, IPPROTO_IP, RCVALL_IPLEVEL, SIO_RCVALL, SOCKET_ERROR,
};

fn open(gateway: Ipv4Addr) -> io::Result<UdpSocket> {
    if gateway.is_unspecified() || gateway.is_loopback() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "Missing hotspot IPv4 address",
        ));
    }
    let socket = Socket::new(Domain::IPV4, Type::RAW, Some(Protocol::from(IPPROTO_IP)))?;
    socket.bind(&SocketAddrV4::new(gateway, 0).into())?;
    socket.set_read_timeout(Some(Duration::from_millis(250)))?;
    let _ = socket.set_recv_buffer_size(2 * 1024 * 1024);
    let mode = RCVALL_IPLEVEL;
    let mut returned = 0;
    // SAFETY: socket is bound and live, mode and returned remain valid for
    // this synchronous ioctl, which takes no output buffer or callback.
    let result = unsafe {
        WSAIoctl(
            socket.as_raw_socket() as _,
            SIO_RCVALL,
            std::ptr::from_ref(&mode).cast(),
            std::mem::size_of_val(&mode) as _,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
            None,
        )
    };
    if result == SOCKET_ERROR {
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    Ok(socket.into())
}

pub fn run(gateway: Ipv4Addr, devices: DeviceTable, stop: watch::Receiver<bool>) {
    let mut buf = vec![0u8; 65535];
    while stop.has_changed().is_ok() && !*stop.borrow() {
        let mut read = || -> io::Result<()> {
            let socket = open(gateway)?;
            devices.set_interface_meter(true);
            while stop.has_changed().is_ok() && !*stop.borrow() {
                match socket.recv(&mut buf) {
                    Ok(n) => devices.record_ipv4(&buf[..n]),
                    Err(e)
                        if matches!(
                            e.kind(),
                            ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted
                        ) =>
                    {
                        continue
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        };
        if let Err(e) = read() {
            devices.set_interface_meter(false);
            tracing::warn!("Hotspot counters unavailable on {gateway}: {e}");
            for _ in 0..20 {
                if *stop.borrow() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        }
    }
}
