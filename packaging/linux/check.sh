#!/bin/bash
# Called only inside an isolated mount and network namespace on the Linux CI VM.
set -euo pipefail
[[ $(readlink /proc/self/ns/net) != "$(readlink /proc/1/ns/net)" ]]
mount -t sysfs sysfs /sys
mkdir -p /run/proxyspot
mount -t tmpfs tmpfs /run/proxyspot
network=crates/proxyspot-ap/src/linux-network.sh
export STATE_DIRECTORY=/run/proxyspot
umask 077
target/release/proxyspot-daemon &
daemon=$!
for _ in {1..50}; do [[ -S /run/proxyspot/control.sock ]] && break; sleep .1; done
python3 - <<'PY'
import json,os,socket
path="/run/proxyspot/control.sock"
assert os.stat(path).st_mode & 0o777 == 0o660
with socket.socket(socket.AF_UNIX) as client:
    client.connect(path)
    client.sendall(b'"GetStatus"\n')
    status=json.loads(client.makefile().readline())["Status"]
    assert status["state"]=="Stopped"
    print("Service IPC passed")
PY
kill -TERM "$daemon"
wait "$daemon"
ip link set lo up
ip netns add phone
trap 'ip netns del phone; kill ${engine:-} ${server:-} 2>/dev/null || true' EXIT
ip link add wlan-test type veth peer name client netns phone
ip addr add 10.88.0.1/24 dev wlan-test
ip link set wlan-test up
ip netns exec phone ip link set lo up
ip netns exec phone ip addr add 10.88.0.10/24 dev client
ip netns exec phone ip link set client up
ip netns exec phone ip route add default via 10.88.0.1
ip link add uplink type dummy
echo 1 >/proc/sys/net/ipv6/conf/uplink/disable_ipv6
ip link set uplink up
ip addr add 192.0.2.1/24 dev uplink
ip route add default dev uplink
# Start a loopback CONNECT proxy with no external network access.
python3 -u - <<'PY' &
import socket
with socket.create_server(("127.0.0.1",38888)) as server:
    open("/run/proxyspot/ready","w").close()
    while True:
        conn,_=server.accept()
        with conn:
            buf=b""
            while not buf.endswith(b"\r\n\r\n"):
                data=conn.recv(2048)
                if not data: break
                buf+=data
            if not buf: continue
            print(buf.splitlines()[0])
            assert buf.startswith(b"CONNECT site.test:443 ")
            conn.sendall(b"HTTP/1.1 200 OK\r\n\r\n")
            assert conn.recv(100)==b"ping"
            conn.sendall(b"via proxy")
PY
server=$!
for _ in {1..50}; do [[ -f /run/proxyspot/ready ]] && break; sleep .1; done
target/release/examples/linux_probe &
engine=$!
for _ in {1..50}; do [[ -d /sys/class/net/pstun0 ]] && break; sleep .1; done
ip link show pstun0
bash "$network" test-route wlan-test
kill -0 "$(cat /run/proxyspot/dhcp.pid)"
ip route get 198.18.0.2 | grep -w uplink
ip netns exec phone python3 - <<'PY'
import socket
s=socket.socket(socket.AF_INET,socket.SOCK_DGRAM)
s.settimeout(5)
s.sendto(bytes.fromhex("123401000001000000000000047369746504746573740000010001"),("198.18.0.2",53))
answer,_=s.recvfrom(512)
ip=socket.inet_ntoa(answer[-4:])
assert ip.startswith(("198.18.","198.19.")),ip
with socket.create_connection((ip,443),5) as c:
    c.sendall(b"ping")
    assert c.recv(100)==b"via proxy"
print("Linux client DNS and CONNECT passed",ip)
PY
kill "$engine"
wait "$engine" || true
unset engine
# A vanished TUN must not let client packets fall through to the main route.
before=$(cat /sys/class/net/uplink/statistics/tx_packets)
ip netns exec phone python3 -c 'import socket;socket.socket(2,2).sendto(b"test",("203.0.113.1",9000))'
sleep .2
[[ $(cat /sys/class/net/uplink/statistics/tx_packets) == "$before" ]]
bash "$network" stop
if ip rule | grep -q '^10588:' || nft list table inet proxyspot 2>/dev/null; then exit 1; fi
echo "Fallback blocked and routing resources cleaned up"
