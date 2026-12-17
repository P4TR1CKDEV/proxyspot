# ProxySpot — Zero-Config Transparent Proxy Hotspot (Windows)

A lightweight, pure-Rust Windows desktop app that shares your PC's active SOCKS5 or HTTP proxy over a real Wi-Fi hotspot—**no proxy IPs, ports, or client apps needed on connected phones or laptops**.

## Downloads (Windows `amd64`, `x86`, `arm64`)

Grab either the **1-Click Installer** or the **Single-File Standalone `.exe`** from [GitHub Releases](https://github.com/P4TR1CKDEV/proxyspot/releases/latest):

- **`ProxySpot-Setup-windows-<arch>.exe`** — Native installer wizard (installs to Program Files, creates Desktop & Start Menu shortcuts, configures silent elevated auto-launch at Windows login, registers Add/Remove Programs).
- **`proxyspot-windows-<arch>.exe`** — Single standalone executable with `wintun.dll` embedded inside and UAC elevation built in. Just double-click and run!

## Highlights

- **Real Visible Wi-Fi Broadcasting:** Uses Windows' native `NetworkOperatorTetheringManager` (with automatic `WiFiDirectAdvertisementPublisher` fallback) so every nearby phone and laptop discovers your SSID immediately.
- **Zero-Config Transparent Proxy:** Embeds `wintun.dll` + `smoltcp` userspace TCP/IP stack + SOCKS5/HTTP CONNECT dialer + FakeIP DNS (`198.18.0.0/15`) to prevent DNS leaks.
- **Per-Device Routing:** Switch each connected device between **Proxy**, **Direct**, or **Block** in real time.
- **Proxy Kill Switch & QUIC Blocker:** Freezes client forwarding if your proxy drops, and blocks UDP/443 so apps fall back cleanly to TCP.
- **Auto-Launch at Startup & Built-in Updater:** Silently starts in the system tray at Windows logon (no UAC prompt) and updates itself in-app from GitHub Releases.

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
