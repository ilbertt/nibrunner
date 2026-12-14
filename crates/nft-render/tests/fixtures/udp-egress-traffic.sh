python3 - "$guest" "$server" <<'PY'
import os
import socket
import subprocess
import sys
from contextlib import ExitStack
from typing import BinaryIO


def install(name: str) -> None:
    subprocess.run(["nft", "-f", "-"], input=os.environ[name], text=True, check=True, timeout=5)


def exercise(family: socket.AddressFamily, guest_addr: str, server_addr: str) -> None:
    with ExitStack() as stack:
        router = stack.enter_context(open("/proc/self/ns/net", "rb"))
        guest, server = [
            stack.enter_context(open(f"/run/netns/{name}", "rb")) for name in sys.argv[1:]
        ]

        def endpoint(namespace: BinaryIO, kind: socket.SocketKind = socket.SOCK_DGRAM) -> socket.socket:
            os.setns(namespace.fileno(), os.CLONE_NEWNET)
            try:
                sock = stack.enter_context(socket.socket(family, kind))
                sock.settimeout(3)
                return sock
            finally:
                os.setns(router.fileno(), os.CLONE_NEWNET)

        listeners = {}
        for port in range(8079, 8086):
            listeners[port] = endpoint(server)
            listeners[port].bind((server_addr, port))
        inbound = endpoint(guest)
        inbound.bind((guest_addr, 8090))
        tcp_listener = endpoint(server, socket.SOCK_STREAM)
        tcp_listener.bind((server_addr, 8080))
        tcp_listener.listen()

        def guest_udp() -> socket.socket:
            client = endpoint(guest)
            client.bind((guest_addr, 0))
            return client

        def udp_round_trip(client: socket.socket, port: int, payload: bytes) -> None:
            listener = listeners[port]
            client.sendto(payload, (server_addr, port))
            request, peer = listener.recvfrom(64)
            assert request == payload, (family, port, request)
            listener.sendto(b"reply", peer)
            assert client.recv(64) == b"reply", (family, port)

        def denied(client: socket.socket, port: int, phase: str) -> None:
            listener = listeners[port]
            client.sendto(phase.encode(), (server_addr, port))
            listener.settimeout(0.35)
            try:
                payload, peer = listener.recvfrom(64)
            except TimeoutError:
                return
            finally:
                listener.settimeout(3)
            raise AssertionError(f"{family.name} {phase}: UDP port {port} received {payload!r} from {peer}")

        def exceptions_survive(inbound_source_port: int) -> None:
            with endpoint(guest, socket.SOCK_STREAM) as tcp:
                tcp.connect((server_addr, 8080))
                with tcp_listener.accept()[0] as peer:
                    peer.sendall(b"ok")
                    assert tcp.recv(2, socket.MSG_WAITALL) == b"ok"

            udp_round_trip(endpoint(router), 8080, b"host UDP")

            # The guest's reply has the server's denied source port as its destination.
            origin = listeners[inbound_source_port]
            origin.sendto(b"inbound UDP", (guest_addr, 8090))
            request, peer = inbound.recvfrom(64)
            assert request == b"inbound UDP", (family, inbound_source_port)
            assert peer[1] == inbound_source_port, (family, peer)
            inbound.sendto(b"reply", peer)
            assert origin.recv(64) == b"reply", (family, inbound_source_port)

        install("INITIAL")
        established = guest_udp()
        for port in listeners:
            udp_round_trip(established, port, b"empty UDP policy")

        install("SELECTED")
        denied(established, 8080, "established after replacement")
        for port in (8080, 8082, 8083, 8084):
            denied(guest_udp(), port, "new under selected policy")
        for port in (8079, 8081, 8085):
            udp_round_trip(guest_udp(), port, b"adjacent allowed port")
        exceptions_survive(8082)

        install("ALL_UDP")
        denied(guest_udp(), 8081, "new under wildcard policy")
        exceptions_survive(8084)


exercise(socket.AF_INET, "10.201.0.2", "203.0.113.2")
exercise(socket.AF_INET6, "2001:db8:1::2", "2001:db8:2::2")
PY
