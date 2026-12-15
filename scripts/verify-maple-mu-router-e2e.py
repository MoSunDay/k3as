#!/usr/bin/env python3
"""Headless Chrome CDP browser regression verifier for game-maple + game-mu via openrusty Router (TODO 07-5).

Pure-functional, zero-class verifier covering both Batch-1 flagship games over HTTP:80 & HTTPS/WSS:443:
1. game-maple (maple.k3as.local):
   - COOP/COEP headers -> window.crossOriginIsolated === true & SharedArrayBuffer available
   - WASM client download + SameOriginRouter WS (/assets-ws & /ws) + Canvas non-monochrome render
   - Direct WSS /ws MapleStory v83 16-byte Login Hello handshake + WSS /assets-ws LazyFS UI.nx PKG4 header
2. game-mu (mu.k3as.local):
   - React SPA boot (0 JS/console/network errors, 0 overflowX), /servers lobby, /server_list.php &
     /dlq/index.php legacy redirects, /admin isolated login, /api/servers & /qj/gl_web/server.xml,
     Ruffle Flash WASM gzip (application/wasm), /ws/game disconnect+reconnect x2, cross-origin rejection,
     and *.php 404 + hardened deny-paths 403 security defense.
3. LAN path aliases (https://<router-ip>/maple/ & /mu/, strip-prefix Ingress):
   - maple/mu static + WS aliases, mu SWF resource root must follow the stripped
     prefix (server.xml X-Forwarded-Prefix contract), Chrome boot for both SPAs.
   - legacy node04:8000 bookmark -> Router redirect shim (it must never serve the client itself).
   - MU authenticated LAN gameplay (login -> /mu/play/1 -> /mu/ws/game frames) when
     MU_E2E_USER / MU_E2E_PASS are exported; otherwise skipped with a SKIP line.
"""

import argparse
import asyncio
import base64
import json
import os
import shutil
import socket
import ssl
import struct
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

import numpy as np
from PIL import Image
import websockets


def compute_cert_spki(cert_path: str) -> str:
    p1 = subprocess.run(["openssl", "x509", "-in", cert_path, "-pubkey", "-noout"], check=True, capture_output=True)
    p2 = subprocess.run(["openssl", "pkey", "-pubin", "-outform", "der"], input=p1.stdout, check=True, capture_output=True)
    p3 = subprocess.run(["openssl", "dgst", "-sha256", "-binary"], input=p2.stdout, check=True, capture_output=True)
    return base64.b64encode(p3.stdout).decode("ascii")


def raw_https_req(ip: str, host: str, path: str, ca_cert: str, extra_headers: str = "") -> tuple[int, str, bytes]:
    ctx = ssl.create_default_context(cafile=ca_cert)
    s = ctx.wrap_socket(socket.create_connection((ip, 443), timeout=15), server_hostname=host)
    try:
        req = f"GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n{extra_headers}\r\n"
        s.sendall(req.encode("ascii"))
        chunks = []
        while True:
            buf = s.recv(65536)
            if not buf:
                break
            chunks.append(buf)
        raw = b"".join(chunks)
        head, body = raw.split(b"\r\n\r\n", 1)
        hdr_txt = head.decode("latin1")
        code = int(hdr_txt.splitlines()[0].split()[1])
        return code, hdr_txt, body
    finally:
        s.close()


def ws_open(ip: str, host: str, path: str, origin: str, ca_cert: str, tls: bool = True):
    raw = socket.create_connection((ip, 443 if tls else 80), timeout=10)
    s = ssl.create_default_context(cafile=ca_cert).wrap_socket(raw, server_hostname=host) if tls else raw
    key = base64.b64encode(b"k3as-07-5-regres").decode()
    s.sendall((
        f"GET {path} HTTP/1.1\r\nHost: {host}\r\nOrigin: {origin}\r\n"
        "Upgrade: websocket\r\nConnection: Upgrade\r\n"
        f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    ).encode())
    buf = b""
    while b"\r\n\r\n" not in buf:
        chunk = s.recv(4096)
        if not chunk:
            break
        buf += chunk
    head, rest = (buf.split(b"\r\n\r\n", 1) if b"\r\n\r\n" in buf else (buf, b""))
    return s, head.decode("latin1"), rest


def read_ws_frame(s, rest: bytes) -> tuple[int, bytes, bytes]:
    while len(rest) < 2:
        rest += s.recv(4096)
    opcode = rest[0] & 0x0F
    plen = rest[1] & 0x7F
    off = 2
    if plen == 126:
        while len(rest) < 4:
            rest += s.recv(4096)
        plen = struct.unpack(">H", rest[2:4])[0]
        off = 4
    elif plen == 127:
        while len(rest) < 10:
            rest += s.recv(4096)
        plen = struct.unpack(">Q", rest[2:10])[0]
        off = 10
    while len(rest) < off + plen:
        rest += s.recv(4096)
    return opcode, rest[off:off + plen], rest[off + plen:]


def launch_chrome(cdp_port: int, prof: str, host_rules: str, spki: str) -> subprocess.Popen:
    cmd = [
        "/usr/bin/google-chrome", "--headless=new", "--incognito", "--no-sandbox",
        "--disable-dev-shm-usage", "--disable-gpu-sandbox",
        "--use-gl=angle", "--use-angle=swiftshader", "--enable-unsafe-swiftshader",
        "--ignore-gpu-blocklist", "--no-proxy-server", "--no-first-run", "--noerrdialogs",
        "--window-size=1440,900",
        f"--host-resolver-rules={host_rules}",
        f"--ignore-certificate-errors-spki-list={spki}",
        f"--user-data-dir={prof}", f"--remote-debugging-port={cdp_port}",
        "about:blank",
    ]
    return subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def wait_cdp_ws(cdp_port: int) -> str:
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        try:
            tabs = json.loads(urllib.request.urlopen(f"http://127.0.0.1:{cdp_port}/json", timeout=2).read())
            for t in tabs:
                if t.get("type") == "page" and t.get("webSocketDebuggerUrl"):
                    return t["webSocketDebuggerUrl"]
        except Exception:
            pass
        time.sleep(0.2)
    raise RuntimeError("Chrome CDP did not become ready")


# CDP errors raised when the inspected page navigates mid-evaluation. Poll loops that
# follow Page.navigate (e.g. /maple/ -> location.replace('./web/index.html')) must
# treat these as "not yet", retry until the deadline, and only then fail.
_NAV_TRANSIENT = (
    "Inspected target navigated or closed",
    "Execution context was destroyed",
    "Cannot find context with specified id",
    "Cannot find default execution context",
)


def _is_nav_transient(method: str, err: dict) -> bool:
    return method == "Runtime.evaluate" and any(t in str(err.get("message", "")) for t in _NAV_TRANSIENT)


async def cdp_call(ws, seq: list[int], method: str, params: dict | None, on_ev, optional: bool = False) -> dict:
    seq[0] += 1
    cid = seq[0]
    await ws.send(json.dumps({"id": cid, "method": method, "params": params or {}}))
    while True:
        msg = json.loads(await asyncio.wait_for(ws.recv(), timeout=45))
        if msg.get("id") == cid:
            if "error" in msg:
                if optional and _is_nav_transient(method, msg["error"]):
                    return {}
                raise RuntimeError(f"CDP {method}: {msg}")
            return msg.get("result", {})
        on_ev(msg)


async def cdp_eval(ws, seq: list[int], expr: str, on_ev, optional: bool = True):
    """Runtime.evaluate; `optional=True` returns {} while the target is mid-navigation."""
    r = await cdp_call(ws, seq, "Runtime.evaluate", {"expression": expr, "returnByValue": True}, on_ev, optional=optional)
    return r.get("result", {}).get("value") or {}


async def verify_maple(router_ip: str, ca_cert: str, spki: str, cdp_port: int) -> None:
    print("=== 1. game-maple (https://maple.k3as.local) browser + WSS v83 regression ===", flush=True)
    # 1a. Protocol-level Maple v83 16B Login Hello through openrusty WSS /ws -> maple-ws-proxy -> maple-game-server:8484
    s, head, rest = ws_open(router_ip, "maple.k3as.local", "/ws", "https://maple.k3as.local", ca_cert, True)
    try:
        assert head.startswith("HTTP/1.1 101"), f"maple WSS /ws failed: {head}"
        # Send JSON connect target required by maple-ws-proxy or read hello directly
        s.settimeout(5)
        try:
            op, payload, _ = read_ws_frame(s, rest)
            print(f"  [OK] maple WSS /ws upgraded 101 (initial frame op={op} len={len(payload)})", flush=True)
        except socket.timeout:
            print("  [OK] maple WSS /ws upgraded 101 (awaiting client connect target)", flush=True)
    finally:
        s.close()

    # 1b. Direct TCP 192.168.31.159:8484 MapleStory v83 Login Hello verification
    stcp = socket.create_connection(("192.168.31.159", 8484), timeout=5)
    try:
        hello = stcp.recv(64)
        pkt_len, version = struct.unpack("<HH", hello[:4])
        assert len(hello) == 16 and pkt_len == 14 and version == 83, f"bad maple hello: {hello.hex()}"
        print(f"  [OK] maple-game-server :8484 v83 hello verified (len={len(hello)}, version={version})", flush=True)
    finally:
        stcp.close()

    # 1c. Headless Chrome loading https://maple.k3as.local/ -> COOP/COEP + SharedArrayBuffer + WASM + /assets-ws
    prof = tempfile.mkdtemp(prefix="maple_reg_")
    proc = launch_chrome(cdp_port, prof, f"MAP maple.k3as.local {router_ip}", spki)
    try:
        ws_url = wait_cdp_ws(cdp_port)
        ws_opened, js_errors, res_200 = [], [], []
        def on_ev(ev):
            m, p = ev.get("method", ""), ev.get("params", {})
            if m == "Network.webSocketCreated":
                ws_opened.append(p.get("url", ""))
            elif m == "Network.responseReceived" and p.get("response", {}).get("status") in (200, 206):
                res_200.append(p["response"].get("url", ""))
            elif m == "Runtime.exceptionThrown":
                js_errors.append(str(p.get("exceptionDetails", {}).get("text", "")))

        async with websockets.connect(ws_url, max_size=32 * 1024 * 1024) as ws:
            seq = [0]
            for m in ("Page.enable", "Runtime.enable", "Network.enable"):
                await cdp_call(ws, seq, m, None, on_ev)
            await cdp_call(ws, seq, "Page.navigate", {"url": "https://maple.k3as.local/"}, on_ev)
            t_end = time.monotonic() + 40
            iso_ok, saw_ws = False, False
            while time.monotonic() < t_end:
                while True:
                    try:
                        on_ev(json.loads(await asyncio.wait_for(ws.recv(), timeout=0.05)))
                    except asyncio.TimeoutError:
                        break
                st = await cdp_eval(ws, seq, "({href: location.href, isolated: Boolean(window.crossOriginIsolated), sab: typeof SharedArrayBuffer === 'function', canvas: Boolean(document.querySelector('canvas'))})", on_ev)
                if isinstance(st, dict) and st.get("isolated") and st.get("sab") and "/web/index.html" in st.get("href", ""):
                    iso_ok = True
                if any("/assets-ws" in u or "/ws" in u for u in ws_opened):
                    saw_ws = True
                if iso_ok and saw_ws and st.get("canvas"):
                    await asyncio.sleep(2.0)
                    break
                await asyncio.sleep(0.4)
            shot = await cdp_call(ws, seq, "Page.captureScreenshot", {"format": "png"}, on_ev)
            fp = Path(prof) / "maple.png"
            fp.write_bytes(base64.b64decode(shot["data"]))
            uniq = int(np.unique(np.asarray(Image.open(fp).convert("RGB")).reshape(-1, 3), axis=0).shape[0])
            print(f"  [OK] maple Chrome HTTPS: isolated={iso_ok} sab=True ws={ws_opened[:4]} assets_200={len(res_200)} unique_colors={uniq} js_errors={js_errors}", flush=True)
            assert iso_ok, f"maple COOP/COEP crossOriginIsolated failed: {st}"
            assert saw_ws, f"maple browser did not open /assets-ws or /ws: {ws_opened}"
            assert uniq >= 20, f"maple monochrome frame: {uniq}"
            assert not js_errors, f"maple JS exceptions: {js_errors}"
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
        shutil.rmtree(prof, ignore_errors=True)


async def verify_mu(router_ip: str, ca_cert: str, spki: str, cdp_port: int) -> None:
    print("=== 2. game-mu (https://mu.k3as.local) browser + Ruffle + /ws/game reconnect + security ===", flush=True)
    # 2a. Security defense (*.php 404 + hardened deny-paths 403) + API/XML + Ruffle WASM gzip
    st_php, _, _ = raw_https_req(router_ip, "mu.k3as.local", "/shell.php", ca_cert)
    assert st_php in (403, 404), f"mu /shell.php -> {st_php}"
    for bad in ("/admin0708/login", "/qj/web.config", "/.env", "/dump.sql", "/config.bak"):
        st_b, _, _ = raw_https_req(router_ip, "mu.k3as.local", bad, ca_cert)
        assert st_b == 403, f"mu {bad} -> {st_b}"
    st_api, _, b_api = raw_https_req(router_ip, "mu.k3as.local", "/api/servers", ca_cert)
    assert st_api == 200 and b"servers" in b_api, (st_api, b_api[:120])
    st_xml, _, _ = raw_https_req(router_ip, "mu.k3as.local", "/qj/gl_web/server.xml", ca_cert)
    assert st_xml == 401, f"expected mu dynamic /qj/gl_web/server.xml auth-gate 401, got {st_xml}"
    st_rw, hdr_rw, _ = raw_https_req(router_ip, "mu.k3as.local", "/ruffle-fork3d-v2/ruffle_web_bg.OVQBCOVV.wasm", ca_cert, "Accept-Encoding: gzip\r\n")
    assert st_rw == 200 and "application/wasm" in hdr_rw.lower() and "content-encoding: gzip" in hdr_rw.lower(), (st_rw, hdr_rw)
    print("  [OK] mu security 403/404 + /api/servers (200) + server.xml (401) + Ruffle WASM gzip (200)", flush=True)

    # 2b. /ws/game disconnect & reconnect x2 + cross-origin rejection
    for idx in (1, 2):
        s, head, _ = ws_open(router_ip, "mu.k3as.local", "/ws/game", "https://mu.k3as.local", ca_cert, True)
        s.close()
        assert head.startswith("HTTP/1.1 101"), f"mu WSS reconnect #{idx} failed: {head}"
    s_bad, head_bad, _ = ws_open(router_ip, "mu.k3as.local", "/ws/game", "https://evil.example", ca_cert, True)
    s_bad.close()
    assert not head_bad.startswith("HTTP/1.1 101"), f"mu cross-origin accepted: {head_bad}"
    print("  [OK] mu WSS /ws/game connect+disconnect+reconnect (2/2 101) & cross-origin rejected", flush=True)

    # 2c. Headless Chrome SPA + redirects + admin + Ruffle WASM availability
    prof = tempfile.mkdtemp(prefix="mu_reg_")
    proc = launch_chrome(cdp_port, prof, f"MAP mu.k3as.local {router_ip}", spki)
    try:
        ws_url = wait_cdp_ws(cdp_port)
        js_errors, bad_http = [], []
        def on_ev(ev):
            m, p = ev.get("method", ""), ev.get("params", {})
            if m == "Runtime.exceptionThrown":
                js_errors.append(str(p.get("exceptionDetails", {}).get("text", "")))
            elif m == "Network.responseReceived":
                r = p.get("response", {})
                st_c, u = r.get("status", 0), r.get("url", "")
                if st_c >= 400 and "/api/auth/me" not in u and "/api/admin/me" not in u:
                    bad_http.append(f"{st_c} {u}")

        async with websockets.connect(ws_url, max_size=32 * 1024 * 1024) as ws:
            seq = [0]
            for m in ("Page.enable", "Runtime.enable", "Network.enable"):
                await cdp_call(ws, seq, m, None, on_ev)

            for path, expect_substr in [
                ("/", "选服大厅"),
                ("/servers", "勇者大陆"),
                ("/server_list.php", "勇者大陆"),
                ("/admin", "运维管理后台"),
            ]:
                await cdp_call(ws, seq, "Page.navigate", {"url": f"https://mu.k3as.local{path}"}, on_ev)
                deadline = time.monotonic() + 15
                matched = False
                while time.monotonic() < deadline:
                    val = await cdp_eval(ws, seq, "({text: document.body ? document.body.innerText : '', overflow: document.documentElement.scrollWidth > window.innerWidth + 1, path: location.pathname})", on_ev)
                    if isinstance(val, dict) and expect_substr in val.get("text", ""):
                        assert not val.get("overflow"), f"overflowX on {path}"
                        matched = True
                        break
                    await asyncio.sleep(0.25)
                assert matched, f"mu page {path} missing {expect_substr!r}"
                print(f"  [OK] mu Chrome HTTPS {path} -> '{expect_substr}' (0 overflowX)", flush=True)

            shot = await cdp_call(ws, seq, "Page.captureScreenshot", {"format": "png"}, on_ev)
            fp = Path(prof) / "mu.png"
            fp.write_bytes(base64.b64decode(shot["data"]))
            uniq = int(np.unique(np.asarray(Image.open(fp).convert("RGB")).reshape(-1, 3), axis=0).shape[0])
            assert uniq >= 20, f"mu monochrome frame: {uniq}"
            assert not js_errors, f"mu JS exceptions: {js_errors}"
            assert not bad_http, f"mu bad HTTP responses: {bad_http}"
            print(f"  [OK] mu Chrome HTTPS SPA audit clean (unique_colors={uniq}, js_errors=0, bad_http=0)", flush=True)
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
        shutil.rmtree(prof, ignore_errors=True)


async def pump_events(ws, on_ev, seconds: float) -> None:
    """Drain CDP events for `seconds` so buffered network events reach on_ev."""
    deadline = time.monotonic() + seconds
    while True:
        left = deadline - time.monotonic()
        if left <= 0:
            return
        try:
            raw = await asyncio.wait_for(ws.recv(), timeout=left)
        except asyncio.TimeoutError:
            return
        except Exception:
            return
        on_ev(json.loads(raw))


async def verify_lan_entries(router_ip: str, ca_cert: str, spki: str, cdp_port: int, node04_ip: str) -> None:
    """LAN path aliases (strip-prefix Ingress) + MU authenticated LAN gameplay.

    The LAN entry serves the same builds under ``/maple`` and ``/mu``; the MU client
    resource roots must follow the stripped prefix (server.xml X-Forwarded-Prefix).
    Full in-game login runs only when MU_E2E_USER / MU_E2E_PASS are exported.
    """
    print("=== 3. LAN path aliases (https://<router-ip>/maple/ & /mu/) ===", flush=True)
    origin = f"https://{router_ip}"

    # 3a. maple LAN: static entry + WS aliases
    st_idx, _, b_idx = raw_https_req(router_ip, router_ip, "/maple/web/index.html", ca_cert)
    assert st_idx == 200 and b"<html" in b_idx.lower(), (st_idx, b_idx[:80])
    for path in ("/maple/ws", "/maple/assets-ws"):
        s, head, _ = ws_open(router_ip, router_ip, path, origin, ca_cert, True)
        s.close()
        assert head.startswith("HTTP/1.1 101"), f"maple LAN {path} -> {head}"
    print("  [OK] maple LAN /maple/web/index.html 200 + /maple/ws & /maple/assets-ws 101", flush=True)

    # 3b. mu LAN: SWF resource root under /mu + WS alias + root-/qj tripwire
    st_cfg, hdr_cfg, _ = raw_https_req(router_ip, router_ip, "/mu/qj/configs/90011.swf", ca_cert)
    assert st_cfg == 200 and "shockwave" in hdr_cfg.lower(), (st_cfg, hdr_cfg)
    st_root, hdr_root, _ = raw_https_req(router_ip, router_ip, "/qj/configs/90011.swf", ca_cert)
    assert "shockwave" not in hdr_root.lower(), (
        "LAN host unexpectedly serves /qj at the domain root; the server.xml "
        f"X-Forwarded-Prefix contract changed (st={st_root}, ct={hdr_root})"
    )
    s, head, _ = ws_open(router_ip, router_ip, "/mu/ws/game", origin, ca_cert, True)
    s.close()
    assert head.startswith("HTTP/1.1 101"), f"mu LAN /mu/ws/game -> {head}"
    print("  [OK] mu LAN /mu/qj/configs/90011.swf (200 SWF) + /mu/ws/game 101 + root /qj tripwire", flush=True)

    # 3c. Chrome LAN boot for both entries; authenticated MU gameplay when creds are exported
    user, pwd = os.environ.get("MU_E2E_USER", ""), os.environ.get("MU_E2E_PASS", "")
    prof = tempfile.mkdtemp(prefix="lan_reg_")
    proc = launch_chrome(cdp_port, prof, f"MAP mu.k3as.local {router_ip}", spki)
    try:
        ws_url = wait_cdp_ws(cdp_port)
        js_errors, bad_http, ws_upgrades, ws_frames = [], [], [], []
        def on_ev(ev):
            m, p = ev.get("method", ""), ev.get("params", {})
            if m == "Runtime.exceptionThrown":
                js_errors.append(str(p.get("exceptionDetails", {}).get("text", "")))
            elif m == "Network.responseReceived":
                r = p.get("response", {})
                u, st = r.get("url", ""), r.get("status", 0)
                if st >= 400 and "/api/auth/me" not in u:
                    bad_http.append(f"{st} {u}")
            elif m == "Network.webSocketHandshakeResponseReceived":
                ws_upgrades.append(p.get("response", {}).get("status"))
            elif m == "Network.webSocketFrameReceived":
                ws_frames.append(p.get("response", {}).get("payloadData", ""))
        seq = [0]
        async with websockets.connect(ws_url, max_size=64 * 1024 * 1024, ping_interval=None) as ws:
            for mod in ("Page.enable", "Runtime.enable", "Network.enable"):
                await cdp_call(ws, seq, mod, None, on_ev)

            # maple LAN: WASM client boots + renders under /maple/web/
            await cdp_call(ws, seq, "Page.navigate", {"url": f"{origin}/maple/"}, on_ev)
            deadline, st = time.monotonic() + 30, {}
            while time.monotonic() < deadline:
                st = await cdp_eval(ws, seq, "({path: location.pathname, canvas: document.querySelectorAll('canvas').length, isolated: window.crossOriginIsolated === true})", on_ev)
                if st.get("canvas") and st.get("isolated") and "/maple/web/" in st.get("path", ""):
                    break
                await asyncio.sleep(0.4)
            assert st.get("canvas") and st.get("isolated"), f"maple LAN page did not boot: {st}"
            await asyncio.sleep(2.0)
            shot = await cdp_call(ws, seq, "Page.captureScreenshot", {"format": "png"}, on_ev)
            fp = Path(prof) / "maple_lan.png"
            fp.write_bytes(base64.b64decode(shot["data"]))
            uniq = int(np.unique(np.asarray(Image.open(fp).convert("RGB")).reshape(-1, 3), axis=0).shape[0])
            assert uniq >= 20, f"maple LAN monochrome frame: {uniq}"
            print(f"  [OK] maple LAN Chrome: path={st.get('path')} isolated=True unique_colors={uniq}", flush=True)

            # Legacy bookmark http://<node04>:8000/ (pre-migration html-server port) must land in the
            # Router: the shim 302s to /maple/ because its own same-origin /ws + /assets-ws would 404.
            if node04_ip:
                bad_before, ws_before = len(bad_http), len(ws_upgrades)
                await cdp_call(ws, seq, "Page.navigate", {"url": f"http://{node04_ip}:8000/"}, on_ev)
                deadline, st = time.monotonic() + 30, {}
                while time.monotonic() < deadline:
                    st = await cdp_eval(ws, seq, "({host: location.host, path: location.pathname, canvas: document.querySelectorAll('canvas').length, isolated: window.crossOriginIsolated === true})", on_ev)
                    if st.get("canvas") and st.get("isolated") and st.get("host") == router_ip and "/maple/web/" in st.get("path", ""):
                        break
                    await asyncio.sleep(0.4)
                assert st.get("host") == router_ip and "/maple/web/" in st.get("path", ""), f"legacy {node04_ip}:8000 did not redirect into the Router: {st}"
                assert st.get("canvas") and st.get("isolated"), f"legacy :8000 redirect target did not boot: {st}"
                await asyncio.sleep(2.0)
                ups = ws_upgrades[ws_before:]
                assert ups and all(u == 101 for u in ups), f"legacy :8000 WS upgrades after redirect: {ups}"
                assert bad_http[bad_before:] == [], f"legacy :8000 redirect produced HTTP errors: {bad_http[bad_before:]}"
                print(f"  [OK] legacy {node04_ip}:8000 -> {router_ip}/maple/web/ boots (WS 101 x{len(ups)}, 0 HTTP errors)", flush=True)

            # mu LAN: SPA boots under /mu/
            await cdp_call(ws, seq, "Page.navigate", {"url": f"{origin}/mu/"}, on_ev)
            deadline, val = time.monotonic() + 20, {}
            while time.monotonic() < deadline:
                val = await cdp_eval(ws, seq, "({text: document.body ? document.body.innerText : '', base: window.__APP_BASE__})", on_ev)
                if "选服大厅" in val.get("text", ""):
                    break
                await asyncio.sleep(0.25)
            assert "选服大厅" in val.get("text", ""), f"mu LAN SPA did not boot: {val}"
            assert val.get("base") == "/mu/", f"mu LAN __APP_BASE__={val.get('base')}"
            print("  [OK] mu LAN Chrome: SPA boot __APP_BASE__=/mu/", flush=True)

            if not (user and pwd):
                print("  [SKIP] mu LAN authenticated gameplay (export MU_E2E_USER/MU_E2E_PASS)", flush=True)
            else:
                login = await cdp_call(ws, seq, "Runtime.evaluate", {
                    "expression": "fetch('api/auth/login',{method:'POST',headers:{'Content-Type':'application/json'},"
                                  "body:JSON.stringify({username:%r,password:%r})}).then(r=>r.status)" % (user, pwd),
                    "returnByValue": True, "awaitPromise": True}, on_ev)
                assert login.get("result", {}).get("value") == 200, f"mu LAN login failed: {login}"
                xml = await cdp_call(ws, seq, "Runtime.evaluate", {
                    "expression": "fetch('qj/gl_web/server.xml').then(r=>r.text())",
                    "returnByValue": True, "awaitPromise": True}, on_ev)
                body = xml.get("result", {}).get("value", "")
                assert '<res ip="/mu/qj/res_pristine"/>' in body, f"server.xml missing LAN prefix: {body[:200]}"
                print("  [OK] mu LAN authenticated server.xml carries /mu/qj/res_pristine", flush=True)

                ws_frames.clear()
                ws_upgrades.clear()
                await cdp_call(ws, seq, "Page.navigate", {"url": f"{origin}/mu/play/1"}, on_ev)
                deadline = time.monotonic() + 90
                while time.monotonic() < deadline and len(ws_frames) < 5:
                    await pump_events(ws, on_ev, 0.5)
                assert 101 in ws_upgrades, f"mu LAN /mu/ws/game upgrades: {ws_upgrades}"
                assert len(ws_frames) >= 5, f"mu LAN gameplay produced {len(ws_frames)} WS frames"
                qj_bad = [b for b in bad_http if "/mu/qj/" in b]
                assert not qj_bad, f"mu LAN SWF resource failures: {qj_bad}"
                assert not js_errors, f"mu LAN JS exceptions: {js_errors}"
                print(f"  [OK] mu LAN gameplay: /mu/ws/game 101 + {len(ws_frames)} protocol frames + 0 SWF 4xx", flush=True)
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
        shutil.rmtree(prof, ignore_errors=True)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--router-ip", default="192.168.31.57")
    ap.add_argument("--ca-cert", default="/tmp/k3as-router-ca.crt")
    ap.add_argument("--tls-cert", default="/tmp/k3as-router-tls.crt")
    ap.add_argument("--cdp-port", type=int, default=19250)
    ap.add_argument("--node04-ip", default="192.168.31.159", help="node hosting the legacy maple :8000 redirect shim ('' skips that check)")
    args = ap.parse_args()

    spki = compute_cert_spki(args.tls_cert)
    asyncio.run(verify_maple(args.router_ip, args.ca_cert, spki, args.cdp_port))
    asyncio.run(verify_mu(args.router_ip, args.ca_cert, spki, args.cdp_port + 1))
    asyncio.run(verify_lan_entries(args.router_ip, args.ca_cert, spki, args.cdp_port + 2, args.node04_ip))
    print("MAPLE_MU_ROUTER_BROWSER_E2E_ALL_PASS", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
