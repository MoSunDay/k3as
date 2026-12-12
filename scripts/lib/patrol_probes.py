#!/usr/bin/env python3
"""Pure-functional HTTP/HTTPS/WSS/TCP, Pod, backup, and secret probes for games-patrol.py (TODO 10-2)."""

import base64
import datetime as dt
import json
import pathlib
import socket
import ssl
import subprocess
import time
import urllib.request


def raw_http(
    ip: str, port: int, host: str, path: str, tls: bool, ca_cert: str | None, extra_headers: str = "", timeout: float = 10.0
) -> tuple[int, dict[str, str], bytes, int]:
    t0 = time.monotonic()
    raw = socket.create_connection((ip, port), timeout=timeout)
    s = ssl.create_default_context(cafile=ca_cert).wrap_socket(raw, server_hostname=host) if tls else raw
    s.settimeout(timeout)
    try:
        req = f"GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n{extra_headers}\r\n"
        s.sendall(req.encode("ascii"))
        chunks = []
        total = 0
        while total < 1024 * 1024:
            buf = s.recv(65536)
            if not buf:
                break
            chunks.append(buf)
            total += len(buf)
        data = b"".join(chunks)
        head_raw, body = data.split(b"\r\n\r\n", 1) if b"\r\n\r\n" in data else (data, b"")
        lines = head_raw.decode("latin1").split("\r\n")
        status = int(lines[0].split()[1]) if lines and len(lines[0].split()) >= 2 else 0
        hdrs: dict[str, str] = {}
        for ln in lines[1:]:
            if ":" in ln:
                k, v = ln.split(":", 1)
                hdrs[k.strip().lower()] = v.strip()
        return status, hdrs, body, int((time.monotonic() - t0) * 1000)
    finally:
        s.close()


def ws_upgrade_probe(
    ip: str, port: int, host: str, path: str, origin: str, tls: bool, ca_cert: str | None, timeout: float = 8.0
) -> tuple[str, bool, int]:
    t0 = time.monotonic()
    raw = socket.create_connection((ip, port), timeout=timeout)
    s = ssl.create_default_context(cafile=ca_cert).wrap_socket(raw, server_hostname=host) if tls else raw
    s.settimeout(timeout)
    try:
        key = base64.b64encode(b"k3as-patrol-10-2").decode("ascii")
        req = (
            f"GET {path} HTTP/1.1\r\nHost: {host}\r\nOrigin: {origin}\r\n"
            "Upgrade: websocket\r\nConnection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        )
        s.sendall(req.encode("ascii"))
        resp = s.recv(1024).decode("utf-8", "replace")
        first = resp.splitlines()[0] if resp else ""
        return first, first.startswith("HTTP/1.1 101"), int((time.monotonic() - t0) * 1000)
    finally:
        s.close()


def tcp_reachable(ip: str, port: int, timeout: float = 2.5) -> bool:
    try:
        s = socket.create_connection((ip, port), timeout=timeout)
        s.close()
        return True
    except OSError:
        return False


def check_namespace_pods(apiserver: str, ns: str, expected_pods: int, max_restarts: int = 3) -> list[dict]:
    results = []
    url = f"{apiserver.rstrip('/')}/api/v1/namespaces/{ns}/pods"
    pods = json.loads(urllib.request.urlopen(url, timeout=8).read()).get("items", [])
    results.append({
        "check": "pod_count",
        "target": f"ns/{ns}",
        "ok": len(pods) == expected_pods,
        "detail": f"pods={len(pods)} expected={expected_pods}",
    })
    for p in pods:
        name = p["metadata"]["name"]
        ann = p["metadata"].get("annotations") or {}
        st = p.get("status") or {}
        cs = st.get("containerStatuses") or []
        phase = st.get("phase", "")
        restarts = sum(int(c.get("restartCount", 0)) for c in cs)
        all_ready = bool(cs) and all(bool(c.get("ready")) for c in cs)
        rootfs = ann.get("init-pro.io/rootfs", "")
        ok = (phase == "Running") and all_ready and (restarts <= max_restarts) and (rootfs in ("/", "host"))
        results.append({
            "check": "pod_clone3_health",
            "target": f"{ns}/{name}",
            "ok": ok,
            "detail": f"phase={phase} ready={sum(1 for c in cs if c.get('ready'))}/{len(cs)} restarts={restarts} rootfs={rootfs!r} ip={st.get('podIP')}",
        })
    return results


def parse_backup_dir_latest(manifest_texts: list[tuple[str, str]], max_age_hours: float = 36.0) -> dict[str, dict]:
    found: dict[str, dict] = {}
    now = dt.datetime.now(dt.timezone.utc)
    for node_label, txt in manifest_texts:
        try:
            m = json.loads(txt)
        except Exception:
            continue
        ts_str = m.get("timestamp_utc", "")
        try:
            ts = dt.datetime.strptime(ts_str, "%Y%m%d-%H%M%S").replace(tzinfo=dt.timezone.utc)
            age_h = round((now - ts).total_seconds() / 3600.0, 2)
        except Exception:
            age_h = 9999.0
        for game, info in (m.get("games") or {}).items():
            if info.get("status") == "backed_up" and info.get("artifacts"):
                prev = found.get(game)
                if prev is None or age_h < prev["age_hours"]:
                    found[game] = {
                        "node": node_label,
                        "timestamp_utc": ts_str,
                        "age_hours": age_h,
                        "artifacts": len(info["artifacts"]),
                        "fresh": age_h <= max_age_hours,
                    }
    return found


def collect_backup_manifests(node02_ssh: str | None) -> list[tuple[str, str]]:
    out: list[tuple[str, str]] = []
    local_root = pathlib.Path("/data/k3as-backups/games")
    if local_root.is_dir():
        for d in sorted(local_root.glob("2*"), reverse=True)[:10]:
            mf = d / "manifest.json"
            if mf.is_file():
                out.append(("node04", mf.read_text(encoding="utf-8")))
    if node02_ssh:
        cmd = [
            "ssh", "-n", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5", node02_ssh,
            "python3 -c 'import glob,json,pathlib; ds=sorted(glob.glob(\"/data2/k3as-backups/games/2*/manifest.json\"), reverse=True)[:10]; print(json.dumps([pathlib.Path(p).read_text() for p in ds]))'",
        ]
        p = subprocess.run(cmd, capture_output=True, text=True, timeout=15)
        if p.returncode == 0 and p.stdout.strip():
            for txt in json.loads(p.stdout):
                out.append(("node02", txt))
    return out


def run_secret_scan(repo_root: pathlib.Path) -> dict:
    script = repo_root / "scripts" / "scan-game-secrets.sh"
    target = repo_root / "manifests" / "games"
    if not script.is_file():
        return {"check": "secret_manifest_scan", "target": str(target), "ok": False, "detail": "scan-game-secrets.sh missing"}
    p = subprocess.run(["bash", str(script), str(target)], capture_output=True, text=True, timeout=30)
    line = (p.stdout.strip().splitlines() or [p.stderr.strip()])[-1]
    return {"check": "secret_manifest_scan", "target": "manifests/games", "ok": p.returncode == 0, "detail": line}
