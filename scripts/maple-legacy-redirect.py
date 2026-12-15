#!/usr/bin/env python3
"""Legacy-entry redirect shim for the MapleStory web client on node04 (TODO 07-1/07-2 transition).

`http://<node04>:8000/` was the pre-migration Docker html-server address. The host-direct
`maple-web` pod keeps that port bound so the old bookmark stays reachable, but the static
server cannot answer the same-origin `/ws` and `/assets-ws` upgrades the WASM client derives
from window.location (config.json SameOriginRouter=true): the login screen boots and then
silently fails to connect. This shim owns :8000 instead and 302-redirects every request
(path + query preserved) to the Router's zero-config LAN alias `http://192.168.31.57/maple/`,
which serves the client AND both WS bridges. The static container moved to :8001 behind the
unchanged `maple-web:8000` Service (targetPort 8001), so the Router's `/maple/` backend is
untouched. Installed on the node04 host rootfs as /usr/local/bin/maple-legacy-redirect.

Pure-functional: one selectors loop over accepted sockets, no threads, no classes.
The redirect base is fixed by the operator flag; the request Host header is never reflected.
"""
import argparse
import selectors
import socket
import sys
import time
from urllib.parse import urlsplit

MAX_REQUEST = 64 * 1024
CONN_DEADLINE_S = 5.0
HEALTH_PATH = "/healthz"


def redirect_location(base: str, raw_target: str) -> str:
    """Map an HTTP request-target onto `<base>`; query is preserved, host is never reflected."""
    target = raw_target if raw_target.startswith("/") else urlsplit(raw_target).path or "/"
    if any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in target):
        target = "/"
    return base + target


def build_response(status_line: str, headers: list[tuple[str, str]], body: bytes = b"") -> bytes:
    head = f"HTTP/1.1 {status_line}\r\n" + "".join(f"{k}: {v}\r\n" for k, v in headers)
    return head.encode("ascii") + f"Content-Length: {len(body)}\r\n\r\n".encode("ascii") + body


def response_for(method: str, target: str, base: str) -> tuple[bytes, str]:
    if target.split("?", 1)[0] == HEALTH_PATH:
        return build_response("200 OK", [("Content-Type", "text/plain"), ("Connection", "close")], b"ok\n"), "200 (health)"
    location = redirect_location(base, target)
    resp = build_response("302 Found", [("Location", location), ("Cache-Control", "no-store"), ("Connection", "close")])
    return resp, location


def parse_request(buf: bytes) -> tuple[str, str] | None:
    line = buf.split(b"\r\n", 1)[0].decode("latin-1", "replace")
    parts = line.split(" ")
    if len(parts) < 2:
        return None
    return parts[0], parts[1]


def handle(conn: socket.socket, peer: str, base: str, buf: bytes) -> tuple[bytes, bool]:
    """Consume what arrived; return (leftover, done). Sends exactly one response then closes."""
    if b"\r\n\r\n" not in buf and b"\n" not in buf:
        return buf, False
    parsed = parse_request(buf)
    if parsed is None:
        conn.sendall(build_response("400 Bad Request", [("Connection", "close")]))
        return b"", True
    resp, where = response_for(parsed[0], parsed[1], base)
    conn.sendall(resp)
    print(f"{peer} {parsed[0]} {parsed[1]} -> {where}", flush=True)
    return b"", True


def serve(sock: socket.socket, base: str) -> None:
    sel = selectors.DefaultSelector()
    sel.register(sock, selectors.EVENT_READ, None)
    state: dict[int, tuple[socket.socket, bytes, float, str]] = {}
    while True:
        for key, _ in sel.select(timeout=1.0):
            if key.data is None:
                try:
                    conn, addr = sock.accept()
                except OSError:
                    continue
                conn.setblocking(False)
                state[conn.fileno()] = (conn, b"", time.monotonic() + CONN_DEADLINE_S, addr[0])
                sel.register(conn, selectors.EVENT_READ, conn.fileno())
                continue
            conn, buf, deadline, peer = state[key.data]
            try:
                chunk = conn.recv(MAX_REQUEST - len(buf)) if len(buf) < MAX_REQUEST else b""
                buf += chunk
                buf, done = handle(conn, peer, base, buf) if (chunk or buf) else (buf, chunk == b"")
                done = done or chunk == b"" or time.monotonic() > deadline or len(buf) >= MAX_REQUEST
            except (BlockingIOError, InterruptedError):
                continue
            except OSError:
                done = True
            if done:
                sel.unregister(conn)
                state.pop(key.data, None)
                conn.close()
            else:
                state[key.data] = (conn, buf, deadline, peer)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--port", type=int, default=8000)
    ap.add_argument("--bind", default="0.0.0.0")
    ap.add_argument("--base", default="http://192.168.31.57/maple", help="absolute Router base; trailing slash ignored")
    args = ap.parse_args()
    base = args.base.rstrip("/")
    if not base.startswith(("http://", "https://")):
        print(f"invalid --base {base!r}", file=sys.stderr)
        return 2
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sock.bind((args.bind, args.port))
    sock.listen(128)
    sock.setblocking(False)
    print(f"maple-legacy-redirect: {args.bind}:{args.port} -> {base}/ (health {HEALTH_PATH})", flush=True)
    serve(sock, base)
    return 0


if __name__ == "__main__":
    sys.exit(main())
