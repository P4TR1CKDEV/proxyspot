#!/bin/sh
set -eu
if [ "$(id -u)" != 0 ]; then echo 'Run the service installer with sudo.' >&2; exit 1; fi
cd "$(dirname "$0")"
getent group proxyspot >/dev/null || groupadd --system proxyspot
install -Dm755 usr/lib/proxyspot/proxyspot-daemon /usr/lib/proxyspot/proxyspot-daemon
install -Dm644 usr/lib/systemd/system/proxyspot.service /etc/systemd/system/proxyspot.service
systemctl daemon-reload
systemctl enable proxyspot.service
systemctl restart proxyspot.service
echo 'Add your trusted desktop user with sudo usermod -aG proxyspot USERNAME, then log out and back in.'
