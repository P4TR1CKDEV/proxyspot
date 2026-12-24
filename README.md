# ProxySpot — Zero-Config Transparent Proxy Hotspot (Windows and Linux)

A lightweight, pure-Rust Windows desktop app that shares your PC's active SOCKS5 or HTTP proxy over a real Wi-Fi hotspot—**no proxy IPs, ports, or client apps needed on connected phones or laptops**.

## Linux downloads and installation

Choose `amd64` for Intel or AMD 64-bit computers and `arm64` for 64-bit ARM systems. The [release page](https://github.com/P4TR1CKDEV/proxyspot/releases/latest) includes both architectures. Linux support is experimental. Builds target glibc 2.36 or later with NetworkManager and systemd.

**Debian 12+, Ubuntu 24.04+ and derivatives**

Download the matching `.deb`, open a terminal in your downloads folder and run

```sh
sudo apt install ./proxyspot-linux-$(dpkg --print-architecture).deb
sudo usermod -aG proxyspot "$USER"
```

**Fedora**

Choose the matching `.rpm`. On ARM64, replace `amd64` with `arm64` in this command.

```sh
sudo dnf install ./proxyspot-linux-amd64.rpm
sudo usermod -aG proxyspot "$USER"
```

Log out and back in, then launch **ProxySpot** from your Applications menu or run `proxyspot`. Only grant group membership to trusted users. They can control the system-wide hotspot and read saved Wi-Fi and proxy credentials. The dashboard runs as a normal user. The systemd service handles networking. Closing the dashboard leaves the hotspot running. Use **Stop Hotspot** before quitting to turn it off.

<details>
<summary>AppImage installation and removal</summary>

The AppImage includes the dashboard and a separate service installer. It needs systemd, NetworkManager with Wi-Fi support, nftables, iproute2, iw, dnsmasq, GTK 3, AppIndicator, libxdo, OpenGL, EGL and XKB (including libxkbcommon-x11). Use a native package where possible. Do not mix its service with an AppImage service installation.

In a new directory containing the downloaded AppImage, verify the release checksum, then run the following commands. Substitute `arm64` as needed.

```sh
chmod +x proxyspot-linux-amd64.AppImage
./proxyspot-linux-amd64.AppImage --appimage-extract
sudo sh squashfs-root/install-service.sh
sudo usermod -aG proxyspot "$USER"
```

After logging back in, run `./proxyspot-linux-amd64.AppImage`. With no FUSE support, use `./proxyspot-linux-amd64.AppImage --appimage-extract-and-run`. Repeat the service installation when upgrading. To uninstall this service, stop and disable `proxyspot.service`, remove `/etc/systemd/system/proxyspot.service` and `/usr/lib/proxyspot/proxyspot-daemon`, and run `sudo systemctl daemon-reload`. The settings in `/var/lib/proxyspot` are retained.
</details>

### Start a Linux hotspot

1. Connect the computer to the internet. Use an idle adapter with Wi-Fi access point support. If the internet connection also uses Wi-Fi, attach a second Wi-Fi adapter. ProxySpot skips connected adapters.
2. In **Proxy & Routing**, select an HTTP CONNECT or SOCKS5 profile, or detect a proxy from the desktop environment variables or GNOME manual settings. Select **Normal Wi-Fi** for ordinary internet sharing.
3. Review the generated password and SSID. Leave the Wi-Fi interface blank for automatic selection, or enter an interface such as `wlan1`. Start sharing and scan the QR code.
4. If startup fails, check **Settings & Updates** and run `systemctl status proxyspot.service` and `journalctl -u proxyspot.service -b`. Check that the adapter is disconnected, managed by NetworkManager, and supports AP mode. Make sure the subnet `10.88.0.0/24` is available.

Linux proxy mode creates a 2.4 GHz WPA2 access point and assigns IPv4 leases through a dedicated dnsmasq process. Routing rule priority `10588` directs hotspot ingress to table `45880` and `pstun0`. The nftables table `inet proxyspot` blocks fallback forwarding to other adapters. The host's default route stays in place. Existing host firewall rules can still block forwarding. IPv6 forwarding is blocked on this hotspot. Normal sharing uses NetworkManager's shared IPv4 mode. Per-device routing policies apply to proxy mode only.

## Downloads (Windows `amd64`, `x86`, `arm64`)

Grab either the **1-Click Installer** or the **Single-File Standalone `.exe`** from [GitHub Releases](https://github.com/P4TR1CKDEV/proxyspot/releases/latest):

- **`ProxySpot-Setup-windows-<arch>.exe`** — Native installer wizard (installs to Program Files, creates Desktop & Start Menu shortcuts, configures silent elevated auto-launch at Windows login, registers Add/Remove Programs).
- **`proxyspot-windows-<arch>.exe`** — Single standalone executable with `wintun.dll` embedded inside and UAC elevation built in. Just double-click and run!

## Windows highlights

- **Windows Mobile Hotspot** shares the Wintun connection in proxy mode. If Windows cannot share that profile, startup reports an error. Only normal mode uses the Wi-Fi Direct fallback.
- **IPv4 proxying** uses FakeIP DNS, HTTP CONNECT or SOCKS5 for TCP, and SOCKS5 UDP ASSOCIATE for UDP. The relay must use the proxy's IPv4 address or advertise `0.0.0.0`. Enable **Block QUIC** to drop UDP/443.
- **Windows controls** include hide to tray, minimize, maximize/restore and close. Double-click the title bar to toggle maximization or drag an edge to resize.
- **Live usage** on the Devices page shows downloads and uploads per client every second, plus totals since that client connected. Windows uses the private hotspot adapter's IPv4 headers before address translation. The app does not save packets. Linux uses Wi-Fi station byte counters. These measurements include network overhead and can differ from the size of a downloaded file.
- If the OS cannot provide interface counters, ProxySpot uses identifiable proxy traffic when available. A dash means no reading is available. Zero means no measured traffic in the last interval. Windows ICS can still limit per-device routing policy enforcement.
- **Updates** use the selected proxy for both release checks and downloads. Selecting a profile manually turns off Windows proxy preference.

## Verify proxy sharing on a phone

1. Select a working upstream in **Proxy & Routing**, then start **Transparent Proxy**. Switching modes or changing the active proxy restarts sharing. Reconnect the phone if needed.
2. Temporarily turn off mobile data and VPNs on the phone. Leave its Wi-Fi proxy setting off. Open a fresh HTTPS site and confirm that the upstream proxy logs a matching connection. If the proxy has a distinct public IP, compare the phone's public IP with the proxy's exit IP.
3. With **Proxy Kill Switch** enabled, pause the upstream if you control it. Wait for the status change and open a new, uncached site. It should fail until the proxy returns. Restore the upstream and phone settings after testing.

On Windows, proxy mode installs system-wide IPv4 split routes, which can also affect the PC's own connections. Dashboard totals alone cannot prove that a particular phone used the proxy. IPv6 is outside the tunnel's scope.

## Building Linux packages

On a Debian 12 build host with stable Rust, GTK 3 development libraries, libxdo-dev, libayatana-appindicator3-dev, binutils, rpm, dpkg, squashfs-tools, file and curl, run

```sh
cargo test --locked --workspace
cargo build --locked --release -p proxyspot-ui -p proxyspot-daemon
bash packaging/linux/build.sh
```

The script builds for the current CPU and downloads a checksum-pinned AppImage runtime. See [Linux CI](.github/workflows/linux.yml) for dependencies and the isolated network and dashboard tests. The network test uses a virtual Ethernet connection and a loopback HTTP proxy. A real Wi-Fi radio and phone are still needed to verify over-the-air operation.

## Building Windows from source

```powershell
# Run unit tests
cargo test --workspace

# Build standalone ProxySpot.exe (embeds wintun.dll for current arch)
cargo build -p proxyspot-ui --release

# Build ProxySpot-Setup.exe with ProxySpot.exe embedded inside
$env:PROXYSPOT_EMBED_EXE = (Resolve-Path "target\release\proxyspot-ui.exe").Path
cargo build -p proxyspot-setup --release
```
