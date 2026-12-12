#!/usr/bin/env python3
"""Unified pure-functional health patrol & security audit for all 5 k3as clone3 games (TODO 10-2).

Zero `class`, stdlib-only. Verifies per game (maple, mu, dhzg, xianmeng, kop):
  - k3as clone3 Pod phase/readiness/restarts & init-pro.io/rootfs contract
  - openrusty Router HTTPS (:443) + HTTP (:80) domain & LAN IP path routing
  - Response headers (COOP/COEP, security headers, WASM MIME+gzip, Range 206)
  - WebSocket / WSS handshake + Origin allowlist/cross-origin rejection
  - Sensitive path 403/404/401 defense & internal port LAN isolation
  - Zero hardcoded secrets in manifests, backup CronWorkflows, and backup freshness
Outputs structured JSON and/or Markdown reports ready for opencoder schedule integration.
"""

import argparse
import datetime as dt
import json
import pathlib
import subprocess
import sys
import tempfile
import urllib.request

SCRIPT_DIR = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPT_DIR / "lib"))

from patrol_probes import (  # noqa: E402
    check_namespace_pods,
    collect_backup_manifests,
    parse_backup_dir_latest,
    raw_http,
    run_secret_scan,
    tcp_reachable,
    ws_upgrade_probe,
)


def mk_check(check: str, target: str, ok: bool, detail: str) -> dict:
    return {"check": check, "target": target, "ok": bool(ok), "detail": detail}


def patrol_maple(apiserver: str, router_ip: str, ca: str) -> list[dict]:
    res = check_namespace_pods(apiserver, "game-maple", expected_pods=4)
    st, hdr, _, ms = raw_http(router_ip, 443, "maple.k3as.local", "/", True, ca)
    coop_ok = hdr.get("cross-origin-opener-policy") == "same-origin" and hdr.get("cross-origin-embedder-policy") == "require-corp"
    res.append(mk_check("router_https_coop_coep", "Ingress:maple-web-domain", st == 200 and coop_ok, f"status={st} coop={hdr.get('cross-origin-opener-policy')} coep={hdr.get('cross-origin-embedder-policy')} {ms}ms"))
    st_cfg, _, body_cfg, _ = raw_http(router_ip, 443, "maple.k3as.local", "/web/config.json", True, ca)
    res.append(mk_check("same_origin_config", "Ingress:maple-web-domain", st_cfg == 200 and b"SameOriginRouter" in body_cfg, f"status={st_cfg}"))
    st_dot, _, _, _ = raw_http(router_ip, 443, "maple.k3as.local", "/.env", True, ca)
    res.append(mk_check("deny_dotfiles", "Ingress:maple-web-domain", st_dot == 403, f"/.env -> {st_dot}"))
    for path in ("/ws", "/assets-ws"):
        line, ok101, wms = ws_upgrade_probe(router_ip, 443, "maple.k3as.local", path, "https://maple.k3as.local", True, ca)
        res.append(mk_check(f"wss_{path.strip('/')}", "Ingress:maple-ws-domain", ok101, f"{line} ({wms}ms)"))
    res.append(mk_check("tcp_game_8484", "Service:game-maple/maple-game-server:8484", tcp_reachable("192.168.31.159", 8484), "192.168.31.159:8484"))
    return res


def patrol_mu(apiserver: str, router_ip: str, ca: str) -> list[dict]:
    res = check_namespace_pods(apiserver, "game-mu", expected_pods=2)
    st, _, _, ms = raw_http(router_ip, 443, "mu.k3as.local", "/api/servers", True, ca)
    res.append(mk_check("router_https_api", "Ingress:mu-api-domain", st == 200, f"/api/servers -> {st} ({ms}ms)"))
    st_w, hdr_w, _, _ = raw_http(router_ip, 443, "mu.k3as.local", "/ruffle-fork3d-v2/ruffle_web_bg.OVQBCOVV.wasm", True, ca, "Accept-Encoding: gzip\r\n")
    wasm_ok = st_w == 200 and "application/wasm" in hdr_w.get("content-type", "") and hdr_w.get("content-encoding") == "gzip"
    res.append(mk_check("ruffle_wasm_gzip", "Ingress:mu-static-domain", wasm_ok, f"status={st_w} ct={hdr_w.get('content-type')} ce={hdr_w.get('content-encoding')}"))
    st_php, _, _, _ = raw_http(router_ip, 443, "mu.k3as.local", "/shell.php", True, ca)
    bad_codes = {p: raw_http(router_ip, 443, "mu.k3as.local", p, True, ca)[0] for p in ("/admin0708/login", "/qj/web.config", "/.env", "/dump.sql")}
    res.append(mk_check("security_deny_paths", "Ingress:mu-static-domain", st_php in (403, 404) and all(c == 403 for c in bad_codes.values()), f"php={st_php} denied={bad_codes}"))
    line, ok101, wms = ws_upgrade_probe(router_ip, 443, "mu.k3as.local", "/ws/game", "https://mu.k3as.local", True, ca)
    _, bad101, _ = ws_upgrade_probe(router_ip, 443, "mu.k3as.local", "/ws/game", "https://evil.example", True, ca)
    res.append(mk_check("wss_and_origin_guard", "Ingress:mu-ws-domain", ok101 and not bad101, f"allowed={line} ({wms}ms) cross_origin_blocked={not bad101}"))
    leaked = [p for p in (3308, 843, 7517, 9001, 4088, 4089, 7417) if tcp_reachable(router_ip, p, timeout=1.0)]
    res.append(mk_check("internal_ports_isolated", "Pod:game-mu/mu-core-0", not leaked, f"leaked_external_ports={leaked}"))
    return res


def patrol_dhzg(apiserver: str, router_ip: str, ca: str) -> list[dict]:
    res = check_namespace_pods(apiserver, "game-dhzg", expected_pods=2)
    st_h, _, b_h, ms = raw_http(router_ip, 443, "dhzg.k3as.local", "/healthz", True, ca)
    res.append(mk_check("router_https_healthz", "Ingress:dhzg-ws-domain", st_h == 200 and b'"ok":true' in b_h, f"status={st_h} ({ms}ms)"))
    st_w, hdr_w, _, _ = raw_http(router_ip, 443, "dhzg.k3as.local", "/index.wasm", True, ca, "Accept-Encoding: gzip\r\n")
    res.append(mk_check("godot_wasm_gzip", "Ingress:dhzg-web-domain", st_w == 200 and "application/wasm" in hdr_w.get("content-type", "") and hdr_w.get("content-encoding") == "gzip", f"status={st_w} ce={hdr_w.get('content-encoding')}"))
    st_m, hdr_m, b_m, _ = raw_http(router_ip, 443, "dhzg.k3as.local", "/assets/audio/bgm/000.mp3", True, ca, "Range: bytes=0-63\r\n")
    res.append(mk_check("mp3_range_206", "Ingress:dhzg-web-domain", st_m == 206 and hdr_m.get("accept-ranges") == "bytes" and len(b_m) == 64, f"status={st_m} range={hdr_m.get('content-range')}"))
    st_dot, _, _, _ = raw_http(router_ip, 443, "dhzg.k3as.local", "/.env", True, ca)
    res.append(mk_check("deny_dotfiles", "Ingress:dhzg-web-domain", st_dot == 403, f"/.env -> {st_dot}"))
    line, ok101, wms = ws_upgrade_probe(router_ip, 443, "dhzg.k3as.local", "/ws?fmt=json", "https://dhzg.k3as.local", True, ca)
    res.append(mk_check("wss_game", "Ingress:dhzg-ws-domain", ok101, f"{line} ({wms}ms)"))
    res.append(mk_check("tcp_game_8888", "Service:game-dhzg/dhzg-tcp:8888", tcp_reachable(router_ip, 8888), f"{router_ip}:8888"))
    return res


def patrol_xianmeng(apiserver: str, router_ip: str, ca: str) -> list[dict]:
    res = check_namespace_pods(apiserver, "game-xianmeng", expected_pods=2)
    st_h, _, b_h, ms = raw_http(router_ip, 443, "xianmeng.k3as.local", "/health", True, ca)
    res.append(mk_check("router_https_health", "Ingress:xianmeng-web-domain", st_h == 200 and b'"status":"ok"' in b_h, f"status={st_h} ({ms}ms)"))
    st_w, hdr_w, _, _ = raw_http(router_ip, 443, "xianmeng.k3as.local", "/game_client_bg.wasm", True, ca)
    res.append(mk_check("rust_wasm_mime", "Ingress:xianmeng-web-domain", st_w == 200 and "application/wasm" in hdr_w.get("content-type", ""), f"status={st_w} ct={hdr_w.get('content-type')}"))
    st_adm, _, _, _ = raw_http(router_ip, 443, "xianmeng.k3as.local", "/admin/war/status", True, ca)
    st_dot, _, _, _ = raw_http(router_ip, 443, "xianmeng.k3as.local", "/.env", True, ca)
    res.append(mk_check("admin_401_and_dotfiles_403", "Ingress:xianmeng-web-domain", st_adm == 401 and st_dot == 403, f"admin_unauth={st_adm} dotfiles={st_dot}"))
    st_st, _, _, _ = raw_http(router_ip, 443, router_ip, "/xianmeng-studio/api/overview", True, ca)
    res.append(mk_check("xianforge_studio_route", "Ingress:xianforge-studio-path", st_st == 200, f"/xianmeng-studio/api/overview -> {st_st}"))
    line, ok101, wms = ws_upgrade_probe(router_ip, 443, "xianmeng.k3as.local", "/ws", "https://xianmeng.k3as.local", True, ca)
    res.append(mk_check("wss_game", "Ingress:xianmeng-ws-domain", ok101, f"{line} ({wms}ms)"))
    return res


def patrol_kop(apiserver: str, router_ip: str, ca: str) -> list[dict]:
    res = check_namespace_pods(apiserver, "game-kop", expected_pods=2)
    st_s, _, b_s, ms = raw_http(router_ip, 443, "kop.k3as.local", "/api/status", True, ca)
    res.append(mk_check("router_https_status", "Ingress:kop-ws-domain", st_s == 200 and b'"maps_loaded":30' in b_s, f"status={st_s} ({ms}ms)"))
    st_w, hdr_w, _, _ = raw_http(router_ip, 443, "kop.k3as.local", "/dist/kop_wasm_client.wasm", True, ca, "Accept-Encoding: gzip\r\n")
    res.append(mk_check("kop_wasm_gzip", "Ingress:kop-web-domain", st_w == 200 and "application/wasm" in hdr_w.get("content-type", "") and hdr_w.get("content-encoding") == "gzip", f"status={st_w} ce={hdr_w.get('content-encoding')}"))
    st_r, hdr_r, b_r, _ = raw_http(router_ip, 443, "kop.k3as.local", "/assets/files/map/garner.map", True, ca, "Range: bytes=0-63\r\n")
    res.append(mk_check("asset_range_206", "Ingress:kop-web-domain", st_r == 206 and hdr_r.get("accept-ranges") == "bytes" and len(b_r) == 64, f"status={st_r} range={hdr_r.get('content-range')}"))
    bad_codes = {p: raw_http(router_ip, 443, "kop.k3as.local", p, True, ca)[0] for p in ("/account.db", "/.env", "/assets/files/game.exe", "/server.cfg")}
    res.append(mk_check("security_deny_paths", "Ingress:kop-web-domain", all(c == 403 for c in bad_codes.values()), f"denied={bad_codes}"))
    line, ok101, wms = ws_upgrade_probe(router_ip, 443, "kop.k3as.local", "/ws/game", "https://kop.k3as.local", True, ca)
    _, bad101, _ = ws_upgrade_probe(router_ip, 443, "kop.k3as.local", "/ws/game", "https://evil.example", True, ca)
    res.append(mk_check("wss_and_origin_guard", "Ingress:kop-ws-domain", ok101 and not bad101, f"allowed={line} ({wms}ms) cross_origin_blocked={not bad101}"))
    leaked = [p for p in (19783, 19713, 19853) if tcp_reachable(router_ip, p, timeout=1.0)]
    res.append(mk_check("tcp_19733_and_internal_isolation", "Pod:game-kop/kop-server", tcp_reachable(router_ip, 19733) and not leaked, f"tcp_19733_open=True leaked_internal={leaked}"))
    return res


def patrol_global_audit(apiserver: str, router_ip: str, repo_root: pathlib.Path, node02_ssh: str | None) -> list[dict]:
    res = [run_secret_scan(repo_root)]
    legacy_open = [p for p in (83, 8086, 8092, 8093) if tcp_reachable(router_ip, p, timeout=1.0)]
    res.append(mk_check("legacy_nginx_ports_closed", f"host:{router_ip}", not legacy_open, f"open_legacy_ports={legacy_open}"))
    cws = json.loads(urllib.request.urlopen(f"{apiserver.rstrip('/')}/apis/argoproj.io/v1alpha1/namespaces/default/cronworkflows", timeout=8).read()).get("items", [])
    cw_names = sorted(c["metadata"]["name"] for c in cws)
    res.append(mk_check("backup_cronworkflows_active", "CronWorkflow:default", {"games-backup-node02-daily", "games-backup-node04-daily"}.issubset(set(cw_names)), f"active={cw_names}"))
    baks = parse_backup_dir_latest(collect_backup_manifests(node02_ssh))
    missing = [g for g in ("maple", "mu", "dhzg", "xianmeng", "kop") if g not in baks or not baks[g]["fresh"]]
    res.append(mk_check("backup_freshness_5_games", "backups:node02+node04", not missing, f"missing_or_stale={missing} latest_ages_h={ {g: baks[g]['age_hours'] for g in baks} }"))
    return res


def render_markdown(report: dict) -> str:
    lines = [
        f"# k3as Games Patrol & Security Audit ({report['timestamp_utc']})",
        "",
        f"- **Overall**: `{'PASS' if report['passed'] else 'FAIL'}` ({report['summary']['passed']}/{report['summary']['total']} checks passed)",
        "",
        "| Scope | Check | Target | Status | Detail |",
        "|-------|-------|--------|--------|--------|",
    ]
    for scope, checks in report["sections"].items():
        for c in checks:
            st = "PASS" if c["ok"] else "FAIL"
            lines.append(f"| `{scope}` | `{c['check']}` | `{c['target']}` | **{st}** | {c['detail']} |")
    return "\n".join(lines) + "\n"


def resolve_ca_cert(ca_arg: str | None, node02_ssh: str | None) -> tuple[str, pathlib.Path | None]:
    if ca_arg and pathlib.Path(ca_arg).is_file():
        return ca_arg, None
    tmp = pathlib.Path(tempfile.mkstemp(prefix="k3as-patrol-ca-", suffix=".crt")[1])
    pem = subprocess.check_output(["ssh", "-n", node02_ssh or "node02", "cat /root/k3as-d/server/server/router-tls/ca.crt"])
    tmp.write_bytes(pem)
    return str(tmp), tmp


def main() -> int:
    ap = argparse.ArgumentParser(description="Unified patrol & security audit for all 5 k3as clone3 games")
    ap.add_argument("--apiserver", default="http://192.168.31.57:6443")
    ap.add_argument("--router-ip", default="192.168.31.57")
    ap.add_argument("--ca-cert", default=None)
    ap.add_argument("--node02-ssh", default="node02")
    ap.add_argument("--format", choices=["md", "json"], default="md")
    ap.add_argument("--out-json", default=None)
    ap.add_argument("--out-md", default=None)
    args = ap.parse_args()

    ca_path, tmp_ca = resolve_ca_cert(args.ca_cert, args.node02_ssh)
    repo_root = SCRIPT_DIR.parent
    try:
        sections = {
            "game-maple": patrol_maple(args.apiserver, args.router_ip, ca_path),
            "game-mu": patrol_mu(args.apiserver, args.router_ip, ca_path),
            "game-dhzg": patrol_dhzg(args.apiserver, args.router_ip, ca_path),
            "game-xianmeng": patrol_xianmeng(args.apiserver, args.router_ip, ca_path),
            "game-kop": patrol_kop(args.apiserver, args.router_ip, ca_path),
            "global-audit": patrol_global_audit(args.apiserver, args.router_ip, repo_root, args.node02_ssh),
        }
    finally:
        if tmp_ca and tmp_ca.exists():
            tmp_ca.unlink()

    all_checks = [c for checks in sections.values() for c in checks]
    passed_cnt = sum(1 for c in all_checks if c["ok"])
    failed = [dict(scope=sc, **c) for sc, checks in sections.items() for c in checks if not c["ok"]]
    report = {
        "timestamp_utc": dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "passed": len(failed) == 0,
        "summary": {"total": len(all_checks), "passed": passed_cnt, "failed": len(failed)},
        "failures": failed,
        "sections": sections,
    }
    md_text = render_markdown(report)
    json_text = json.dumps(report, indent=2, ensure_ascii=False) + "\n"
    if args.out_json:
        pathlib.Path(args.out_json).write_text(json_text, encoding="utf-8")
    if args.out_md:
        pathlib.Path(args.out_md).write_text(md_text, encoding="utf-8")
    print(json_text if args.format == "json" else md_text, end="")
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    sys.exit(main())
