#!/usr/bin/env python3
"""Headless Chrome CDP browser E2E verifier for game-kop via openrusty Router (TODO 09-1).

Pure-functional verifier validating HTTP (:80) & HTTPS/WSS (:443, SPKI-pinned) on kop.k3as.local:
- Auto-connects ws(s)://kop.k3as.local/ws/game without ?ws= param -> TimeSynced
- Login ceshi03 -> CharSelect -> beginPlay -> InWorld (White Silver City: garner)
- WebGL2 3D terrain/UI render (glErrorCount == 0, errors == []) -> graceful logout (0x01b0)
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

import websockets


def compute_cert_spki(cert_path: str) -> str:
    p1 = subprocess.run(["openssl", "x509", "-in", cert_path, "-pubkey", "-noout"], check=True, capture_output=True)
    p2 = subprocess.run(["openssl", "pkey", "-pubin", "-outform", "der"], input=p1.stdout, check=True, capture_output=True)
    p3 = subprocess.run(["openssl", "dgst", "-sha256", "-binary"], input=p2.stdout, check=True, capture_output=True)
    return base64.b64encode(p3.stdout).decode("ascii")


def record_ev(ev: dict, ws_opened: list[str], js_errors: list[str]) -> None:
    m, p = ev.get("method", ""), ev.get("params", {})
    if m == "Network.webSocketCreated":
        ws_opened.append(p.get("url", ""))
    elif m == "Runtime.exceptionThrown":
        js_errors.append(str(p.get("exceptionDetails", {}).get("text", "")))


async def cdp_call(ws, seq: list[int], method: str, params: dict | None, on_ev) -> dict:
    seq[0] += 1
    cid = seq[0]
    await ws.send(json.dumps({"id": cid, "method": method, "params": params or {}}))
    while True:
        msg = json.loads(await asyncio.wait_for(ws.recv(), timeout=45))
        if msg.get("id") == cid:
            if "error" in msg:
                raise RuntimeError(f"CDP {method}: {msg}")
            return msg.get("result", {})
        on_ev(msg)


async def cdp_eval(ws, seq: list[int], expr: str, on_ev, await_promise: bool = False):
    res = await cdp_call(ws, seq, "Runtime.evaluate", {
        "expression": expr, "returnByValue": True, "awaitPromise": await_promise,
    }, on_ev)
    if "exceptionDetails" in res:
        raise RuntimeError(f"JS eval exception: {res['exceptionDetails']}")
    return res.get("result", {}).get("value")


async def wait_diag(ws, seq: list[int], pred, timeout_s: float, label: str, on_ev) -> dict:
    deadline = time.monotonic() + timeout_s
    last = None
    while time.monotonic() < deadline:
        val = await cdp_eval(ws, seq, "window.__KOP_DIAG__ ? window.__KOP_DIAG__() : null", on_ev)
        if isinstance(val, dict):
            last = val
            if pred(val):
                return val
        await asyncio.sleep(0.25)
    raise RuntimeError(f"timeout waiting for {label}: last={last}")


async def verify_browser(router_ip: str, host: str, scheme: str, spki: str | None, cdp_port: int) -> None:
    ws_scheme = "wss" if scheme == "https" else "ws"
    url = f"{scheme}://{host}/"
    expect_ws = f"{ws_scheme}://{host}/ws/game"
    prof = tempfile.mkdtemp(prefix="kop_router_chrome_")
    cmd = [
        "/usr/bin/google-chrome", "--headless=new", "--incognito", "--no-sandbox",
        "--disable-dev-shm-usage", "--disable-gpu-sandbox",
        "--use-gl=angle", "--use-angle=swiftshader", "--enable-unsafe-swiftshader",
        "--ignore-gpu-blocklist", "--no-proxy-server", "--no-first-run", "--noerrdialogs",
        "--disable-background-networking", "--window-size=1100,820",
        f"--host-resolver-rules=MAP {host} {router_ip}",
        f"--user-data-dir={prof}", f"--remote-debugging-port={cdp_port}",
        "about:blank",
    ]
    if spki:
        cmd.insert(-1, f"--ignore-certificate-errors-spki-list={spki}")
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
            raise RuntimeError("Chrome CDP not ready")

        ws_opened, js_errors = [], []
        on_ev = lambda ev: record_ev(ev, ws_opened, js_errors)
        async with websockets.connect(ws_url, max_size=32 * 1024 * 1024) as ws:
            seq = [0]
            for m in ("Page.enable", "Runtime.enable", "Network.enable"):
                await cdp_call(ws, seq, m, None, on_ev)
            await cdp_call(ws, seq, "Page.navigate", {"url": url}, on_ev)

            await wait_diag(ws, seq, lambda d: d.get("wasm", {}).get("session", {}).get("phase") == "TimeSynced", 30.0, f"{url} TimeSynced", on_ev)
            await cdp_eval(ws, seq, "(async()=>{const s=window.__KOP_SHELL__;await s.bootUiEngine();s.login('ceshi03','123456');})()", on_ev, await_promise=True)
            await wait_diag(ws, seq, lambda d: d.get("wasm", {}).get("session", {}).get("phase") == "CharSelect", 15.0, f"{url} CharSelect", on_ev)
            await cdp_eval(ws, seq, "window.__KOP_SHELL__.beginPlay('涸玩三号')", on_ev)
            d_in = await wait_diag(ws, seq, lambda d: d.get("wasm", {}).get("session", {}).get("phase") == "InWorld", 15.0, f"{url} InWorld", on_ev)
            map_name = d_in["wasm"]["session"].get("map_name")
            if map_name != "garner":
                raise RuntimeError(f"unexpected map_name: {map_name}")

            ren = await cdp_eval(
                ws, seq,
                "(async()=>{const s=window.__KOP_SHELL__;await s.switchMapClean('garner', 2219, 2749);const fUi=s.renderUiFrame(0.016,{clearBg:false,clearHud:true});s.h10h12.logout();return {glErr:fUi.glErrorCount,errors:window.__KOP_DIAG__().errors};})()",
                on_ev, await_promise=True,
            )
            await asyncio.sleep(0.5)
            print(f"BROWSER {url}: ws={ws_opened} map={map_name} glErr={ren['glErr']} diag_errors={ren['errors']} js_errors={js_errors}", flush=True)
            if not any(u.startswith(expect_ws) for u in ws_opened):
                raise RuntimeError(f"expected WS {expect_ws}, got {ws_opened}")
            if ren["glErr"] != 0 or ren["errors"] or js_errors:
                raise RuntimeError(f"render/JS errors on {url}: {ren}, {js_errors}")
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
    ap.add_argument("--host", default="kop.k3as.local")
    ap.add_argument("--tls-cert", default="/root/k3as-d/server/server/router-tls/tls.crt")
    ap.add_argument("--cdp-port", type=int, default=19245)
    args = ap.parse_args()

    spki = compute_cert_spki(args.tls_cert)
    asyncio.run(verify_browser(args.router_ip, args.host, "http", None, args.cdp_port))
    asyncio.run(verify_browser(args.router_ip, args.host, "https", spki, args.cdp_port + 1))
    print("KOP_ROUTER_BROWSER_E2E_ALL_PASS", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
