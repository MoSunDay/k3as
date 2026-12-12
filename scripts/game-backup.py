#!/usr/bin/env python3
"""Strictly read-only online hot backup runner for all 5 k3as games (TODO 06-3).

- SQLite WAL/MVCC (dhzg, kop, xianmeng): opens source strictly read-only (`?mode=ro`)
  and uses SQLite Online Backup API (`backup(pages=256)`), verifying `PRAGMA integrity_check`
  on the backup copy only.
- MySQL (maple on node04, mu on node02): uses `mysqldump --single-transaction --quick --lock-tables=false`
  loading credentials strictly in-memory via `--defaults-extra-file` or child `MYSQL_PWD` (never argv/logs).
- Writes `.sha256` checksums + `manifest.json` and enforces `--retain-days` pruning.
"""

import argparse
import datetime as dt
import gzip
import hashlib
import json
import os
import pathlib
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
import xml.etree.ElementTree as ET


def sha256_file(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def write_sha256(path: pathlib.Path) -> str:
    digest = sha256_file(path)
    (path.parent / f"{path.name}.sha256").write_text(f"{digest}  {path.name}\n", encoding="utf-8")
    return digest


def compress_file(src: pathlib.Path, dst_gz: pathlib.Path) -> dict:
    with src.open("rb") as fi, gzip.open(dst_gz, "wb", compresslevel=6) as fo:
        shutil.copyfileobj(fi, fo, length=1024 * 1024)
    digest = write_sha256(dst_gz)
    return {"file": dst_gz.name, "bytes": dst_gz.stat().st_size, "sha256": digest}


def sqlite_online_backup(src_path: pathlib.Path, out_gz: pathlib.Path) -> dict:
    if not src_path.exists():
        raise FileNotFoundError(f"sqlite source missing: {src_path}")
    t0 = time.monotonic()
    with tempfile.TemporaryDirectory(prefix="k3as-sqlite-bak-") as td:
        tmp_db = pathlib.Path(td) / src_path.name
        # Strictly read-only URI open against live DB (never mutates source)
        src_uri = f"file:{src_path}?mode=ro"
        src = sqlite3.connect(src_uri, uri=True, timeout=30.0)
        dst = sqlite3.connect(str(tmp_db))
        try:
            src.backup(dst, pages=256, sleep=0.01)
        finally:
            dst.close()
            src.close()
        chk = sqlite3.connect(str(tmp_db))
        try:
            res = chk.execute("PRAGMA integrity_check;").fetchone()
            if not res or res[0] != "ok":
                raise RuntimeError(f"backup copy integrity_check failed for {src_path}: {res}")
        finally:
            chk.close()
        meta = compress_file(tmp_db, out_gz)
        meta["source"] = str(src_path)
        meta["engine"] = "sqlite-online-backup"
        meta["elapsed_ms"] = int((time.monotonic() - t0) * 1000)
        return meta


def mysqldump_gz(cmd: list[str], out_gz: pathlib.Path, child_env: dict[str, str], label: str) -> dict:
    t0 = time.monotonic()
    with tempfile.TemporaryDirectory(prefix="k3as-mysql-bak-") as td:
        tmp_sql = pathlib.Path(td) / "dump.sql"
        with tmp_sql.open("wb") as fout:
            proc = subprocess.run(cmd, stdout=fout, stderr=subprocess.PIPE, env=child_env, timeout=600)
        if proc.returncode != 0:
            err = proc.stderr.decode("utf-8", "replace").strip().splitlines()[:3]
            raise RuntimeError(f"mysqldump failed for {label} (rc={proc.returncode}): {err}")
        meta = compress_file(tmp_sql, out_gz)
        meta["label"] = label
        meta["engine"] = "mysqldump-single-transaction"
        meta["elapsed_ms"] = int((time.monotonic() - t0) * 1000)
        return meta


def load_xml_db_creds(xml_path: pathlib.Path) -> tuple[str, str]:
    root = ET.parse(str(xml_path)).getroot()
    props = {
        el.attrib.get("name", "").lower(): (el.attrib.get("value") or el.text or "").strip()
        for el in root.iter("property")
    }
    return props.get("username") or props.get("user") or "", props.get("password") or ""


def load_env_file(env_path: pathlib.Path) -> dict[str, str]:
    out = {}
    for raw in env_path.read_text(encoding="utf-8").splitlines():
        line = raw.strip()
        if line and not line.startswith("#") and "=" in line:
            k, v = line.split("=", 1)
            out[k.strip()] = v.strip().strip('"').strip("'")
    return out


def backup_maple(out_dir: pathlib.Path) -> list[dict]:
    out_dir.mkdir(parents=True, exist_ok=True)
    defaults = os.environ.get("MAPLE_MYSQL_DEFAULTS", "/etc/mysql/debian.cnf")
    cmd = [
        "/usr/bin/mysqldump",
        f"--defaults-extra-file={defaults}",
        "--single-transaction",
        "--quick",
        "--lock-tables=false",
        "--routines",
        "--triggers",
        "--databases",
        "maplestory",
    ]
    return [mysqldump_gz(cmd, out_dir / "maplestory.sql.gz", dict(os.environ), "maple:maplestory")]


def mu_mysql_netns_prefix() -> list[str]:
    """Return nsenter prefix if MU MySQL :3308 runs inside a private CLONE_NEWNET Pod."""
    import socket
    try:
        with socket.create_connection(("127.0.0.1", 3308), timeout=1):
            return []
    except OSError:
        pass
    for entry in pathlib.Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        try:
            cmd = (entry / "cmdline").read_bytes().decode("utf-8", "ignore")
        except OSError:
            continue
        if "mysqld" in cmd and ("mu-mysql55" in cmd or "mu-work/mysql" in cmd):
            return ["/usr/bin/nsenter", "-t", entry.name, "-n"]
    return []


def backup_mu(out_dir: pathlib.Path) -> list[dict]:
    out_dir.mkdir(parents=True, exist_ok=True)
    ns_pfx = mu_mysql_netns_prefix()
    artifacts = []
    # 1. Core MU game/global/log DBs via s1/configs/dbpool.xml (read-only in-memory creds)
    s1_xml = pathlib.Path("/data/mu/server/muserver/s1/configs/dbpool.xml")
    if s1_xml.exists():
        user, pwd = load_xml_db_creds(s1_xml)
        env = dict(os.environ)
        env["MYSQL_PWD"] = pwd
        cmd = ns_pfx + [
            "/usr/bin/mysqldump",
            "-h", "127.0.0.1", "-P", "3308", "-u", user,
            "--single-transaction", "--quick", "--lock-tables=false",
            "--databases", "mugame_0001", "muglobal", "mugloballog", "mulog",
        ]
        artifacts.append(mysqldump_gz(cmd, out_dir / "mu-game-dbs.sql.gz", env, "mu:game-dbs"))
    # 2. MU user DB via mulogin_7517/configs/globalpool.xml if present
    login_xml = pathlib.Path("/data/mu/server/muserver/mulogin_7517/configs/globalpool.xml")
    if login_xml.exists():
        user, pwd = load_xml_db_creds(login_xml)
        if user:
            env = dict(os.environ)
            env["MYSQL_PWD"] = pwd
            # Check whether muuser is visible to this credential
            chk = subprocess.run(
                ns_pfx + ["/usr/bin/mysql", "-h", "127.0.0.1", "-P", "3308", "-u", user, "-N", "-e", "SHOW DATABASES LIKE 'muuser';"],
                env=env, capture_output=True, text=True, timeout=10,
            )
            if chk.returncode == 0 and "muuser" in chk.stdout:
                cmd = ns_pfx + [
                    "/usr/bin/mysqldump",
                    "-h", "127.0.0.1", "-P", "3308", "-u", user,
                    "--single-transaction", "--quick", "--lock-tables=false",
                    "--databases", "muuser",
                ]
                artifacts.append(mysqldump_gz(cmd, out_dir / "mu-user-db.sql.gz", env, "mu:muuser"))
    # 3. MU web DB via /etc/mu-web/mu_web.env
    web_env_file = pathlib.Path(os.environ.get("MU_WEB_ENV", "/etc/mu-web/mu_web.env"))
    if web_env_file.exists():
        cfg = load_env_file(web_env_file)
        env = dict(os.environ)
        env["MYSQL_PWD"] = cfg.get("MU_DB_PASSWORD", "")
        cmd = ns_pfx + [
            "/usr/bin/mysqldump",
            "-h", cfg.get("MU_DB_HOST", "127.0.0.1"),
            "-P", cfg.get("MU_DB_PORT", "3308"),
            "-u", cfg.get("MU_DB_USER", "muweb"),
            "--single-transaction", "--quick", "--lock-tables=false",
            "--databases", cfg.get("MU_DB_NAME", "web_wan"),
        ]
        artifacts.append(mysqldump_gz(cmd, out_dir / "mu-web-wan.sql.gz", env, "mu:web_wan"))
    return artifacts


def backup_dhzg(out_dir: pathlib.Path) -> list[dict]:
    out_dir.mkdir(parents=True, exist_ok=True)
    return [sqlite_online_backup(pathlib.Path("/data2/dhzg/dhzg.db"), out_dir / "dhzg.db.gz")]


def backup_kop(out_dir: pathlib.Path) -> list[dict]:
    out_dir.mkdir(parents=True, exist_ok=True)
    data_dir = pathlib.Path("/var/lib/kop/data")
    return [
        sqlite_online_backup(data_dir / f"{name}.db", out_dir / f"kop-{name}.db.gz")
        for name in ("account", "gamedb", "trade")
    ]


def detect_xianmeng_admin_url() -> str | None:
    import urllib.request
    candidate = os.environ.get("XIANMENG_DEFAULT_ADMIN_URL", "http://127.0.0.1:8082")
    try:
        with urllib.request.urlopen(f"{candidate.rstrip('/')}/health", timeout=2) as r:
            if r.status == 200:
                return candidate
    except Exception:
        return None
    return None


def fetch_xianmeng_admin_token() -> str | None:
    tok = os.environ.get("XIANMENG_ADMIN_TOKEN")
    if tok:
        return tok
    import urllib.request
    api = os.environ.get("K3AS_APISERVER", "http://192.168.31.57:6443").rstrip("/")
    try:
        with urllib.request.urlopen(f"{api}/api/v1/namespaces/game-xianmeng/secrets/xianmeng-secret", timeout=5) as r:
            obj = json.loads(r.read().decode("utf-8"))
            val = (obj.get("data") or {}).get("XIANMENG_ADMIN_TOKEN", "")
            return val.strip() or None
    except Exception:
        return None


def backup_xianmeng(
    out_dir: pathlib.Path, db_override: str | None, admin_url: str | None
) -> list[dict]:
    url = admin_url or os.environ.get("XIANMENG_ADMIN_URL") or detect_xianmeng_admin_url()
    if url:
        import urllib.request
        t0 = time.monotonic()
        hdrs = {}
        tok = fetch_xianmeng_admin_token()
        if tok:
            hdrs["X-Admin-Token"] = tok
        req = urllib.request.Request(f"{url.rstrip('/')}/admin/backup", data=b"", headers=hdrs, method="POST")
        with urllib.request.urlopen(req, timeout=60) as resp:
            info = json.loads(resp.read().decode("utf-8"))
        if not info.get("ok") or not info.get("backup_path"):
            raise RuntimeError(f"xianmeng /admin/backup failed: {info}")
        raw_bak = str(info["backup_path"])
        workdir = pathlib.Path(os.environ.get("XIANMENG_WORKDIR", "/data/xianmeng"))
        if raw_bak.startswith("/srv/xianmeng/"):
            bak = workdir / raw_bak.removeprefix("/srv/xianmeng/")
        else:
            bak = pathlib.Path(raw_bak)
            if not bak.is_absolute():
                bak = workdir / bak
        db_log = bak.with_suffix(".db-log")
        if db_log.exists() and db_log.stat().st_size > 0:
            raise RuntimeError(f"xianmeng hot backup left non-empty MVCC log: {db_log} ({db_log.stat().st_size} bytes)")
        out_dir.mkdir(parents=True, exist_ok=True)
        meta = compress_file(bak, out_dir / "xianmeng.sqlite.gz")
        meta["source"] = str(bak)
        meta["engine"] = "sqlite-turso-mvcc-hot-backup"
        meta["elapsed_ms"] = int((time.monotonic() - t0) * 1000)
        for sidecar in (bak, db_log, pathlib.Path(f"{bak}-wal"), pathlib.Path(f"{bak}-shm")):
            try:
                sidecar.unlink()
            except OSError:
                pass
        return [meta]
    db_path = pathlib.Path(db_override or os.environ.get("XIANMENG_DB", "/data/xianmeng/data/xianmeng.sqlite"))
    if not db_path.exists():
        return []
    out_dir.mkdir(parents=True, exist_ok=True)
    return [sqlite_online_backup(db_path, out_dir / "xianmeng.sqlite.gz")]


def prune_expired(backup_root: pathlib.Path, retain_days: int) -> list[str]:
    cutoff = time.time() - retain_days * 86400
    pruned = []
    if not backup_root.exists():
        return pruned
    for entry in sorted(backup_root.iterdir()):
        if entry.is_dir() and len(entry.name) == 15 and entry.name[8] == "-":
            if entry.stat().st_mtime < cutoff:
                shutil.rmtree(entry)
                pruned.append(entry.name)
    return pruned


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--node", choices=["node02", "node04", "local"], required=True)
    ap.add_argument("--game", default="all")
    ap.add_argument("--backup-root", default=None)
    ap.add_argument("--retain-days", type=int, default=14)
    ap.add_argument("--xianmeng-db", default=None)
    ap.add_argument("--xianmeng-admin-url", default=None)
    args = ap.parse_args()

    default_root = "/data2/k3as-backups/games" if args.node == "node02" else "/data/k3as-backups/games"
    backup_root = pathlib.Path(args.backup_root or default_root)
    stamp = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%d-%H%M%S")
    snap_dir = backup_root / stamp
    snap_dir.mkdir(parents=True, exist_ok=True)

    node_games = {
        "node02": ["mu", "dhzg", "kop"],
        "node04": ["maple", "xianmeng"],
        "local": ["xianmeng"],
    }[args.node]
    selected = node_games if args.game == "all" else [g.strip() for g in args.game.split(",") if g.strip()]

    manifest = {"timestamp_utc": stamp, "node": args.node, "retain_days": args.retain_days, "games": {}}
    for g in selected:
        gdir = snap_dir / g
        if g == "maple":
            arts = backup_maple(gdir)
        elif g == "mu":
            arts = backup_mu(gdir)
        elif g == "dhzg":
            arts = backup_dhzg(gdir)
        elif g == "kop":
            arts = backup_kop(gdir)
        elif g == "xianmeng":
            arts = backup_xianmeng(gdir, args.xianmeng_db, args.xianmeng_admin_url)
        else:
            raise SystemExit(f"unknown game: {g}")
        manifest["games"][g] = {"status": "backed_up" if arts else "skipped_not_staged_yet", "artifacts": arts}

    manifest["pruned_snapshots"] = prune_expired(backup_root, args.retain_days)
    (snap_dir / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({"snapshot_dir": str(snap_dir), "node": args.node, "games": {k: len(v["artifacts"]) for k, v in manifest["games"].items()}}))


if __name__ == "__main__":
    main()
