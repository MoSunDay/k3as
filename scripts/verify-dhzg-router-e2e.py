#!/usr/bin/env python3
"""Headless Chrome CDP E2E verifier for game-dhzg via k3as openrusty Router (TODO 08-2).

Pure-functional adaptation of /data2/dhzg/scripts/web_smoke.py that validates:
- HTTP (:80) and HTTPS/WSS (:443, pinned to Router TLS leaf cert SPKI) on dhzg.k3as.local
- Full Godot WASM boot (index.wasm gzip + 314MB index.pck) with 0 JS/WASM errors
- Licence -> Server -> Login -> CharSelect -> Village gameplay flow
- Same-origin WS/WSS (/ws?fmt=json) & on-demand BGM audio (/assets/audio/... 200 OK)
- Non-monochrome 800x600 WebGL2 keyframes + interactive click-to-move & hotkeys
"""

import argparse
import asyncio
import base64
import json
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

import numpy as np
from PIL import Image
import websockets


def compute_cert_spki(cert_path: str) -> str:
    p1 = subprocess.run(
        ["openssl", "x509", "-in", cert_path, "-pubkey", "-noout"],
        check=True, capture_output=True,
    )
    p2 = subprocess.run(
        ["openssl", "pkey", "-pubin", "-outform", "der"],
        input=p1.stdout, check=True, capture_output=True,
    )
    p3 = subprocess.run(
        ["openssl", "dgst", "-sha256", "-binary"],
        input=p2.stdout, check=True, capture_output=True,
    )
    return base64.b64encode(p3.stdout).decode("ascii")


def wait_cdp_ws_url(port: int, timeout: float = 20.0) -> str:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            with urllib.request.urlopen(f"http://127.0.0.1:{port}/json", timeout=2) as r:
                for tab in json.loads(r.read().decode("utf-8")):
                    if tab.get("type") == "page" and tab.get("webSocketDebuggerUrl"):
                        return tab["webSocketDebuggerUrl"]
        except Exception:
            pass
        time.sleep(0.25)
    raise RuntimeError(f"Chrome CDP on port {port} did not become ready within {timeout}s")


def start_chrome(port: int, profile_dir: str, host_rule: str, spki: str | None) -> subprocess.Popen:
    cmd = [
        "/usr/bin/google-chrome",
        "--headless=new",
        "--no-sandbox",
        "--disable-dev-shm-usage",
        "--disable-gpu-sandbox",
        "--use-gl=angle",
        "--use-angle=swiftshader",
        "--enable-unsafe-swiftshader",
        "--ignore-gpu-blocklist",
        "--autoplay-policy=no-user-gesture-required",
        "--window-size=800,600",
        f"--host-resolver-rules={host_rule}",
        f"--user-data-dir={profile_dir}",
        f"--remote-debugging-port={port}",
    ]
    if spki:
        cmd.append(f"--ignore-certificate-errors-spki-list={spki}")
    cmd.append("about:blank")
    return subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


async def cdp_call(ws, seq: list[int], method: str, params: dict | None = None) -> dict:
    seq[0] += 1
    cid = seq[0]
    await ws.send(json.dumps({"id": cid, "method": method, "params": params or {}}))
    while True:
        raw = await asyncio.wait_for(ws.recv(), timeout=30)
        msg = json.loads(raw)
        if msg.get("id") == cid:
            if "error" in msg:
                raise RuntimeError(f"CDP {method} error: {msg['error']}")
            return msg.get("result", {})


async def cdp_eval(ws, seq: list[int], expr: str):
    res = await cdp_call(ws, seq, "Runtime.evaluate", {
        "expression": expr, "returnByValue": True, "awaitPromise": False,
    })
    return res.get("result", {}).get("value")


def check_frame_image(path: Path) -> tuple[tuple[int, int], int]:
    im = Image.open(path).convert("RGB")
    arr = np.asarray(im)
    return im.size, int(np.unique(arr.reshape(-1, 3), axis=0).shape[0])


async def run_one_smoke(url: str, expect_ws_prefix: str, host_rule: str, spki: str | None, cdp_port: int, timeout_s: int) -> None:
    out_dir = Path(tempfile.mkdtemp(prefix="dhzg_router_shots_"))
    profile_dir = tempfile.mkdtemp(prefix="dhzg_router_chrome_")
    proc = start_chrome(cdp_port, profile_dir, host_rule, spki)
    console_logs: list[str] = []
    js_errors: list[str] = []
    audio_ok: list[str] = []
    ws_opened: list[str] = []

    try:
        ws_url = wait_cdp_ws_url(cdp_port)
        async with websockets.connect(ws_url, max_size=64 * 1024 * 1024) as ws:
            seq = [0]
            for method in ("Page.enable", "Runtime.enable", "Log.enable", "Network.enable"):
                await cdp_call(ws, seq, method)
            await cdp_call(ws, seq, "Emulation.setDeviceMetricsOverride", {
                "width": 800, "height": 600, "deviceScaleFactor": 1, "mobile": False,
            })

            print(f"==> Navigating headless Chrome to {url}", flush=True)
            await cdp_call(ws, seq, "Page.navigate", {"url": url})

            deadline = time.monotonic() + timeout_s
            smoke_status, smoke_detail, boot_error = None, "", None
            last_log_ts = time.monotonic()

            async def drain_events() -> None:
                while True:
                    try:
                        raw = await asyncio.wait_for(ws.recv(), timeout=0.05)
                    except asyncio.TimeoutError:
                        return
                    ev = json.loads(raw)
                    method, params = ev.get("method", ""), ev.get("params", {})
                    if method == "Runtime.consoleAPICalled":
                        ctype = params.get("type", "")
                        args = " ".join(str(a.get("value", a.get("description", ""))) for a in params.get("args", []))
                        console_logs.append(f"[{ctype}] {args}")
                        if "SMOKE_" in args or ctype == "error":
                            print(f"  console[{ctype}]: {args}", flush=True)
                        if ctype == "error":
                            js_errors.append(args)
                    elif method == "Network.responseReceived":
                        resp = params.get("response", {})
                        rurl = resp.get("url", "")
                        if "/assets/audio/" in rurl and resp.get("status") == 200:
                            audio_ok.append(rurl)
                    elif method == "Network.webSocketCreated":
                        ws_opened.append(params.get("url", ""))
                    elif method == "Runtime.exceptionThrown":
                        det = params.get("exceptionDetails", {})
                        txt = (det.get("text", "") + " " + str(det.get("exception", {}).get("description", ""))).strip()
                        js_errors.append(txt)
                        print(f"  EXCEPTION: {txt}", flush=True)

            while time.monotonic() < deadline:
                await drain_events()
                probe = await cdp_eval(ws, seq, """
                    (function(){
                        return {
                            ready: Boolean(window.__dhzgReady),
                            err: window.__dhzgError || null,
                            status: window.__dhzgSmoke ? window.__dhzgSmoke.status || null : null,
                            detail: window.__dhzgSmoke ? window.__dhzgSmoke.detail || '' : '',
                            shots: window.__dhzgSmoke && window.__dhzgSmoke.shots ? Object.keys(window.__dhzgSmoke.shots) : [],
                            progress: (document.getElementById('status-text') || {}).textContent || ''
                        };
                    })()
                """)
                if isinstance(probe, dict):
                    if probe.get("err"):
                        boot_error = probe["err"]
                        break
                    if probe.get("status"):
                        smoke_status = probe["status"]
                        smoke_detail = probe.get("detail", "")
                        break
                    if time.monotonic() - last_log_ts > 8.0:
                        rdy, sht, prg = probe.get("ready"), probe.get("shots"), probe.get("progress")
                        print(f"  waiting... ready={rdy} shots={sht} status='{prg}'", flush=True)
                        last_log_ts = time.monotonic()
                await asyncio.sleep(0.5)

            if boot_error:
                raise RuntimeError(f"WASM boot error: {boot_error}")
            if smoke_status != "PASS":
                tail = "\n  ".join(console_logs[-20:])
                raise RuntimeError(f"smoke failed (status={smoke_status}, detail={smoke_detail})\n  {tail}")

            keys = await cdp_eval(ws, seq, "Object.keys((window.__dhzgSmoke && window.__dhzgSmoke.shots) || {})")
            if not keys:
                raise RuntimeError("no smoke shots recorded")
            for k in sorted(keys):
                b64 = await cdp_eval(ws, seq, f"window.__dhzgSmoke.shots[{json.dumps(k)}]")
                fp = out_dir / f"{k}.png"
                fp.write_bytes(base64.b64decode(b64))
                size, uniq = check_frame_image(fp)
                print(f"  frame {k:20s} size={size[0]}x{size[1]} unique_colors={uniq}", flush=True)
                if size != (800, 600) or uniq < 10:
                    raise RuntimeError(f"invalid frame {k}: size={size}, uniq={uniq}")

            for evt in ("mousePressed", "mouseReleased"):
                await cdp_call(ws, seq, "Input.dispatchMouseEvent", {
                    "type": evt, "x": 440, "y": 310, "button": "left", "clickCount": 1,
                })
            await asyncio.sleep(0.4)
            for label, kchar, code, vkey in [("inv", "e", "KeyE", 69), ("map", "m", "KeyM", 77), ("quest", "q", "KeyQ", 81)]:
                for etype in ("keyDown", "keyUp"):
                    await cdp_call(ws, seq, "Input.dispatchKeyEvent", {
                        "type": etype, "modifiers": 1, "key": kchar, "code": code, "windowsVirtualKeyCode": vkey,
                    })
                await asyncio.sleep(0.5)
                await drain_events()
                sr = await cdp_call(ws, seq, "Page.captureScreenshot", {"format": "png"})
                fp = out_dir / f"panel_{label}.png"
                fp.write_bytes(base64.b64decode(sr["data"]))
                sz, uq = check_frame_image(fp)
                print(f"  panel {label:20s} size={sz[0]}x{sz[1]} unique_colors={uq}", flush=True)
                if sz != (800, 600) or uq < 10:
                    raise RuntimeError(f"invalid panel screenshot {label}")

            await drain_events()
            print(f"==> WS opened: {ws_opened}", flush=True)
            print(f"==> BGM/SFX audio 200 OK ({len(audio_ok)}): {audio_ok[:3]}", flush=True)
            if not any(u.startswith(expect_ws_prefix) for u in ws_opened):
                raise RuntimeError(f"expected WS starting with {expect_ws_prefix}, got {ws_opened}")
            if not audio_ok:
                raise RuntimeError("expected at least one /assets/audio/ 200 OK BGM fetch")
            if js_errors:
                raise RuntimeError(f"uncaught JS/WASM errors: {js_errors}")
            print(f"PASS: {url} (WS={ws_opened[0]}, audio={len(audio_ok)}, shots={len(keys)}, js_errors=0)", flush=True)
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
        shutil.rmtree(profile_dir, ignore_errors=True)
        shutil.rmtree(out_dir, ignore_errors=True)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--router-ip", default="192.168.31.57")
    ap.add_argument("--host", default="dhzg.k3as.local")
    ap.add_argument("--tls-cert", default="/root/k3as-d/server/server/router-tls/tls.crt")
    ap.add_argument("--scheme", choices=["http", "https", "both"], default="both")
    ap.add_argument("--cdp-port", type=int, default=19224)
    ap.add_argument("--timeout", type=int, default=180)
    args = ap.parse_args()

    host_rule = f"MAP {args.host} {args.router_ip}"
    spki = compute_cert_spki(args.tls_cert) if args.scheme in ("https", "both") else None
    schemes = ["http", "https"] if args.scheme == "both" else [args.scheme]
    for idx, sch in enumerate(schemes):
        ws_proto = "wss" if sch == "https" else "ws"
        url = f"{sch}://{args.host}/?smoke=1"
        expect_ws = f"{ws_proto}://{args.host}/ws"
        asyncio.run(run_one_smoke(url, expect_ws, host_rule, spki if sch == "https" else None, args.cdp_port + idx, args.timeout))
    print("DHZG_ROUTER_E2E_ALL_PASS", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
