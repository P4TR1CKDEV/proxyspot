# ProxySpot — Zero-Config Transparent Proxy Hotspot (Windows)

A lightweight, pure-Rust Windows desktop app that shares your PC's active SOCKS5 or HTTP proxy over a real Wi-Fi hotspot—**no proxy IPs, ports, or client apps needed on connected phones or laptops**.

## Downloads (Windows `amd64`, `x86`, `arm64`)

Grab either the **1-Click Installer** or the **Single-File Standalone `.exe`** from [GitHub Releases](https://github.com/P4TR1CKDEV/proxyspot/releases/latest):

- **`ProxySpot-Setup-windows-<arch>.exe`** — Native installer wizard (installs to Program Files, creates Desktop & Start Menu shortcuts, configures silent elevated auto-launch at Windows login, registers Add/Remove Programs).
- **`proxyspot-windows-<arch>.exe`** — Single standalone executable with `wintun.dll` embedded inside and UAC elevation built in. Just double-click and run!

## Highlights

- **Windows Mobile Hotspot** shares the Wintun connection in proxy mode. If Windows cannot share that profile, startup reports an error. Only normal mode uses the Wi-Fi Direct fallback.
- **IPv4 proxying** uses FakeIP DNS, HTTP CONNECT or SOCKS5 for TCP, and SOCKS5 UDP ASSOCIATE for UDP. The relay must use the proxy's IPv4 address or advertise `0.0.0.0`. Enable **Block QUIC** to drop UDP/443.
- **Traffic counters** include traffic translated by Windows Internet Connection Sharing (ICS). When ICS hides the original client IP, ProxySpot cannot attribute those bytes or apply individual device policies.
- **Updates** use the selected proxy for both release checks and downloads. Selecting a profile manually turns off Windows proxy preference.

## Verify proxy sharing on a phone

1. Select a working upstream in **Proxy & Routing**, then start **Transparent Proxy**. Switching modes or changing the active proxy restarts sharing. Reconnect the phone if needed.
2. Temporarily turn off mobile data and VPNs on the phone. Leave its Wi-Fi proxy setting off. Open a fresh HTTPS site and confirm that the upstream proxy logs a matching connection. If the proxy has a distinct public IP, compare the phone's public IP with the proxy's exit IP.
3. With **Proxy Kill Switch** enabled, pause the upstream if you control it. Wait for the status change and open a new, uncached site. It should fail until the proxy returns. Restore the upstream and phone settings after testing.

Proxy mode installs system-wide IPv4 split routes, which can also affect the PC's own connections. Dashboard totals alone cannot prove that a particular phone used the proxy. IPv6 is outside the tunnel's scope.

## Building from Source

```powershell
# Run unit tests
cargo test --workspace

# Build standalone ProxySpot.exe (embeds wintun.dll for current arch)
cargo build -p proxyspot-ui --release

# Build ProxySpot-Setup.exe with ProxySpot.exe embedded inside
$env:PROXYSPOT_EMBED_EXE = (Resolve-Path "target\release\proxyspot-ui.exe").Path
cargo build -p proxyspot-setup --release
```
