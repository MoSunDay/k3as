#!/usr/bin/env python3
"""Headless Chrome CDP browser WASM verifier for game-xianmeng via openrusty Router (TODO 08-4).

Pure-functional verifier that validates HTTP (:80) and HTTPS/WSS (:443, SPKI-pinned) on
xianmeng.k3as.local: WASM + blueprints + CJK font loading, live /ws & wss:// upgrade with
window.__xianmengClient.transport_state() == "Connected", #boot-overlay dismissal,
non-monochrome egui-wgpu Canvas frame, and zero uncaught JS exceptions.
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
    p1 = subprocess.run(["openssl", "x509", "-in", cert_path, "-pubkey", "-noout"], check=True, capture_output=True)
    p2 = subprocess.run(["openssl", "pkey", "-pubin", "-outform", "der"], input=p1.stdout, check=True, capture_output=True)
    p3 = subprocess.run(["openssl", "dgst", "-sha256", "-binary"], input=p2.stdout, check=True, capture_output=True)
    return base64.b64encode(p3.stdout).decode("ascii")


def record_cdp_event(ev: dict, assets_200: list[str], ws_opened: list[str], errors: list[str]) -> None:
    m, p = ev.get("method", ""), ev.get("params", {})
    if m == "Network.responseReceived":
        r = p.get("response", {})
        if r.get("status") == 200:
            assets_200.append(r.get("url", ""))
    elif m == "Network.webSocketCreated":
        ws_opened.append(p.get("url", ""))
    elif m == "Runtime.exceptionThrown":
        errors.append(str(p.get("exceptionDetails", {}).get("text", "")))


async def cdp_call(ws, seq: list[int], method: str, params: dict | None, on_event) -> dict:
    seq[0] += 1
    cid = seq[0]
    await ws.send(json.dumps({"id": cid, "method": method, "params": params or {}}))
    while True:
        msg = json.loads(await asyncio.wait_for(ws.recv(), timeout=45))
        if msg.get("id") == cid:
            if "error" in msg:
                raise RuntimeError(f"CDP {method}: {msg}")
            return msg.get("result", {})
        on_event(msg)


async def verify_browser(router_ip: str, host: str, scheme: str, spki: str | None, cdp_port: int, timeout_s: int) -> None:
    ws_scheme = "wss" if scheme == "https" else "ws"
    url = f"{scheme}://{host}/"
    expect_ws = f"{ws_scheme}://{host}/ws"
    prof = tempfile.mkdtemp(prefix="xianmeng_chrome_")
    cmd = [
        "/usr/bin/google-chrome", "--headless=new", "--no-sandbox",
        "--disable-dev-shm-usage", "--disable-gpu-sandbox",
        "--use-gl=angle", "--use-angle=swiftshader", "--enable-unsafe-swiftshader",
        "--ignore-gpu-blocklist", "--no-proxy-server", "--window-size=1280,720",
        f"--host-resolver-rules=MAP {host} {router_ip}",
        f"--user-data-dir={prof}", f"--remote-debugging-port={cdp_port}",
    ]
    if spki:
        cmd.append(f"--ignore-certificate-errors-spki-list={spki}")
    cmd.append("about:blank")
    proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        deadline = time.monotonic() + 20
        ws_url = None
        while time.monotonic() < deadline:
            try:
                tabs = json.loads(urllib.request.urlopen(f"http://127.0.0.1:{cdp_port}/json", timeout=2).read())
                ws_url = next((t["webSocketDebuggerUrl"] for t in tabs if t.get("type") == "page" and t.get("webSocketDebuggerUrl")), None)
                if ws_url:
                    break
            except Exception:
                pass
            time.sleep(0.2)
        if not ws_url:
            raise RuntimeError("Chrome CDP did not become ready")

        assets_200, ws_opened, errors = [], [], []
        on_ev = lambda ev: record_cdp_event(ev, assets_200, ws_opened, errors)
        async with websockets.connect(ws_url, max_size=32 * 1024 * 1024) as ws:
            seq = [0]
            for m in ("Page.enable", "Runtime.enable", "Network.enable"):
                await cdp_call(ws, seq, m, None, on_ev)
            await cdp_call(ws, seq, "Page.navigate", {"url": url}, on_ev)
            t_end = time.monotonic() + timeout_s
            ready_ok = False
            last_state = {}
            while time.monotonic() < t_end:
                while True:
                    try:
                        on_ev(json.loads(await asyncio.wait_for(ws.recv(), timeout=0.05)))
                    except asyncio.TimeoutError:
                        break
                ev_res = await cdp_call(ws, seq, "Runtime.evaluate", {
                    "expression": "(function(){ var o = document.getElementById('boot-overlay'); var c = window.__xianmengClient; return { hidden: o ? o.classList.contains('hidden') : false, ws_state: c && c.transport_state ? String(c.transport_state()) : '' }; })()",
                    "returnByValue": True,
                }, on_ev)
                last_state = ev_res.get("result", {}).get("value") or {}
                if last_state.get("hidden") and last_state.get("ws_state") == "Connected" and ws_opened:
                    ready_ok = True
                    await asyncio.sleep(1.0)
                    break
                await asyncio.sleep(0.4)

            shot = await cdp_call(ws, seq, "Page.captureScreenshot", {"format": "png"}, on_ev)
            img_path = Path(prof) / "frame.png"
            img_path.write_bytes(base64.b64decode(shot["data"]))
            arr = np.asarray(Image.open(img_path).convert("RGB"))
            uniq = int(np.unique(arr.reshape(-1, 3), axis=0).shape[0])

            wasm_ok = any("game_client_bg.wasm" in u for u in assets_200)
            bp_ok = any("blueprints.bundle.json" in u for u in assets_200)
            font_ok = any("xianmeng_cjk.otf" in u for u in assets_200)
            print(
                f"BROWSER {url}: ready_ok={ready_ok} state={last_state} ws={ws_opened} "
                f"wasm_200={wasm_ok} bp_200={bp_ok} font_200={font_ok} unique_colors={uniq} errors={errors}",
                flush=True,
            )
            if not ready_ok:
                raise RuntimeError(f"WASM client did not reach Connected state on {url}: {last_state}, ws={ws_opened}")
            if not any(u.startswith(expect_ws) for u in ws_opened):
                raise RuntimeError(f"missing {expect_ws}: {ws_opened}")
            if not (wasm_ok and bp_ok and font_ok):
                raise RuntimeError(f"missing core WASM/blueprint/font asset: {assets_200}")
            if uniq < 20:
                raise RuntimeError(f"monochrome canvas detected: unique_colors={uniq}")
            if errors:
                raise RuntimeError(f"uncaught JS/WASM exceptions: {errors}")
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
    ap.add_argument("--host", default="xianmeng.k3as.local")
    ap.add_argument("--tls-cert", default="/root/k3as-d/server/server/router-tls/tls.crt")
    ap.add_argument("--cdp-port", type=int, default=19230)
    ap.add_argument("--timeout", type=int, default=60)
    args = ap.parse_args()

    spki = compute_cert_spki(args.tls_cert)
    asyncio.run(verify_browser(args.router_ip, args.host, "http", None, args.cdp_port, args.timeout))
    asyncio.run(verify_browser(args.router_ip, args.host, "https", spki, args.cdp_port + 1, args.timeout))
    print("XIANMENG_BROWSER_WASM_E2E_ALL_PASS", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
