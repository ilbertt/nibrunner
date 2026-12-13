guest=tcp-egress-guest-$$
server=tcp-egress-server-$$
trap 'ip netns del "$guest"; ip netns del "$server"' EXIT
ip netns add "$guest"
ip netns add "$server"
ip link add nbr0 type veth peer name eth0 netns "$guest"
ip link add uplink type veth peer name eth0 netns "$server"
ip link set nbr0 address 02:00:00:00:00:01
ip -n "$guest" link set eth0 address 02:00:00:00:00:02
ip addr add 10.201.0.1/30 dev nbr0
ip addr add 2001:db8:1::1/64 dev nbr0 nodad
ip addr add 203.0.113.1/30 dev uplink
ip addr add 2001:db8:2::1/64 dev uplink nodad
ip link set nbr0 up
ip link set uplink up
ip -n "$guest" link set eth0 up
ip -n "$server" link set eth0 up
ip -n "$guest" addr add 10.201.0.2/30 dev eth0
ip -n "$guest" addr add 2001:db8:1::2/64 dev eth0 nodad
ip -n "$server" addr add 203.0.113.2/30 dev eth0
ip -n "$server" addr add 2001:db8:2::2/64 dev eth0 nodad
# The router's guest-input rule would reject IPv6 neighbour discovery.
ip -n "$guest" -6 neigh replace 2001:db8:1::1 lladdr 02:00:00:00:00:01 nud permanent dev eth0
ip -6 neigh replace 2001:db8:1::2 lladdr 02:00:00:00:00:02 nud permanent dev nbr0
ip -n "$guest" route add default via 10.201.0.1
ip -n "$guest" -6 route add default via 2001:db8:1::1
ip -n "$server" route add 10.201.0.0/30 via 203.0.113.1
ip -n "$server" -6 route add 2001:db8:1::/64 via 2001:db8:2::1
sysctl -qw net.ipv4.ip_forward=1 net.ipv6.conf.all.forwarding=1

python3 - "$guest" "$server" <<'PY'
import errno
import json
import os
import socket
import subprocess
import sys
from contextlib import ExitStack


def install(name):
    echo = subprocess.run(
        ["nft", "-j", "-e", "-f", "-"], input=os.environ[name], text=True, check=True, stdout=subprocess.PIPE
    ).stdout
    installed = subprocess.check_output(["nft", "-j", "list ruleset ip; list ruleset ip6"], text=True)
    print(json.dumps([echo, installed]))


def exercise(family, guest_addr, server_addr):
    with ExitStack() as stack:
        router = stack.enter_context(open("/proc/self/ns/net", "rb"))
        guest, server = [
            stack.enter_context(open(f"/run/netns/{name}", "rb")) for name in sys.argv[1:]
        ]

        def endpoint(namespace, kind=socket.SOCK_STREAM):
            # Sockets keep the namespace in which they were created.
            os.setns(namespace.fileno(), os.CLONE_NEWNET)
            try:
                sock = stack.enter_context(socket.socket(family, kind))
                sock.settimeout(3)
                return sock
            finally:
                os.setns(router.fileno(), os.CLONE_NEWNET)

        listeners = {}
        for port in (8080, 8081, 8082, 8083, 8085, 8086):
            listeners[port] = endpoint(server)
            listeners[port].bind((server_addr, port))
            listeners[port].listen()
        inbound = endpoint(guest)
        inbound.bind((guest_addr, 8090))
        inbound.listen()
        udp_listener = endpoint(server, socket.SOCK_DGRAM)
        udp_listener.bind((server_addr, 8080))

        def connect(namespace, port):
            client = endpoint(namespace)
            client.connect((server_addr, port))
            return client

        def allowed(namespace, port):
            with connect(namespace, port) as client, listeners[port].accept()[0] as peer:
                peer.sendall(b"ok")
                assert client.recv(2, socket.MSG_WAITALL) == b"ok"

        def denied(port):
            try:
                connect(guest, port)
            except OSError as error:
                assert error.errno == errno.ECONNREFUSED, (family, port, error)
            else:
                raise AssertionError(f"{family}: outbound TCP port {port} was accepted")

        def exceptions_survive(source_port):
            # An inbound client uses a denied port as its source, so the guest reply
            # has that denied port as its destination.
            with endpoint(server) as client:
                client.bind((server_addr, source_port))
                client.connect((guest_addr, 8090))
                with inbound.accept()[0] as peer:
                    peer.sendall(b"ok")
                    assert client.recv(2, socket.MSG_WAITALL) == b"ok"
            allowed(router, 8080)
            with endpoint(guest, socket.SOCK_DGRAM) as udp:
                udp.sendto(b"ok", (server_addr, 8080))
                assert udp_listener.recv(2) == b"ok"

        install("INITIAL")
        with connect(guest, 8080) as established, listeners[8080].accept()[0] as peer:
            peer.sendall(b"ok")
            assert established.recv(2, socket.MSG_WAITALL) == b"ok"
            install("SELECTED")
            try:
                established.sendall(b"next")
                established.recv(1)
            except OSError as error:
                assert error.errno == errno.ECONNRESET, error
            else:
                raise AssertionError(f"{family}: an established denied flow was not reset")
        for port in (8080, 8082, 8083, 8085):
            denied(port)
        for port in (8081, 8086):
            allowed(guest, port)
        exceptions_survive(8084)

        install("ALL_TCP")
        denied(8081)
        exceptions_survive(8087)


exercise(socket.AF_INET, "10.201.0.2", "203.0.113.2")
exercise(socket.AF_INET6, "2001:db8:1::2", "2001:db8:2::2")
PY
