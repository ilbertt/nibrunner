ip link set lo up
sysctl -qw net.ipv4.conf.nbr0.route_localnet=1
ip route add 1.1.1.1/32 via 203.0.113.2
ip addr add 10.201.0.5/30 dev uplink
ip -n "$server" addr add 10.201.0.6/30 dev eth0
ip -n "$guest" addr add 10.201.0.6/32 dev eth0

python3 - "$guest" <<'PY'
import errno
import json
import os
import socket
import subprocess
import sys

echo = subprocess.run(
    ["nft", "-j", "-e", "-f", "-"], input=os.environ["RULES"],
    text=True, check=True, stdout=subprocess.PIPE,
).stdout
installed = subprocess.check_output(["nft", "-j", "list ruleset ip; list ruleset ip6"], text=True)
print(json.dumps([echo, installed]))

host, port = os.environ["RELAY"].split(":")
with open("/proc/self/ns/net", "rb") as router, open(f"/run/netns/{sys.argv[1]}", "rb") as guest:
    def endpoint(kind, namespace=router, family=socket.AF_INET):
        os.setns(namespace.fileno(), os.CLONE_NEWNET)
        try:
            sock = socket.socket(family, kind)
            sock.settimeout(1)
            return sock
        finally:
            os.setns(router.fileno(), os.CLONE_NEWNET)

    with endpoint(socket.SOCK_DGRAM) as udp, endpoint(socket.SOCK_STREAM) as tcp:
        udp.bind((host, int(port)))
        tcp.bind((host, int(port)))
        tcp.listen()
        with endpoint(socket.SOCK_DGRAM, guest) as client:
            client.connect(("1.1.1.1", 53))
            client.send(b"query")
            packet, peer = udp.recvfrom(64)
            assert (packet, peer[0]) == (b"query", "10.201.0.2")
            udp.sendto(b"response", peer)
            assert client.recv(64) == b"response"
        with endpoint(socket.SOCK_STREAM, guest) as client:
            client.connect(("1.0.0.1", 53))
            conn, peer = tcp.accept()
            with conn:
                assert peer[0] == "10.201.0.2"
                conn.sendall(b"response")
                assert client.recv(64) == b"response"

        def denied(destination, local=None, family=socket.AF_INET):
            with endpoint(socket.SOCK_DGRAM, guest, family) as client:
                if local is not None:
                    client.bind((local, 0))
                client.connect(destination)
                client.send(b"forbidden")
                try:
                    client.recv(64)
                except OSError as error:
                    assert error.errno == errno.ECONNREFUSED, (destination, error)
                else:
                    raise AssertionError(f"{destination} was not rejected")

        if os.environ["DENY_ALL_UDP"] == "1":
            denied(("203.0.113.2", 53))
            denied(("1.1.1.1", 54))
            denied(("2001:db8:2::2", 53), family=socket.AF_INET6)
        denied(("10.201.0.1", 1053))
        # A guest may route loopback to itself; in either case the host listener must not see it.
        with endpoint(socket.SOCK_DGRAM, guest) as direct:
            direct.sendto(b"not a redirect", (host, int(port)))
            try:
                udp.recvfrom(64)
            except TimeoutError:
                pass
            else:
                raise AssertionError("an unredirected packet reached the host relay")
        with endpoint(socket.SOCK_DGRAM, guest) as spoofed:
            spoofed.bind(("10.201.0.6", 0))
            spoofed.sendto(b"not this TAP's guest", ("1.1.1.1", 53))
            try:
                udp.recvfrom(64)
            except TimeoutError:
                pass
            else:
                raise AssertionError("a packet using the wrong TAP's address reached the relay")
PY
