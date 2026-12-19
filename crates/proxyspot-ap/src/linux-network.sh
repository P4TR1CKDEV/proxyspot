#!/bin/bash
# Embedded by the Linux service. All user input arrives as argv or stdin.
set -Eeuo pipefail
umask 077
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
state=/run/proxyspot


stop() {
    rm -f -- pass
    if [[ -f connection ]]; then
        uuid=$(cat connection)
        if nmcli -g UUID connection show | grep -Fx "$uuid" >/dev/null; then
            nmcli -w 15 connection delete uuid "$uuid" || return 1
        elif ! nmcli -t general status >/dev/null; then
            echo "NetworkManager unavailable, keeping forwarding guard" >&2
            return 1
        fi
        rm -f -- connection
    fi
    if [[ -f dhcp.pid ]]; then
        pid=$(cat dhcp.pid)
        if [[ $pid =~ ^[0-9]+$ ]] && [[ -r /proc/$pid/cmdline ]] &&
            grep -Fqa -- "--dhcp-leasefile=$state/leases" "/proc/$pid/cmdline"; then
            kill "$pid" || true
        fi
        rm -f -- dhcp.pid leases
    fi
    if [[ -f interface ]]; then
        nic=$(cat interface)
        if [[ -f forwarding && -e /proc/sys/net/ipv4/conf/$nic/forwarding ]]; then
            cat forwarding >"/proc/sys/net/ipv4/conf/$nic/forwarding"
        fi
        if [[ -f rule ]]; then
            ip -4 rule del pref 10588 iif "$nic" table 45880 2>/dev/null || true
        fi
        ip -4 route del default dev pstun0 table 45880 2>/dev/null || true
        if [[ -f guard ]] && nft list table inet proxyspot >/dev/null 2>&1; then
            nft delete table inet proxyspot || return 1
        fi
        rm -f -- interface rule guard forwarding
    fi
}

guard() {
    if nft list table inet proxyspot >/dev/null 2>&1 || ip -4 rule show | grep -q '^10588:' ||
        [[ -n $(ip -4 route show table 45880 2>/dev/null || true) ]]; then
        echo "ProxySpot routing resources already in use" >&2
        return 1
    fi
    echo "$nic" >interface
    # Block fallback to the physical uplink even if the TUN or its route disappears.
    nft -f - <<EOF
table inet proxyspot {
    chain forward {
        type filter hook forward priority -10; policy accept;
        iifname "$nic" meta nfproto ipv6 drop
        iifname "$nic" ip saddr != 10.88.0.0/24 drop
        iifname "$nic" oifname != "pstun0" drop
        iifname "pstun0" oifname != "$nic" drop
        oifname "$nic" iifname != "pstun0" drop
    }
    chain input {
        type filter hook input priority -10; policy accept;
        iifname "$nic" udp sport 68 udp dport 67 accept
        iifname "$nic" drop
    }
}
EOF
    touch guard
}

route_clients() {
    cat "/proc/sys/net/ipv4/conf/$nic/forwarding" >forwarding
    echo 1 >"/proc/sys/net/ipv4/conf/$nic/forwarding"
    echo 1 >/proc/sys/net/ipv4/conf/pstun0/forwarding
    echo 2 >/proc/sys/net/ipv4/conf/pstun0/rp_filter
    ip -4 route add default dev pstun0 table 45880
    ip -4 rule add pref 10588 iif "$nic" table 45880
    touch rule
    ip -4 route get 198.18.0.2 from 10.88.0.10 iif "$nic" | grep -w pstun0 >/dev/null
}

start_dhcp() {
    # DHCP only. DNS packets go to the embedded FakeIP responder through pstun0.
    dnsmasq --conf-file=/dev/null --interface="$nic" --except-interface=lo --bind-interfaces \
        --port=0 --dhcp-authoritative --dhcp-range=10.88.0.10,10.88.0.250,255.255.255.0,1h \
        --dhcp-option=3,10.88.0.1 --dhcp-option=6,198.18.0.2 \
        --pid-file="$state/dhcp.pid" --dhcp-leasefile="$state/leases" --leasefile-ro --dhcp-script=/bin/true \
        --user=nobody
}

make_profile() {
    profile=(type wifi ifname "$nic" con-name "ProxySpot-$uuid" \
    connection.uuid "$uuid" connection.autoconnect no 802-11-wireless.ssid "$ssid" \
    802-11-wireless.mode ap 802-11-wireless.band bg \
    802-11-wireless-security.key-mgmt wpa-psk 802-11-wireless-security.proto rsn \
    802-11-wireless-security.psk-flags 2 ipv4.method "$method" ipv4.addresses 10.88.0.1/24 \
    ipv4.never-default yes ipv6.method disabled)
}

if [[ $1 == test-profile ]]; then
    nic=wlan0
    ssid="Test Hotspot"
    uuid=$(cat /proc/sys/kernel/random/uuid)
    method=$2
    make_profile
    nmcli --offline connection add "${profile[@]}"
    exit
fi
cd "$state"
if [[ $1 == stop ]]; then stop; exit; fi
nic=$2
[[ $nic =~ ^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,14}$ ]] || exit 1
trap 'trap - ERR; stop' ERR
if [[ $1 == test-route ]]; then
    guard
    route_clients
    start_dhcp
    exit
fi
[[ $1 == start ]]
IFS= read -r secret
printf '802-11-wireless-security.psk:%s\n' "$secret" >pass
unset secret
method=shared
if [[ $3 == proxy ]]; then
    method=manual
    guard
fi
uuid=$(cat /proc/sys/kernel/random/uuid)
ssid=$4
make_profile
echo "$uuid" >connection
nmcli -w 10 connection add save no "${profile[@]}"
nmcli -w 30 connection up uuid "$uuid" ifname "$nic" passwd-file "$state/pass"
rm -f -- pass
if [[ $3 == proxy ]]; then
    route_clients
    start_dhcp
fi
