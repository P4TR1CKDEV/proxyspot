# ProxySpot — Zero-Config Transparent Proxy Hotspot (Windows)

A lightweight pure-Rust Windows desktop app and background service that replaces Windows' Mobile Hotspot + ICS (`SharedAccess`) with its own Access Point manager, embedded DHCP/FakeIP DNS gateway, and Wintun + `smoltcp` transparent proxy router.

## Workspace Architecture

| Crate | Layer / Responsibility |
| --- | --- |
| `proxyspot-core` | Shared config, Windows Registry system-proxy auto-detector, device policy types, Named Pipe IPC protocol |
| `proxyspot-ap` | Layer 1: WinRT `WiFiDirectAdvertisementPublisher` SoftAP controller, pre-flight diagnostics, and hotspot self-healer |
| `proxyspot-gateway` | Layer 2: Embedded RFC 2131 DHCPv4 server (`10.88.0.x`), FakeIP DNS server (`198.18.0.0/15`), and live device/rate table |
| `proxyspot-router` | Layer 3: Wintun virtual adapter (`ProxySpotTUN`), `smoltcp` (`any_ip = true`) TCP stack, SOCKS5 (incl. UDP Associate) & HTTP CONNECT client, Kill Switch, QUIC UDP/443 blocker |
| `proxyspot-daemon` | Privileged Windows Service / elevated background daemon + Named Pipe IPC (`\\.\pipe\proxyspot-daemon`) |
| `proxyspot-ui` | Lightweight native `egui`/`eframe` desktop dashboard with scannable Wi-Fi QR code and Windows system tray icon |

## Prerequisites

1. **Rust MSVC toolchain** (already installed).
2. **`wintun.dll` (amd64)**: Download from [wintun.net](https://www.wintun.net/) and place `wintun.dll` next to the built executable (`target/release/proxyspot-ui.exe` and `proxyspot-daemon.exe`) or in `C:\Windows\System32\`.

## Build & Run

```powershell
# Run unit tests
cargo test --workspace

# Build release binaries
cargo build --workspace --release
```

### Option A: Standalone Elevated App
Run `target\release\proxyspot-ui.exe` as **Administrator**. If `proxyspot-daemon` is not running, the UI automatically runs the controller in-process.

### Option B: Background Windows Service + Unprivileged Tray UI
```powershell
# From an elevated PowerShell prompt:
.\target\release\proxyspot-daemon.exe --install
sc start ProxySpotDaemon

# Then launch the tray UI normally (no UAC prompts needed):
.\target\release\proxyspot-ui.exe
```
