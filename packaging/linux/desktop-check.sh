#!/bin/bash
set -euo pipefail
for mode in manual shared; do
    bash crates/proxyspot-ap/src/linux-network.sh test-profile "$mode" > /tmp/ap.nmconnection
    grep -Fx "mode=ap" /tmp/ap.nmconnection
    grep -Fx "method=$mode" /tmp/ap.nmconnection
done
# Confirm the packaged UI creates a real X11 window, using software rendering.
dpkg-deb -x dist/*.deb /tmp/desktop
export LIBGL_ALWAYS_SOFTWARE=1
export NO_AT_BRIDGE=1
xvfb-run -a dbus-run-session -- bash -ec '
    /tmp/desktop/usr/bin/proxyspot &
    pid=$!
    trap "kill $pid 2>/dev/null || true" EXIT
    for i in {1..40}; do
        kill -0 "$pid"
        if xwininfo -root -tree | grep -F "ProxySpot" >/dev/null; then echo "Dashboard opened"; exit 0; fi
        sleep .5
    done
    exit 1
'
