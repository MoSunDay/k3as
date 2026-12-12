#!/usr/bin/env python3
"""Isolated directory restore & integrity drill for k3as game backups (TODO 06-3).

Extracts every artifact in a snapshot directory into a private temporary directory,
verifies SHA256 checksums, runs SQLite/Turso-MVCC PRAGMA integrity_check + table/row
counts (and optional native Turso reopen) or MySQL mysqldump header/footer/DDL/DML
checks, and cleans up. NEVER touches live DBs.
"""

import argparse
import gzip
import hashlib
import json
import os
import pathlib
import shutil
import sqlite3
import subprocess
import tempfile

SQLITE_MAGIC = b"SQLite format 3\x00"


def sha256_file(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def verify_turso_native_reopen(db_path: pathlib.Path, workdir: pathlib.Path, turso_bin: pathlib.Path) -> dict:
    out_path = workdir / f"turso-recheck-{db_path.name}"
    res = subprocess.run(
        [str(turso_bin), "backup", "--source", str(db_path), "--out", str(out_path)],
        capture_output=True, text=True, timeout=60,
    )
    if res.returncode != 0:
        raise RuntimeError(f"turso native reopen failed ({res.returncode}): {res.stderr.strip()}")
    payload = json.loads(res.stdout.strip().splitlines()[-1])
    assert payload.get("ok") is True and out_path.exists() and out_path.stat().st_size > 0, payload
    return {"ok": True, "recheck_bytes": out_path.stat().st_size}


def verify_sqlite_gz(gz_path: pathlib.Path, workdir: pathlib.Path, turso_bin: str | None) -> dict:
    db_path = workdir / gz_path.name.removesuffix(".gz")
    with gzip.open(gz_path, "rb") as fi, db_path.open("wb") as fo:
        shutil.copyfileobj(fi, fo, length=1024 * 1024)
    raw_bytes = db_path.stat().st_size
    with db_path.open("rb") as f:
        header = f.read(100)
    assert len(header) >= 100 and header[:16] == SQLITE_MAGIC, f"invalid SQLite magic in {gz_path}"

    is_turso_mvcc = header[18:20] == b"\xff\xff"
    inspect_path = db_path
    turso_reopen = None
    if is_turso_mvcc:
        # Turso MVCC marks SQLite header version bytes [18:20] = 0xff,0xff so standard
        # libsqlite3 refuses direct writes; verify B-tree pages on a separate read-only copy
        # with version bytes normalized to 1,1, and natively reopen the unmodified file when available.
        inspect_path = workdir / f"inspect-{db_path.name}"
        buf = bytearray(db_path.read_bytes())
        buf[18] = 1
        buf[19] = 1
        inspect_path.write_bytes(buf)
        candidate = pathlib.Path(turso_bin) if turso_bin else pathlib.Path(
            os.environ.get("XIANMENG_SERVER_BIN", "/data/xianmeng/bin/game-server")
        )
        if candidate.is_file() and os.access(candidate, os.X_OK):
            turso_reopen = verify_turso_native_reopen(db_path, workdir, candidate)

    conn = sqlite3.connect(f"file:{inspect_path}?mode=ro", uri=True)
    try:
        chk = conn.execute("PRAGMA integrity_check;").fetchone()
        assert chk and chk[0] == "ok", f"integrity_check failed: {chk}"
        tables = [
            r[0]
            for r in conn.execute(
                "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%';"
            ).fetchall()
        ]
        total_rows = 0
        for t in tables:
            quoted = t.replace("\"", "\"\"")
            total_rows += conn.execute(f'SELECT COUNT(*) FROM "{quoted}";').fetchone()[0]
        res = {
            "format": "turso-mvcc-sqlite3" if is_turso_mvcc else "sqlite3",
            "integrity": "ok",
            "tables": len(tables),
            "rows": total_rows,
            "raw_bytes": raw_bytes,
        }
        if turso_reopen is not None:
            res["turso_native_reopen"] = turso_reopen
        return res
    finally:
        conn.close()


def verify_mysql_gz(gz_path: pathlib.Path, workdir: pathlib.Path) -> dict:
    sql_path = workdir / gz_path.name.removesuffix(".gz")
    with gzip.open(gz_path, "rb") as fi, sql_path.open("wb") as fo:
        shutil.copyfileobj(fi, fo, length=1024 * 1024)
    has_header, has_footer = False, False
    create_tables, insert_stmts = 0, 0
    with sql_path.open("r", encoding="utf-8", errors="replace") as f:
        for line in f:
            if "MySQL dump" in line or "MariaDB dump" in line:
                has_header = True
            if "Dump completed" in line:
                has_footer = True
            if line.startswith("CREATE TABLE"):
                create_tables += 1
            elif line.startswith("INSERT INTO"):
                insert_stmts += 1
    assert has_header and has_footer, f"incomplete mysqldump in {gz_path} (header={has_header}, footer={has_footer})"
    assert create_tables > 0, f"zero CREATE TABLE statements in {gz_path}"
    return {
        "dump_complete": True,
        "create_tables": create_tables,
        "insert_batches": insert_stmts,
        "raw_bytes": sql_path.stat().st_size,
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--snapshot-dir", required=True)
    ap.add_argument("--game", default="all")
    ap.add_argument("--turso-bin", default=None)
    args = ap.parse_args()

    snap = pathlib.Path(args.snapshot_dir)
    manifest = json.loads((snap / "manifest.json").read_text(encoding="utf-8"))
    report = {"snapshot_dir": str(snap), "node": manifest.get("node"), "verified": {}}
    checked_count = 0

    with tempfile.TemporaryDirectory(prefix="k3as-restore-drill-") as td:
        workdir = pathlib.Path(td)
        for game, info in manifest.get("games", {}).items():
            if args.game != "all" and game != args.game:
                continue
            g_res = []
            for art in info.get("artifacts", []):
                gz = snap / game / art["file"]
                sha_file = snap / game / f"{art['file']}.sha256"
                assert gz.exists() and sha_file.exists(), f"missing backup/sha256: {gz}"
                got_sha = sha256_file(gz)
                expected_sha = sha_file.read_text(encoding="utf-8").split()[0]
                assert got_sha == art["sha256"] == expected_sha, f"sha256 mismatch for {gz}"
                if art["engine"].startswith("sqlite"):
                    detail = verify_sqlite_gz(gz, workdir, args.turso_bin)
                else:
                    detail = verify_mysql_gz(gz, workdir)
                detail["file"] = art["file"]
                detail["sha256_ok"] = True
                g_res.append(detail)
                checked_count += 1
            report["verified"][game] = g_res

    assert checked_count > 0, "no backup artifacts verified"
    print(json.dumps(report, indent=2))
    print(f"RESTORE-DRILL PASS: {checked_count} backup archive(s) verified in isolated temp dir")


if __name__ == "__main__":
    main()
