#!/bin/bash
set -euo pipefail
for mode in manual shared; do
    bash crates/proxyspot-ap/src/linux-network.sh test-profile "$mode" > /tmp/ap.nmconnection
    grep -Fx "mode=ap" /tmp/ap.nmconnection
    grep -Fx "method=$mode" /tmp/ap.nmconnection
done
# Confirm the packaged UI creates a real X11 window, using software rendering.
dpkg-deb -x dist/*.deb /tmp/desktop
export LANG=C.UTF-8
export LIBGL_ALWAYS_SOFTWARE=1
export NO_AT_BRIDGE=1
xvfb-run -a dbus-run-session -- bash -ec '
    /tmp/desktop/usr/bin/proxyspot &
    pid=$!
    trap "kill $pid 2>/dev/null || true" EXIT
    for i in {1..40}; do
        kill -0 "$pid"
        for id in $(xdotool search --onlyvisible --pid "$pid" 2>/dev/null || true); do
            width=$(xwininfo -id "$id" | awk "/Width:/ {print \$2}")
            if [[ $width -ge 700 ]]; then
                echo "Dashboard opened"
                xdotool getwindowname "$id"
                exit 0
            fi
        done
        sleep .5
    done
    xwininfo -root -tree
    cat /proc/$pid/wchan
    exit 1
'
