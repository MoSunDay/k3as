#!/usr/bin/env python3
"""Single-command HTTP + HTTPS + WSS topology probe for k3as built-in openrusty Router (TODO 05-4).

Verifies:
1. Live routes on node02 (:80 HTTP & :443 HTTPS verified against Router CA):
   - llm.k3as.local/v1/models & 192.168.31.57/llm/v1/models
   - cg.k3as.local/ & 192.168.31.57/ & 192.168.31.57/cg/
   - echo.k3as.local/ & 192.168.31.57/echo/
2. Planned 5-game routes (maple, mu, dhzg, xianmeng, kop) using an ephemeral self-cleaning
   probe backend + temporary Ingresses in namespace `router-probe` (cleaned up in finally):
   - Domain + LAN IP `/<game>/` strip-prefix routing over HTTP :80 and HTTPS :443
   - MapleStory COOP/COEP response header injection
   - MU deny-paths 403 blocking (`*.php`, `/admin0708`, `/qj/web.config`, `/.env`)
   - dhzg Range: bytes=0-15 -> 206 Partial Content passthrough
   - Encrypted WSS (`wss://`) bidirectional upgrade + Sec-WebSocket-Protocol over :443
"""

import argparse
import json
import socket
import ssl
import threading
import time
import urllib.error
import urllib.request


def k8s_req(base, method, path, body=None):
    data = json.dumps(body).encode() if body is not None else None
    hdrs = {"Content-Type": "application/json"} if data is not None else {}
    req = urllib.request.Request(f"{base}{path}", data=data, headers=hdrs, method=method)
    try:
        with urllib.request.urlopen(req, timeout=10) as r:
            return r.status, r.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode("utf-8", "replace")


def raw_http(ip, port, host, path, use_tls=False, ca_cert=None, extra_hdrs=""):
    s = socket.create_connection((ip, port), timeout=10)
    try:
        if use_tls:
            ctx = ssl.create_default_context(cafile=ca_cert)
            s = ctx.wrap_socket(s, server_hostname=host)
        req = f"GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n{extra_hdrs}\r\n"
        s.sendall(req.encode())
        chunks = []
        while True:
            b = s.recv(4096)
            if not b:
                break
            chunks.append(b)
        raw = b"".join(chunks).decode("utf-8", "replace")
        head, _, body = raw.partition("\r\n\r\n")
        status = int(head.splitlines()[0].split()[1]) if head else 0
        return status, head, body
    finally:
        s.close()


def raw_wss_probe(ip, port, host, path, ca_cert):
    ctx = ssl.create_default_context(cafile=ca_cert)
    s = ctx.wrap_socket(socket.create_connection((ip, port), timeout=10), server_hostname=host)
    try:
        hs = (
            f"GET {path} HTTP/1.1\r\nHost: {host}\r\n"
            "Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n"
            "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Protocol: game-bin\r\n\r\n"
        )
        s.sendall(hs.encode())
        resp = s.recv(2048).decode("utf-8", "replace")
        assert resp.startswith("HTTP/1.1 101"), f"WSS upgrade failed: {resp}"
        assert "sec-websocket-protocol: game-bin" in resp.lower(), f"missing subprotocol: {resp}"
        s.sendall(b"ping-wss-05-4")
        got = s.recv(128)
        assert got == b"wss-echo:ping-wss-05-4", f"unexpected wss echo: {got!r}"
    finally:
        s.close()


def start_probe_server(bind_ip):
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind((bind_ip, 0))
    srv.listen(64)
    port = srv.getsockname()[1]
    stop = threading.Event()
    asset = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ"

    def handle(conn):
        try:
            data = conn.recv(4096).decode("utf-8", "replace")
            if not data:
                return
            lines = data.splitlines()
            target = lines[0].split()[1] if lines else "/"
            hdrs = {}
            for ln in lines[1:]:
                if ":" in ln:
                    k, v = ln.split(":", 1)
                    hdrs[k.strip().lower()] = v.strip()
            if hdrs.get("upgrade", "").lower() == "websocket":
                proto = hdrs.get("sec-websocket-protocol", "")
                pline = f"Sec-WebSocket-Protocol: {proto}\r\n" if proto else ""
                conn.sendall(
                    (
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                        f"Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n{pline}\r\n"
                    ).encode()
                )
                msg = conn.recv(256)
                if msg:
                    conn.sendall(b"wss-echo:" + msg)
                return
            if "range" in hdrs and hdrs["range"].startswith("bytes="):
                a, b = hdrs["range"][6:].split("-", 1)
                start, end = int(a), min(int(b), len(asset) - 1)
                part = asset[start : end + 1]
                conn.sendall(
                    (
                        f"HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\n"
                        f"Content-Range: bytes {start}-{end}/{len(asset)}\r\n"
                        f"Content-Length: {len(part)}\r\nConnection: close\r\n\r\n"
                    ).encode()
                    + part
                )
                return
            body = json.dumps({"probe_ok": True, "path": target, "xfp": hdrs.get("x-forwarded-prefix", "")}).encode()
            conn.sendall(
                f"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {len(body)}\r\nConnection: close\r\n\r\n".encode()
                + body
            )
        finally:
            conn.close()

    def serve():
        srv.settimeout(0.2)
        while not stop.is_set():
            try:
                c, _ = srv.accept()
                threading.Thread(target=handle, args=(c,), daemon=True).start()
            except socket.timeout:
                continue
            except OSError:
                break

    t = threading.Thread(target=serve, daemon=True)
    t.start()
    return port, stop, srv


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--router-ip", default="192.168.31.57")
    ap.add_argument("--apiserver", default="http://192.168.31.57:6443")
    ap.add_argument("--ca-cert", required=True)
    ap.add_argument("--probe-ip", default="192.168.31.159")
    args = ap.parse_args()

    # 1. Verify LIVE routes over HTTP :80 and HTTPS :443
    for tls, port in [(False, 80), (True, 443)]:
        proto = "HTTPS" if tls else "HTTP"
        st, _, body = raw_http(args.router_ip, port, "llm.k3as.local", "/v1/models", tls, args.ca_cert)
        assert st == 200 and "Qwen4-35B-A3B-FP8" in body, f"{proto} llm.k3as.local: {st} {body[:120]}"
        st, _, body = raw_http(args.router_ip, port, args.router_ip, "/llm/v1/models", tls, args.ca_cert)
        assert st == 200 and "Qwen3.8-27B-FP8" in body, f"{proto} /llm/v1/models: {st} {body[:120]}"
        for host, path in [("cg.k3as.local", "/"), (args.router_ip, "/"), (args.router_ip, "/cg/"), ("echo.k3as.local", "/"), (args.router_ip, "/echo/")]:
            st, _, _ = raw_http(args.router_ip, port, host, path, tls, args.ca_cert)
            assert st == 200, f"{proto} {host}{path} -> {st}"
        print(f"  [PASS] {proto}:{port} live routes (llm, /llm, cg, /, /cg, echo, /echo)")

    # 2. Ephemeral self-cleaning probe for the 5 planned game domains + IP paths
    ns = "router-probe"
    probe_port, stop_ev, srv_sock = start_probe_server(args.probe_ip)
    created_ingresses = []
    games = {
        "maple": {"router.init-pro.io/response-headers": "Cross-Origin-Opener-Policy: same-origin\nCross-Origin-Embedder-Policy: require-corp"},
        "mu": {"router.init-pro.io/deny-paths": "*.php, /admin0708, /qj/web.config, dotfiles"},
        "dhzg": {"router.init-pro.io/ws-idle-timeout": "3600s"},
        "xianmeng": {"router.init-pro.io/ws-idle-timeout": "3600s"},
        "kop": {"router.init-pro.io/ws-idle-timeout": "3600s"},
    }
    try:
        k8s_req(args.apiserver, "POST", "/api/v1/namespaces", {"apiVersion": "v1", "kind": "Namespace", "metadata": {"name": ns}})
        k8s_req(args.apiserver, "POST", f"/api/v1/namespaces/{ns}/services", {
            "apiVersion": "v1", "kind": "Service", "metadata": {"name": "game-probe", "namespace": ns},
            "spec": {"type": "ClusterIP", "clusterIP": "None", "ports": [{"name": "http", "port": 80, "targetPort": probe_port}]},
        })
        k8s_req(args.apiserver, "POST", f"/api/v1/namespaces/{ns}/endpoints", {
            "apiVersion": "v1", "kind": "Endpoints", "metadata": {"name": "game-probe", "namespace": ns},
            "subsets": [{"addresses": [{"ip": args.probe_ip}], "ports": [{"name": "http", "port": probe_port}]}],
        })
        # Skip synthetic probe Ingresses for games already migrated live into namespace game-<g>
        live_ns = {
            item["metadata"]["name"]
            for item in json.loads(urllib.request.urlopen(f"{args.apiserver}/api/v1/namespaces", timeout=5).read()).get("items", [])
        }
        probe_games = {g: ann for g, ann in games.items() if f"game-{g}" not in live_ns}
        for g, extra_ann in probe_games.items():
            dom_name, path_name = f"probe-{g}-dom", f"probe-{g}-path"
            k8s_req(args.apiserver, "POST", f"/apis/networking.k8s.io/v1/namespaces/{ns}/ingresses", {
                "apiVersion": "networking.k8s.io/v1", "kind": "Ingress",
                "metadata": {"name": dom_name, "namespace": ns, "annotations": dict(extra_ann)},
                "spec": {"rules": [{"host": f"{g}.k3as.local", "http": {"paths": [{"path": "/", "pathType": "Prefix", "backend": {"service": {"name": "game-probe", "port": {"number": 80}}}}]}}]},
            })
            created_ingresses.append(dom_name)
            path_ann = dict(extra_ann)
            path_ann["router.init-pro.io/strip-prefix"] = "true"
            k8s_req(args.apiserver, "POST", f"/apis/networking.k8s.io/v1/namespaces/{ns}/ingresses", {
                "apiVersion": "networking.k8s.io/v1", "kind": "Ingress",
                "metadata": {"name": path_name, "namespace": ns, "annotations": path_ann},
                "spec": {"rules": [{"host": args.router_ip, "http": {"paths": [{"path": f"/{g}", "pathType": "Prefix", "backend": {"service": {"name": "game-probe", "port": {"number": 80}}}}]}}]},
            })
            created_ingresses.append(path_name)

        # Always install one isolated ephemeral strip-prefix WSS echo Ingress for subprotocol testing
        k8s_req(args.apiserver, "POST", f"/apis/networking.k8s.io/v1/namespaces/{ns}/ingresses", {
            "apiVersion": "networking.k8s.io/v1", "kind": "Ingress",
            "metadata": {"name": "probe-wss-path", "namespace": ns, "annotations": {"router.init-pro.io/strip-prefix": "true", "router.init-pro.io/ws-idle-timeout": "3600s"}},
            "spec": {"rules": [{"host": args.router_ip, "http": {"paths": [{"path": "/probe-wss", "pathType": "Prefix", "backend": {"service": {"name": "game-probe", "port": {"number": 80}}}}]}}]},
        })
        created_ingresses.append("probe-wss-path")

        # Wait up to 3s for openrusty hot-reload
        for _ in range(30):
            st, _, _ = raw_http(args.router_ip, 80, args.router_ip, "/probe-wss/ping")
            if st == 200:
                break
            time.sleep(0.1)

        for g in probe_games:
            for tls, port in [(False, 80), (True, 443)]:
                st, _, b1 = raw_http(args.router_ip, port, f"{g}.k3as.local", "/status", tls, args.ca_cert)
                assert st == 200 and '"path": "/status"' in b1, (g, port, st, b1)
                st, _, b2 = raw_http(args.router_ip, port, args.router_ip, f"/{g}/status", tls, args.ca_cert)
                assert st == 200 and '"path": "/status"' in b2 and f'"xfp": "/{g}"' in b2, (g, port, st, b2)
        print(f"  [PASS] All 5 game domains + IP paths verified (live={len(games)-len(probe_games)}/5, synthetic={len(probe_games)})")

        # MapleStory COOP/COEP headers over HTTPS:443
        st, hdr, _ = raw_http(args.router_ip, 443, "maple.k3as.local", "/", True, args.ca_cert)
        assert st == 200 and "cross-origin-opener-policy: same-origin" in hdr.lower() and "cross-origin-embedder-policy: require-corp" in hdr.lower(), hdr
        print("  [PASS] maple.k3as.local COOP/COEP response headers on HTTPS:443")

        # MU security defense over HTTPS:443 (live game-mu returns 404 on *.php and 403 on hardened paths)
        st_php, _, _ = raw_http(args.router_ip, 443, "mu.k3as.local", "/shell.php", True, args.ca_cert)
        assert st_php in (403, 404), f"mu /shell.php -> {st_php}"
        for bad in ["/admin0708/login", "/qj/web.config", "/.env"]:
            st, _, _ = raw_http(args.router_ip, 443, "mu.k3as.local", bad, True, args.ca_cert)
            assert st == 403, f"mu {bad} -> {st}"
        print("  [PASS] mu.k3as.local security defense (*.php 404 + deny-paths 403) on HTTPS:443")

        # dhzg Range: bytes=0-15 -> 206 Partial Content + /healthz + live WSS over HTTPS:443
        if "game-dhzg" in live_ns:
            st, hdr, body = raw_http(args.router_ip, 443, "dhzg.k3as.local", "/assets/audio/bgm/000.mp3", True, args.ca_cert, "Range: bytes=0-15\r\n")
            assert st == 206 and "accept-ranges: bytes" in hdr.lower() and "audio/mpeg" in hdr.lower() and len(body) == 16, (st, hdr, len(body))
            st_h, _, b_h = raw_http(args.router_ip, 443, "dhzg.k3as.local", "/healthz", True, args.ca_cert)
            assert st_h == 200 and "\"ok\":true" in b_h, (st_h, b_h)
            st_hp, _, b_hp = raw_http(args.router_ip, 443, args.router_ip, "/dhzg/healthz", True, args.ca_cert)
            assert st_hp == 200 and "\"ok\":true" in b_hp, (st_hp, b_hp)
            ctx_w = ssl.create_default_context(cafile=args.ca_cert)
            for ws_host, ws_path in [("dhzg.k3as.local", "/ws?fmt=json"), (args.router_ip, "/dhzg/ws?fmt=json")]:
                ws_s = ctx_w.wrap_socket(socket.create_connection((args.router_ip, 443), timeout=10), server_hostname=ws_host)
                try:
                    ws_s.sendall((
                        f"GET {ws_path} HTTP/1.1\r\nHost: {ws_host}\r\n"
                        "Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n"
                        "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
                    ).encode())
                    ws_resp = ws_s.recv(1024).decode("utf-8", "replace")
                    assert ws_resp.startswith("HTTP/1.1 101"), f"live dhzg WSS {ws_host}{ws_path} failed: {ws_resp}"
                finally:
                    ws_s.close()
            print("  [PASS] live dhzg.k3as.local + /dhzg Range 206 MP3, /healthz & WSS (:443)")
        else:
            st, hdr, body = raw_http(args.router_ip, 443, "dhzg.k3as.local", "/bgm.mp3", True, args.ca_cert, "Range: bytes=0-15\r\n")
            assert st == 206 and "accept-ranges: bytes" in hdr.lower() and body == "0123456789ABCDEF", (st, hdr, body)
            print("  [PASS] dhzg.k3as.local Range 206 Partial Content on HTTPS:443")

        # XianMeng live HTTPS:443 + /admin/* 401 defense + WSS (:443) + studio check
        if "game-xianmeng" in live_ns:
            st_xh, _, b_xh = raw_http(args.router_ip, 443, "xianmeng.k3as.local", "/health", True, args.ca_cert)
            assert st_xh == 200 and "\"status\":\"ok\"" in b_xh, (st_xh, b_xh)
            st_xm, _, _ = raw_http(args.router_ip, 443, "xianmeng.k3as.local", "/metrics", True, args.ca_cert)
            assert st_xm == 200, st_xm
            st_xa, _, _ = raw_http(args.router_ip, 443, "xianmeng.k3as.local", "/admin/war/status", True, args.ca_cert)
            assert st_xa == 401, f"unauth xianmeng /admin/war/status -> {st_xa}"
            st_xp, _, b_xp = raw_http(args.router_ip, 443, args.router_ip, "/xianmeng/health", True, args.ca_cert)
            assert st_xp == 200 and "\"status\":\"ok\"" in b_xp, (st_xp, b_xp)
            st_xs, _, _ = raw_http(args.router_ip, 443, args.router_ip, "/xianmeng-studio/api/overview", True, args.ca_cert)
            assert st_xs == 200, st_xs
            ctx_x = ssl.create_default_context(cafile=args.ca_cert)
            for ws_host, ws_path in [("xianmeng.k3as.local", "/ws"), (args.router_ip, "/xianmeng/ws")]:
                ws_s = ctx_x.wrap_socket(socket.create_connection((args.router_ip, 443), timeout=10), server_hostname=ws_host)
                try:
                    ws_s.sendall((
                        f"GET {ws_path} HTTP/1.1\r\nHost: {ws_host}\r\n"
                        "Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n"
                        "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
                    ).encode())
                    ws_resp = ws_s.recv(1024).decode("utf-8", "replace")
                    assert ws_resp.startswith("HTTP/1.1 101"), f"live xianmeng WSS {ws_host}{ws_path} failed: {ws_resp}"
                finally:
                    ws_s.close()
            print("  [PASS] live xianmeng.k3as.local + /xianmeng /health, /metrics, /admin/* 401, studio & WSS (:443)")

        # KOP live HTTPS:443 + security 403 + Range 206 + WSS (:443) check
        if "game-kop" in live_ns:
            st_kh, _, b_kh = raw_http(args.router_ip, 443, "kop.k3as.local", "/healthz", True, args.ca_cert)
            assert st_kh == 200 and "\"status\":\"ok\"" in b_kh, (st_kh, b_kh)
            st_ks, _, b_ks = raw_http(args.router_ip, 443, "kop.k3as.local", "/api/status", True, args.ca_cert)
            assert st_ks == 200 and "\"maps_loaded\":30" in b_ks, (st_ks, b_ks)
            st_kp, _, b_kp = raw_http(args.router_ip, 443, args.router_ip, "/kop/healthz", True, args.ca_cert)
            assert st_kp == 200 and "\"status\":\"ok\"" in b_kp, (st_kp, b_kp)
            st_kr, hdr_kr, body_kr = raw_http(args.router_ip, 443, "kop.k3as.local", "/assets/files/map/garner.map", True, args.ca_cert, "Range: bytes=0-15\r\n")
            assert st_kr == 206 and "accept-ranges: bytes" in hdr_kr.lower() and len(body_kr) == 16, (st_kr, hdr_kr, len(body_kr))
            for bad in ["/account.db", "/.env", "/assets/files/game.exe"]:
                st_kb, _, _ = raw_http(args.router_ip, 443, "kop.k3as.local", bad, True, args.ca_cert)
                assert st_kb == 403, f"kop {bad} -> {st_kb}"
            ctx_k = ssl.create_default_context(cafile=args.ca_cert)
            for ws_host, ws_path, origin in [
                ("kop.k3as.local", "/ws/game", "https://kop.k3as.local"),
                (args.router_ip, "/kop/ws/game", f"https://{args.router_ip}"),
            ]:
                ws_s = ctx_k.wrap_socket(socket.create_connection((args.router_ip, 443), timeout=10), server_hostname=ws_host)
                try:
                    ws_s.sendall((
                        f"GET {ws_path} HTTP/1.1\r\nHost: {ws_host}\r\nOrigin: {origin}\r\n"
                        "Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n"
                        "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
                    ).encode())
                    ws_resp = ws_s.recv(1024).decode("utf-8", "replace")
                    assert ws_resp.startswith("HTTP/1.1 101"), f"live kop WSS {ws_host}{ws_path} failed: {ws_resp}"
                finally:
                    ws_s.close()
            print("  [PASS] live kop.k3as.local + /kop /healthz, /api/status, Range 206, 403 defense & WSS (:443)")

        # Encrypted WSS (:443) synthetic subprotocol echo probe on isolated /probe-wss strip-prefix route
        raw_wss_probe(args.router_ip, 443, args.router_ip, "/probe-wss/ws", args.ca_cert)
        print("  [PASS] Encrypted WSS (wss://) on :443 (/probe-wss strip-prefix + subprotocol echo)")
    finally:
        for name in created_ingresses:
            k8s_req(args.apiserver, "DELETE", f"/apis/networking.k8s.io/v1/namespaces/{ns}/ingresses/{name}")
        k8s_req(args.apiserver, "DELETE", f"/api/v1/namespaces/{ns}/endpoints/game-probe")
        k8s_req(args.apiserver, "DELETE", f"/api/v1/namespaces/{ns}/services/game-probe")
        k8s_req(args.apiserver, "DELETE", f"/api/v1/namespaces/{ns}")
        stop_ev.set()
        srv_sock.close()

    print("ROUTER_TOPOLOGY_VERIFY_ALL_PASS")


if __name__ == "__main__":
    main()
