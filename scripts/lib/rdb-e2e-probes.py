#!/usr/bin/env python3
"""Pure-functional wire probes for scripts/rdb-cluster-e2e.sh (0 classes)."""

import hashlib
import json
import secrets
import socket
import struct
import sys
import time
import urllib.error
import urllib.request


def resp_enc(args):
    parts = [f"*{len(args)}\r\n".encode()]
    for a in args:
        b = a.encode() if isinstance(a, str) else a
        parts.append(f"${len(b)}\r\n".encode() + b + b"\r\n")
    return b"".join(parts)


def resp_exec(addr, tok, args):
    h, p = addr.rsplit(":", 1)
    with socket.create_connection((h, int(p)), timeout=5) as s:
        s.sendall(resp_enc(["AUTH", tok]))
        auth_rep = s.recv(4096)
        assert auth_rep.startswith(b"+OK"), f"AUTH failed on {addr}: {auth_rep!r}"
        s.sendall(resp_enc(args))
        return s.recv(4096).decode(errors="replace")


def hrana_sql(addr, tok, stmts):
    payload = json.dumps(
        {"requests": [{"type": "execute", "stmt": {"sql": q}} for q in stmts]}
    ).encode()
    req = urllib.request.Request(
        f"http://{addr}/v2/pipeline",
        data=payload,
        method="POST",
        headers={"Content-Type": "application/json", "Authorization": f"Bearer {tok}"},
    )
    with urllib.request.urlopen(req, timeout=5) as r:
        assert r.status == 200, f"Hrana HTTP {r.status}"
        return json.loads(r.read().decode())


def s3_req(addr, tok, method, path, data=None):
    req = urllib.request.Request(
        f"http://{addr}{path}",
        data=data,
        method=method,
        headers={"Authorization": f"Bearer {tok}"},
    )
    with urllib.request.urlopen(req, timeout=10) as r:
        return r.status, r.read()


def probe_mysql_greeting(addr):
    h, p = addr.rsplit(":", 1)
    with socket.create_connection((h, int(p)), timeout=5) as s:
        hdr = s.recv(4)
        assert len(hdr) == 4, f"MySQL short header from {addr}"
        pkt_len = hdr[0] | (hdr[1] << 8) | (hdr[2] << 16)
        payload = s.recv(pkt_len)
        assert len(payload) >= 2 and payload[0] == 10, f"bad MySQL v10 greeting on {addr}: {payload[:12]!r}"


def probe_pgwire_ssl_reply(addr):
    h, p = addr.rsplit(":", 1)
    with socket.create_connection((h, int(p)), timeout=5) as s:
        # Standard PostgreSQL SSLRequest: len=8, code=80877103
        s.sendall(struct.pack("!II", 8, 80877103))
        rep = s.recv(1)
        assert rep in (b"N", b"S"), f"bad PGWire SSLRequest reply on {addr}: {rep!r}"


def probe_nfs_mount_null(addr):
    h, p = addr.rsplit(":", 1)
    xid = 0x12345678
    call = struct.pack("!IIIIIIIIII", xid, 0, 2, 100005, 3, 0, 0, 0, 0, 0)
    with socket.create_connection((h, int(p)), timeout=5) as s:
        s.sendall(struct.pack("!I", 0x80000000 | len(call)) + call)
        ln = struct.unpack("!I", s.recv(4))[0] & 0x7FFFFFFF
        rxid, mtype, rstat, _vf, _vl, astat = struct.unpack("!IIIIII", s.recv(ln)[:24])
        assert rxid == xid and mtype == 1 and rstat == 0 and astat == 0, "bad MOUNT NULL reply"


def probe_admin_auth(addr, tok):
    # Anonymous GET /admin/k3as/topology MUST return 401 when token is configured.
    try:
        urllib.request.urlopen(f"http://{addr}/admin/k3as/topology", timeout=5)
        raise AssertionError("expected 401 on anonymous /admin/k3as/topology")
    except urllib.error.HTTPError as e:
        assert e.code == 401, f"expected 401, got {e.code}"
    req = urllib.request.Request(
        f"http://{addr}/admin/k3as/topology",
        headers={"Authorization": f"Bearer {tok}"},
    )
    with urllib.request.urlopen(req, timeout=5) as r:
        assert r.status == 200
        topo = json.loads(r.read().decode())
        assert "nodes" in topo


def cmd_alloc(argv):
    n = int(argv[0])
    socks = [socket.socket(socket.AF_INET, socket.SOCK_STREAM) for _ in range(n)]
    for s in socks:
        s.bind(("127.0.0.1", 0))
    ports = [str(s.getsockname()[1]) for s in socks]
    for s in socks:
        s.close()
    print(" ".join(ports + [secrets.token_hex(12), secrets.token_hex(8)]))


def cmd_data_plane(argv):
    (
        tok, s_resp, a1_resp, a2_resp,
        s_hrana, a1_hrana, a2_hrana,
        s_s3, a1_s3, a2_s3,
        nfs_addr, s_mysql, s_pg,
    ) = argv

    # R2: RESP Single-WAL replication
    assert resp_exec(s_resp, tok, ["SET", "k3as:e2e:kv", "replicated-value-42"]).startswith("+OK")
    for label, addr in [("agent-1", a1_resp), ("agent-2", a2_resp)]:
        got = ""
        for _ in range(50):
            got = resp_exec(addr, tok, ["GET", "k3as:e2e:kv"])
            if "replicated-value-42" in got:
                break
            time.sleep(0.04)
        assert "replicated-value-42" in got, f"R2 FAIL on {label}: {got!r}"
    print("OK   R2  RESP SET on Leader replicated via Single-WAL to both Agent Followers")

    # R3: SQL Hrana DDL+INSERT+SELECT across all 3 nodes
    res_w = hrana_sql(s_hrana, tok, [
        "CREATE TABLE IF NOT EXISTS e2e_items (id INTEGER PRIMARY KEY, name TEXT)",
        "INSERT INTO e2e_items (id, name) VALUES (1, 'orkv-cluster-ok')",
    ])
    assert all(x.get("type") == "ok" for x in res_w.get("results", [])), f"R3 write err: {res_w}"
    for label, addr in [("server", s_hrana), ("agent-1", a1_hrana), ("agent-2", a2_hrana)]:
        ok, last = False, None
        for _ in range(60):
            last = hrana_sql(addr, tok, ["SELECT id, name FROM e2e_items WHERE id = 1"])
            rows = last.get("results", [{}])[0].get("response", {}).get("result", {}).get("rows", [])
            if rows and any(c.get("value") == "orkv-cluster-ok" for c in rows[0]):
                ok = True
                break
            time.sleep(0.05)
        assert ok, f"R3 FAIL on {label}: {last}"
    print("OK   R3  SQL Hrana DDL+INSERT on Leader replicated and readable on all 3 nodes")

    # R4: S3 inline + 40KiB Extent objects PUT on Leader -> GET on both Agents
    assert s3_req(s_s3, tok, "PUT", "/e2e-bucket", b"")[0] in (200, 204)
    small_body = b"k3as-distributed-inline-object"
    large_body = b"K3AS-EXTENT-CHUNK-DATA-0123456789abcdef" * 1024
    large_sha = hashlib.sha256(large_body).hexdigest()
    assert s3_req(s_s3, tok, "PUT", "/e2e-bucket/inline.txt", small_body)[0] in (200, 204)
    assert s3_req(s_s3, tok, "PUT", "/e2e-bucket/chunked.bin", large_body)[0] in (200, 204)
    for label, addr in [("agent-1", a1_s3), ("agent-2", a2_s3)]:
        got_s, got_l = b"", b""
        for _ in range(50):
            try:
                _, got_s = s3_req(addr, tok, "GET", "/e2e-bucket/inline.txt")
                _, got_l = s3_req(addr, tok, "GET", "/e2e-bucket/chunked.bin")
                if got_s == small_body and hashlib.sha256(got_l).hexdigest() == large_sha:
                    break
            except Exception:
                pass
            time.sleep(0.04)
        assert got_s == small_body and hashlib.sha256(got_l).hexdigest() == large_sha, f"R4 FAIL on {label}"
    print(f"OK   R4  S3 inline + 40KiB Extent objects PUT on Leader verified byte-for-byte on both Agents (sha256={large_sha[:12]})")

    # R5b: Server embedded anyhome NFSv3 live alongside RDB
    probe_nfs_mount_null(nfs_addr)

    # R7: Multi-protocol SQL fronts (MySQL greeting + PGWire SSLRequest + Hrana UPDATE/second DDL)
    probe_mysql_greeting(s_mysql)
    probe_pgwire_ssl_reply(s_pg)
    res_u = hrana_sql(s_hrana, tok, [
        "UPDATE e2e_items SET name = 'orkv-updated' WHERE id = 1",
        "CREATE TABLE IF NOT EXISTS e2e_audit (id INTEGER PRIMARY KEY, tag TEXT)",
        "INSERT INTO e2e_audit (id, tag) VALUES (7, 'r7-live-ddl')",
    ])
    assert all(x.get("type") == "ok" for x in res_u.get("results", [])), f"R7 write err: {res_u}"
    for label, addr in [("agent-1", a1_hrana), ("agent-2", a2_hrana)]:
        ok = False
        for _ in range(60):
            r = hrana_sql(addr, tok, ["SELECT tag FROM e2e_audit WHERE id = 7"])
            rows = r.get("results", [{}])[0].get("response", {}).get("result", {}).get("rows", [])
            if rows and any(c.get("value") == "r7-live-ddl" for c in rows[0]):
                ok = True
                break
            time.sleep(0.04)
        assert ok, f"R7 FAIL live DDL propagation on {label}"
    print("OK   R7  MySQL v10 + PGWire handshake live and Hrana UPDATE + second DDL propagated to Followers")


def main():
    cmd = sys.argv[1]
    rest = sys.argv[2:]
    if cmd == "alloc":
        cmd_alloc(rest)
    elif cmd == "data-plane":
        cmd_data_plane(rest)
    elif cmd == "resp-set":
        assert resp_exec(rest[0], rest[1], ["SET", rest[2], rest[3]]).startswith("+OK")
    elif cmd == "resp-get":
        addr, tok, key, want = rest
        got = ""
        for _ in range(50):
            got = resp_exec(addr, tok, ["GET", key])
            if want in got:
                return
            time.sleep(0.04)
        raise AssertionError(f"resp-get {key} on {addr}: expected {want!r}, got {got!r}")
    elif cmd == "admin-auth":
        probe_admin_auth(rest[0], rest[1])
    elif cmd == "nfs-null":
        probe_nfs_mount_null(rest[0])
    else:
        raise SystemExit(f"unknown probe command: {cmd}")


if __name__ == "__main__":
    main()
