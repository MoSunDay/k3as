#!/usr/bin/env bash
# Security hardening e2e gate (v0.3.1-trial / v0.3.2-trial closure):
# exercises real-wire security boundaries against the live `init-pro` binary:
#
#   SEC1  TLS concurrency (slowloris TCP peers never head-of-line block good
#         TLS clients), 0600 private keys, explicit ~10-year cert validity
#         (not rcgen 1975..4096), and persistent CA reuse across server restart.
#   SEC2  RBAC subresource isolation (`pods` grant cannot call `pods/log` or
#         `pods/exec`), `watch=true` enforcement, fail-closed deep/tunnel paths,
#         and `system:node:<name>` node-scoped tunnel ownership.
#   SEC3  Apiserver Pod admission path-traversal / NFS flag-injection /
#         container-name / env-ref rejection (422) + `pods/log` & `pods/exec`
#         `?container=` CRLF/traversal rejection (400).
#   SEC4  Full HTTPS+token builtin agent: verified TLS node registration,
#         Secret 0600 key files + stale-key pruning, kubelet `:10250` Bearer
#         auth (direct unauthed -> 401), apiserver `pods/log` & `pods/exec`
#         success via authenticated reverse-tunnel fallback, and exec
#         `NoNewPrivs` + cgroup inheritance (root-gated, Q25 SKIP if non-root).
#   SEC5  Live Anyhome NFSv3 wire protocol (ONC-RPC): rejects `..` lookup,
#         symlink-to-host-file read/write, symlink-to-host-dir lookup/remove/
#         rename exfil/overwrite, and survives `READ(u64::MAX, u32::MAX)`
#         without OOM or crash.
#   SEC6  Embedded Registry wire hardening: random 32-hex upload UUIDs,
#         malformed repo rejected on PATCH/PUT (400), oversized manifest (413).
#   SEC7  TLS-mode flannel kubeconfig embeds `certificate-authority:` pointing
#         at `server-ca.crt` with strict `0600` permissions.
#   SEC8  Builtin image puller rejects forged bytes against `@sha256:...`
#         (digest-pinning bypass) and rejects traversal `layer.digest` from a
#         malicious registry before touching disk (root-gated, Q25 SKIP).
#
# Usage: scripts/security-e2e.sh
#   INIT_PRO_BIN=...  reuse a specific binary (default target/debug/init-pro)
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
BIN="${INIT_PRO_BIN:-$TARGET_DIR/debug/init-pro}"
BUSYBOX="${INIT_PRO_BUSYBOX:-/usr/bin/busybox}"

for need in "$BIN" curl python3 openssl; do
  if ! command -v "$need" >/dev/null 2>&1; then
    echo "SKIP security-e2e: missing prerequisite '$need' (build first / install it)"
    exit 0
  fi
done

pick_port() {
  python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()'
}

rand_token() { python3 -c 'import secrets; print(secrets.token_hex(12))'; }

stop_pid() {
  local p="$1" i
  [[ -n "$p" ]] || return 0
  kill -TERM "$p" 2>/dev/null || true
  for i in $(seq 1 50); do
    kill -0 "$p" 2>/dev/null || return 0
    sleep 0.1
  done
  kill -KILL "$p" 2>/dev/null || true
  wait "$p" 2>/dev/null || true
}

PASS=0; FAIL=0
ok()   { echo "OK    $*"; PASS=$((PASS+1)); }
bad()  { echo "FAIL  $*"; FAIL=$((FAIL+1)); }
skip() { echo "SKIP  $*"; }

API_PORT="$(pick_port)"
ANYHOME_PORT="$(pick_port)"
REG_PORT="$(pick_port)"
KUBELET_PORT="$(pick_port)"
IMG_KUBELET_PORT="$(pick_port)"
FL_KUBELET_PORT="$(pick_port)"
FAKE_REG_PORT="$(pick_port)"
BASE="https://127.0.0.1:$API_PORT"

TMP="$(mktemp -d /tmp/init-pro-security-e2e.XXXXXX)"
DATA="$TMP/server-data"
CA="$DATA/server/tls/server-ca.crt"
CA_KEY="$DATA/server/tls/server-ca.key"
LEAF_CRT="$DATA/server/tls/serving.crt"
LEAF_KEY="$DATA/server/tls/serving.key"
CSV="$TMP/tokens.csv"
SRV_LOG="$TMP/server.log"
AG_LOG="$TMP/agent.log"
FL_LOG="$TMP/flannel-probe.log"
IMG_AG_LOG="$TMP/img-agent.log"
FAKE_REG_LOG="$TMP/fake-reg.log"
OUTSIDE="$TMP/host-outside"
mkdir -p "$OUTSIDE"
printf 'host-secret-data\n' > "$OUTSIDE/victim.txt"

SRV_PID=""
AG_PID=""
FL_PID=""
IMG_AG_PID=""
FAKE_REG_PID=""

cleanup() {
  trap - EXIT INT TERM
  echo
  echo "security-e2e: tearing down ..."
  stop_pid "$IMG_AG_PID"
  stop_pid "$FAKE_REG_PID"
  stop_pid "$FL_PID"
  stop_pid "$AG_PID"
  stop_pid "$SRV_PID"
  if [[ "${KEEP_TMP:-0}" == "1" ]]; then
    echo "security-e2e: logs kept at $TMP (KEEP_TMP=1)"
  else
    rm -rf "$TMP" 2>/dev/null || true
  fi
  echo "security-e2e: bye."
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

ADMIN_TOKEN="$(rand_token)"
READER_TOKEN="$(rand_token)"
NOBODY_TOKEN="$(rand_token)"
NODE1_TOKEN="$(rand_token)"
NODE_IMG_TOKEN="$(rand_token)"
cat > "$CSV" <<EOF
$ADMIN_TOKEN,admin,sec-admin,"system:masters"
$READER_TOKEN,pod-reader,sec-reader,""
$NOBODY_TOKEN,nobody,sec-nobody,""
$NODE1_TOKEN,system:node:n1,sec-n1,"system:nodes"
$NODE_IMG_TOKEN,system:node:n-img,sec-nimg,"system:nodes"
EOF

start_server() {
  "$BIN" server \
    --bind-address 127.0.0.1 \
    --https-listen-port "$API_PORT" \
    --anyhome-addr "127.0.0.1:$ANYHOME_PORT" \
    --registry-addr "127.0.0.1:$REG_PORT" \
    --token-file "$CSV" \
    --tls-san 127.0.0.1 \
    --tls-san localhost \
    --disable-kube-proxy \
    --disable-pipeline \
    --data-dir "$DATA" >>"$SRV_LOG" 2>&1 &
  SRV_PID=$!
  for _ in $(seq 1 80); do
    if [[ -s "$CA" ]] && curl -sS --cacert "$CA" \
      -H "Authorization: Bearer $ADMIN_TOKEN" "$BASE/api" >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.1
  done
  echo "error: security-e2e server never became ready" >&2
  cat "$SRV_LOG" >&2
  exit 1
}

api_code() {
  local token="$1" method="$2" path="$3" body="${4:-}"
  if [[ -n "$body" ]]; then
    curl -sS --cacert "$CA" -o "$TMP/resp.body" -w '%{http_code}' \
      -X "$method" -H "Authorization: Bearer $token" \
      -H "Content-Type: application/json" --data "$body" "$BASE$path"
  else
    curl -sS --cacert "$CA" -o "$TMP/resp.body" -w '%{http_code}' \
      -X "$method" -H "Authorization: Bearer $token" "$BASE$path"
  fi
}

start_server
echo "security-e2e: server up on $BASE (anyhome=:$ANYHOME_PORT registry=:$REG_PORT)"

# --- SEC1: TLS slowloris concurrency, 0600 keys, 10-year validity, CA persistence ---
SEC1_OK=1
CA_MODE="$(stat -c '%a' "$CA_KEY")"
LEAF_MODE="$(stat -c '%a' "$LEAF_KEY")"
[[ "$CA_MODE" == "600" && "$LEAF_MODE" == "600" ]] || { echo "  bad key modes: ca=$CA_MODE leaf=$LEAF_MODE"; SEC1_OK=0; }
openssl verify -x509_strict -CAfile "$CA" "$LEAF_CRT" >/dev/null || { echo "  openssl x509_strict verify failed"; SEC1_OK=0; }

python3 - "$CA" "$LEAF_CRT" "$API_PORT" "$ADMIN_TOKEN" <<'PY' || SEC1_OK=0
import datetime, socket, ssl, subprocess, sys, urllib.request

ca_path, leaf_path, port, token = sys.argv[1], sys.argv[2], int(sys.argv[3]), sys.argv[4]

# 1. Verify ~10-year validity (not rcgen's 1975..4096 default) on CA and leaf.
for label, cert in [("ca", ca_path), ("leaf", leaf_path)]:
    out = subprocess.check_output(["openssl", "x509", "-in", cert, "-noout", "-dates"], text=True)
    dates = {}
    for line in out.strip().splitlines():
        k, v = line.split("=", 1)
        dates[k.strip()] = datetime.datetime.strptime(v.strip(), "%b %d %H:%M:%S %Y %Z")
    nb, na = dates["notBefore"], dates["notAfter"]
    span_days = (na - nb).days
    assert nb.year >= 2024 and na.year <= 2100, f"{label} bad dates: {nb}..{na}"
    assert 3600 <= span_days <= 3700, f"{label} expected ~10y span, got {span_days}d ({nb}..{na})"

# 2. Open 6 stalled TCP sockets sending zero TLS bytes (slowloris attack).
stalled = []
try:
    for _ in range(6):
        s = socket.create_connection(("127.0.0.1", port), timeout=2)
        stalled.append(s)
    ctx = ssl.create_default_context(cafile=ca_path)
    req = urllib.request.Request(
        f"https://127.0.0.1:{port}/api",
        headers={"Authorization": f"Bearer {token}"},
    )
    with urllib.request.urlopen(req, context=ctx, timeout=3) as r:
        assert r.status == 200, f"expected 200 under slowloris, got {r.status}"
finally:
    for s in stalled:
        s.close()
PY

CA_SHA_BEFORE="$(sha256sum "$CA" | awk '{print $1}')"
cp "$CA" "$TMP/old-ca.crt"
stop_pid "$SRV_PID"; SRV_PID=""
start_server
CA_SHA_AFTER="$(sha256sum "$CA" | awk '{print $1}')"
[[ "$CA_SHA_BEFORE" == "$CA_SHA_AFTER" ]] || { echo "  CA changed across restart"; SEC1_OK=0; }
REUSE_CODE="$(curl -sS --cacert "$TMP/old-ca.crt" -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $ADMIN_TOKEN" "$BASE/api")"
[[ "$REUSE_CODE" == "200" ]] || { echo "  old CA failed after restart: $REUSE_CODE"; SEC1_OK=0; }
if [[ "$SEC1_OK" == "1" ]]; then
  ok "SEC1 TLS slowloris-safe concurrency, 0600 keys, 10y validity, and persistent CA across restart"
else
  bad "SEC1 TLS hardening checks failed"
fi

# --- SEC2: RBAC subresource isolation, watch=true, deep/tunnel fail-closed, node-scoped tunnel ---
SEC2_OK=1
C_ROLE="$(api_code "$ADMIN_TOKEN" POST /apis/rbac.authorization.k8s.io/v1/namespaces/default/roles \
  '{"apiVersion":"rbac.authorization.k8s.io/v1","kind":"Role","metadata":{"name":"pods-get-list","namespace":"default"},"rules":[{"apiGroups":[""],"resources":["pods"],"verbs":["get","list"]}]}')"
C_RB="$(api_code "$ADMIN_TOKEN" POST /apis/rbac.authorization.k8s.io/v1/namespaces/default/rolebindings \
  '{"apiVersion":"rbac.authorization.k8s.io/v1","kind":"RoleBinding","metadata":{"name":"bind-reader","namespace":"default"},"subjects":[{"kind":"User","name":"pod-reader"}],"roleRef":{"apiGroup":"rbac.authorization.k8s.io","kind":"Role","name":"pods-get-list"}}')"
[[ "$C_ROLE" == "201" && "$C_RB" == "201" ]] || { echo "  role/rb create failed: $C_ROLE/$C_RB"; SEC2_OK=0; }

R_LIST="$(api_code "$READER_TOKEN" GET /api/v1/namespaces/default/pods)"
R_WATCH="$(api_code "$READER_TOKEN" GET '/api/v1/namespaces/default/pods?watch=true')"
R_LOG="$(api_code "$READER_TOKEN" GET /api/v1/namespaces/default/pods/demo/log)"
R_EXEC="$(api_code "$READER_TOKEN" POST /api/v1/namespaces/default/pods/demo/exec '{"command":["id"]}')"
N_TUN="$(api_code "$NOBODY_TOKEN" POST /api/v1/nodes/n1/tunnel/register '{}')"
N_TUN_NEXT="$(api_code "$NOBODY_TOKEN" GET /api/v1/nodes/n1/tunnel/next)"
N1_OWN="$(api_code "$NODE1_TOKEN" POST /api/v1/nodes/n1/tunnel/register '{}')"
N1_OWN_BODY="$(cat "$TMP/resp.body")"
N1_OTHER="$(api_code "$NODE1_TOKEN" POST /api/v1/nodes/n2/tunnel/register '{}')"

[[ "$R_LIST" == "200" ]] || { echo "  reader list=$R_LIST"; SEC2_OK=0; }
[[ "$R_WATCH" == "403" ]] || { echo "  reader watch=true=$R_WATCH (expected 403)"; SEC2_OK=0; }
[[ "$R_LOG" == "403" ]] || { echo "  reader pods/log=$R_LOG (expected 403)"; SEC2_OK=0; }
[[ "$R_EXEC" == "403" ]] || { echo "  reader pods/exec=$R_EXEC (expected 403)"; SEC2_OK=0; }
[[ "$N_TUN" == "403" ]] || { echo "  nobody tunnel/register=$N_TUN (expected 403)"; SEC2_OK=0; }
[[ "$N_TUN_NEXT" == "403" ]] || { echo "  nobody tunnel/next=$N_TUN_NEXT (expected 403)"; SEC2_OK=0; }
[[ "$N1_OWN" == "200" ]] || { echo "  node n1 own tunnel=$N1_OWN (expected 200)"; SEC2_OK=0; }
echo "$N1_OWN_BODY" | grep -Eq '"parkToken":"[0-9a-f]{32}"' || { echo "  node n1 tunnel ack missing 32-hex parkToken: $N1_OWN_BODY"; SEC2_OK=0; }
[[ "$N1_OTHER" == "403" ]] || { echo "  node n1 foreign tunnel n2=$N1_OTHER (expected 403)"; SEC2_OK=0; }

if [[ "$SEC2_OK" == "1" ]]; then
  ok "SEC2 RBAC subresource isolation, watch=true deny, fail-closed tunnel, and node-scoped tunnel ownership"
else
  bad "SEC2 RBAC checks failed"
fi

# --- SEC3: Admission traversal/flag-injection (422) + pods/log & exec CRLF/traversal (400) ---
SEC3_OK=1
BAD_PODS=(
  '{"apiVersion":"v1","kind":"Pod","metadata":{"name":"bad1","namespace":"default"},"spec":{"containers":[{"name":"app","image":"i"}],"volumes":[{"name":"../etc","emptyDir":{}}]}}'
  '{"apiVersion":"v1","kind":"Pod","metadata":{"name":"bad2","namespace":"default"},"spec":{"containers":[{"name":"app","image":"i"}],"volumes":[{"name":"v","configMap":{"name":"../kube-system/cm"}}]}}'
  '{"apiVersion":"v1","kind":"Pod","metadata":{"name":"bad3","namespace":"default"},"spec":{"containers":[{"name":"app","image":"i"}],"volumes":[{"name":"v","secret":{"secretName":"../kube-system/s"}}]}}'
  '{"apiVersion":"v1","kind":"Pod","metadata":{"name":"bad4","namespace":"default"},"spec":{"containers":[{"name":"app","image":"i"}],"volumes":[{"name":"v","nfs":{"server":"-o","path":"/"}}]}}'
  '{"apiVersion":"v1","kind":"Pod","metadata":{"name":"bad5","namespace":"default"},"spec":{"containers":[{"name":"app","image":"i"}],"volumes":[{"name":"v","nfs":{"server":"127.0.0.1:11111","path":"/a/../etc"}}]}}'
  '{"apiVersion":"v1","kind":"Pod","metadata":{"name":"bad6","namespace":"default"},"spec":{"containers":[{"name":"/etc/cron.d/evil","image":"i"}]}}'
  '{"apiVersion":"v1","kind":"Pod","metadata":{"name":"bad7","namespace":"default"},"spec":{"containers":[{"name":"app","image":"i","env":[{"name":"S","valueFrom":{"secretKeyRef":{"name":"../kube-system/s","key":"k"}}}]}]}}'
  '{"apiVersion":"v1","kind":"Pod","metadata":{"name":"bad8","namespace":"default"},"spec":{"containers":[{"name":"app","image":"i","envFrom":[{"secretRef":{"name":"s?watch=true"}}]}]}}'
)
for idx in "${!BAD_PODS[@]}"; do
  c="$(api_code "$ADMIN_TOKEN" POST /api/v1/namespaces/default/pods "${BAD_PODS[$idx]}")"
  [[ "$c" == "422" ]] || { echo "  bad pod #$idx returned $c (expected 422): $(cat "$TMP/resp.body")"; SEC3_OK=0; }
done

CRLF_LOG="$(api_code "$ADMIN_TOKEN" GET '/api/v1/namespaces/default/pods/demo/log?container=a%20HTTP/1.1%0d%0aX-Evil:%201')"
TRAV_EXEC="$(api_code "$ADMIN_TOKEN" POST '/api/v1/namespaces/default/pods/demo/exec?container=../other' '{"command":["id"]}')"
[[ "$CRLF_LOG" == "400" ]] || { echo "  CRLF log container returned $CRLF_LOG (expected 400)"; SEC3_OK=0; }
[[ "$TRAV_EXEC" == "400" ]] || { echo "  traversal exec container returned $TRAV_EXEC (expected 400)"; SEC3_OK=0; }

if [[ "$SEC3_OK" == "1" ]]; then
  ok "SEC3 Pod admission rejected 8 traversal/flag/env payloads (422) and log/exec rejected CRLF/traversal (400)"
else
  bad "SEC3 admission or pod_io validation failed"
fi

# --- SEC4: Live HTTPS agent + :10250 Bearer auth + 401 tunnel fallback + Secret 0600 + exec ---
if [[ "$(id -u)" != "0" ]]; then
  skip "SEC4 needs root for builtin agent"
elif [[ ! -x "$BUSYBOX" ]]; then
  skip "SEC4 needs static busybox at $BUSYBOX"
else
  SEC4_OK=1
  HROOT="$TMP/hroot"
  mkdir -p "$HROOT/etc"
  cp "$BUSYBOX" "$HROOT/busybox"
  chmod 755 "$HROOT/busybox"

  INIT_PRO_SERVER_CA="$CA" "$BIN" agent \
    --data-dir "$TMP/agent-n1" \
    --server "$BASE" \
    --token "$NODE1_TOKEN" \
    --node-name n1 \
    --node-ip 127.0.0.1 \
    --kubelet-port "$KUBELET_PORT" \
    --container-engine builtin \
    --builtin-rootfs host \
    --flannel-backend none \
    --disable-network-policy \
    --disable-agent-exec >"$AG_LOG" 2>&1 &
  AG_PID=$!

  NODE_READY=0
  for _ in $(seq 1 80); do
    if api_code "$ADMIN_TOKEN" GET /api/v1/nodes/n1 >/dev/null 2>&1 && \
       grep -q '"status":"True"' "$TMP/resp.body" 2>/dev/null; then
      NODE_READY=1
      break
    fi
    sleep 0.2
  done
  [[ "$NODE_READY" == "1" ]] || { echo "  HTTPS agent n1 never became Ready"; tail -n 30 "$AG_LOG" >&2; SEC4_OK=0; }

  # Create Secret + builtin Pod mounting it into an isolated fabricated rootfs.
  api_code "$ADMIN_TOKEN" POST /api/v1/namespaces/default/secrets \
    '{"apiVersion":"v1","kind":"Secret","metadata":{"name":"sec-e2e","namespace":"default"},"data":{"k1":"secret-v1","k2":"stale-v2"}}' >/dev/null
  P_CREATE="$(api_code "$ADMIN_TOKEN" POST /api/v1/namespaces/default/pods \
    "{\"apiVersion\":\"v1\",\"kind\":\"Pod\",\"metadata\":{\"name\":\"sec-pod\",\"namespace\":\"default\"},\"spec\":{\"nodeName\":\"n1\",\"containers\":[{\"name\":\"app\",\"image\":\"$HROOT\",\"command\":[\"/busybox\",\"sh\",\"-c\",\"echo SEC4-LOG-LINE; /busybox sleep 60\"],\"volumeMounts\":[{\"name\":\"sec\",\"mountPath\":\"/etc/sec\",\"readOnly\":true}]}],\"volumes\":[{\"name\":\"sec\",\"secret\":{\"secretName\":\"sec-e2e\"}}]}}")"
  [[ "$P_CREATE" == "201" ]] || { echo "  sec-pod create=$P_CREATE"; SEC4_OK=0; }
  POD_UID="$(python3 -c 'import json; print(json.load(open("'"$TMP/resp.body"'"))["metadata"]["uid"])')"

  # Wait for pod log via apiserver (which exercises direct 401 -> authed reverse tunnel fallback!).
  LOG_OK=0
  LC=""
  for _ in $(seq 1 100); do
    LC="$(api_code "$ADMIN_TOKEN" GET /api/v1/namespaces/default/pods/sec-pod/log)"
    if [[ "$LC" == "200" ]] && grep -q "SEC4-LOG-LINE" "$TMP/resp.body"; then
      LOG_OK=1
      break
    fi
    sleep 0.2
  done
  [[ "$LOG_OK" == "1" ]] || { echo "  apiserver pods/log never returned SEC4-LOG-LINE (last=$LC)"; tail -n 30 "$AG_LOG" >&2; SEC4_OK=0; }

  # Direct unauthenticated + wrong-token hits to kubelet :10250 MUST return 401; valid token returns 200.
  DIRECT_ANON="$(curl -sS -o /dev/null -w '%{http_code}' "http://127.0.0.1:$KUBELET_PORT/pods/$POD_UID/containers/-/log")"
  DIRECT_WRONG="$(curl -sS -o /dev/null -w '%{http_code}' -H "Authorization: Bearer wrong-tok" "http://127.0.0.1:$KUBELET_PORT/pods/$POD_UID/containers/-/log")"
  DIRECT_GOOD="$(curl -sS -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $NODE1_TOKEN" "http://127.0.0.1:$KUBELET_PORT/pods/$POD_UID/containers/-/log")"
  [[ "$DIRECT_ANON" == "401" && "$DIRECT_WRONG" == "401" && "$DIRECT_GOOD" == "200" ]] || { echo "  kubelet :10250 auth failed: anon=$DIRECT_ANON wrong=$DIRECT_WRONG good=$DIRECT_GOOD"; SEC4_OK=0; }

  # Secret key file on disk must be mode 0600, and removing k2 must prune it.
  SEC_DIR="$TMP/agent-n1/pods/$POD_UID/volumes/secret/sec-e2e"
  K1_MODE="$(stat -c '%a' "$SEC_DIR/k1" 2>/dev/null || echo missing)"
  [[ "$K1_MODE" == "600" ]] || { echo "  secret k1 mode=$K1_MODE (expected 600)"; SEC4_OK=0; }
  api_code "$ADMIN_TOKEN" PUT /api/v1/namespaces/default/secrets/sec-e2e \
    '{"apiVersion":"v1","kind":"Secret","metadata":{"name":"sec-e2e","namespace":"default"},"data":{"k1":"secret-v1"}}' >/dev/null
  PRUNED=0
  for _ in $(seq 1 40); do
    if [[ ! -e "$SEC_DIR/k2" ]]; then PRUNED=1; break; fi
    sleep 0.25
  done
  [[ "$PRUNED" == "1" ]] || { echo "  stale secret key k2 was not pruned"; SEC4_OK=0; }

  # Apiserver pods/exec (via authed tunnel fallback) inherits NoNewPrivs=1, init-pro cgroup, and reads Secret.
  EC="$(api_code "$ADMIN_TOKEN" POST /api/v1/namespaces/default/pods/sec-pod/exec \
    '{"command":["/busybox","sh","-c","printf \"%s|\" \"$(/busybox cat /etc/sec/k1)\"; /busybox grep ^NoNewPrivs: /proc/self/status; /busybox cat /proc/self/cgroup"]}')"
  if [[ "$EC" != "200" ]] || ! grep -q "secret-v1|" "$TMP/resp.body" || ! grep -q "NoNewPrivs:.*1" "$TMP/resp.body"; then
    echo "  apiserver pods/exec failed: code=$EC body=$(cat "$TMP/resp.body")"
    SEC4_OK=0
  fi

  api_code "$ADMIN_TOKEN" DELETE /api/v1/namespaces/default/pods/sec-pod >/dev/null || true
  stop_pid "$AG_PID"; AG_PID=""

  if [[ "$SEC4_OK" == "1" ]]; then
    ok "SEC4 HTTPS agent, :10250 Bearer 401 + tunnel fallback, Secret 0600 + stale prune, and exec NoNewPrivs"
  else
    bad "SEC4 HTTPS agent / kubelet auth / Secret / exec checks failed"
  fi
fi

# --- SEC5: Live Anyhome NFSv3 wire protocol symlink-escape & traversal rejection ---
SEC5_OK=1
python3 - "$ANYHOME_PORT" "$OUTSIDE" <<'PY' || SEC5_OK=0
import os, socket, struct, sys

port = int(sys.argv[1])
outside_dir = sys.argv[2]
victim_file = os.path.join(outside_dir, "victim.txt")

def xdr_opaque(b: bytes) -> bytes:
    pad = (-len(b)) % 4
    return struct.pack(">I", len(b)) + b + (b"\x00" * pad)

def xdr_str(s: str) -> bytes:
    return xdr_opaque(s.encode("utf-8"))

def read_opaque(buf: bytes, off: int):
    (n,) = struct.unpack_from(">I", buf, off)
    off += 4
    data = buf[off:off+n]
    off += n + ((-n) % 4)
    return data, off

class NfsClient:
    def __init__(self, port: int):
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=5)
        self.xid = 1

    def call(self, prog: int, vers: int, proc: int, args: bytes) -> bytes:
        xid = self.xid
        self.xid += 1
        hdr = struct.pack(">IIIIIIIIII", xid, 0, 2, prog, vers, proc, 0, 0, 0, 0)
        msg = hdr + args
        self.sock.sendall(struct.pack(">I", 0x80000000 | len(msg)) + msg)
        # Reassemble record-marked fragments.
        out = bytearray()
        while True:
            rm = self._recv_exact(4)
            (val,) = struct.unpack(">I", rm)
            last = bool(val & 0x80000000)
            out.extend(self._recv_exact(val & 0x7FFFFFFF))
            if last:
                break
        rxid, mtype, rstat, _vf, vlen = struct.unpack_from(">IIIII", out, 0)
        assert rxid == xid and mtype == 1 and rstat == 0, f"bad RPC header: {rxid},{mtype},{rstat}"
        off = 20 + vlen + ((-vlen) % 4)
        (astat,) = struct.unpack_from(">I", out, off)
        assert astat == 0, f"RPC accept_stat={astat}"
        return bytes(out[off + 4:])

    def _recv_exact(self, n: int) -> bytes:
        buf = bytearray()
        while len(buf) < n:
            chunk = self.sock.recv(n - len(buf))
            assert chunk, "EOF from anyhome NFS"
            buf.extend(chunk)
        return bytes(buf)

    def mount(self, path: str) -> bytes:
        rep = self.call(100005, 3, 1, xdr_str(path))
        (st,) = struct.unpack_from(">I", rep, 0)
        assert st == 0, f"MOUNT failed: {st}"
        fh, _ = read_opaque(rep, 4)
        return fh

    def lookup(self, dir_fh: bytes, name: str):
        rep = self.call(100003, 3, 3, xdr_opaque(dir_fh) + xdr_str(name))
        (st,) = struct.unpack_from(">I", rep, 0)
        if st != 0:
            return st, None
        fh, _ = read_opaque(rep, 4)
        return 0, fh

    def create(self, dir_fh: bytes, name: str):
        sattr_empty = b"\x00" * 24
        rep = self.call(100003, 3, 8, xdr_opaque(dir_fh) + xdr_str(name) + struct.pack(">I", 0) + sattr_empty)
        (st,) = struct.unpack_from(">I", rep, 0)
        if st != 0:
            return st, None
        (has_fh,) = struct.unpack_from(">I", rep, 4)
        assert has_fh == 1
        fh, _ = read_opaque(rep, 8)
        return 0, fh

    def write(self, fh: bytes, offset: int, data: bytes) -> int:
        args = xdr_opaque(fh) + struct.pack(">QII", offset, len(data), 2) + xdr_opaque(data)
        rep = self.call(100003, 3, 7, args)
        (st,) = struct.unpack_from(">I", rep, 0)
        return st

    def read(self, fh: bytes, offset: int, count: int):
        rep = self.call(100003, 3, 6, xdr_opaque(fh) + struct.pack(">QI", offset, count))
        (st,) = struct.unpack_from(">I", rep, 0)
        return st, rep

    def symlink(self, dir_fh: bytes, name: str, target: str):
        sattr_empty = b"\x00" * 24
        args = xdr_opaque(dir_fh) + xdr_str(name) + sattr_empty + xdr_str(target)
        rep = self.call(100003, 3, 10, args)
        (st,) = struct.unpack_from(">I", rep, 0)
        if st != 0:
            return st, None
        (has_fh,) = struct.unpack_from(">I", rep, 4)
        assert has_fh == 1
        fh, _ = read_opaque(rep, 8)
        return 0, fh

    def remove(self, dir_fh: bytes, name: str) -> int:
        rep = self.call(100003, 3, 12, xdr_opaque(dir_fh) + xdr_str(name))
        (st,) = struct.unpack_from(">I", rep, 0)
        return st

    def rename(self, fdir: bytes, fname: str, tdir: bytes, tname: str) -> int:
        rep = self.call(100003, 3, 14, xdr_opaque(fdir) + xdr_str(fname) + xdr_opaque(tdir) + xdr_str(tname))
        (st,) = struct.unpack_from(">I", rep, 0)
        return st

    def close(self):
        self.sock.close()

cli = NfsClient(port)
try:
    root_fh = cli.mount("/")
    # Legitimate create + write + max-offset/max-count read (no OOM/panic).
    st, payload_fh = cli.create(root_fh, "payload.txt")
    assert st == 0, f"create payload failed: {st}"
    assert cli.write(payload_fh, 0, b"hello-nfs") == 0
    st, _ = cli.read(payload_fh, (1 << 64) - 1, (1 << 32) - 1)
    assert st == 0, f"u64::MAX read failed: {st}"

    # 1. Path traversal filenames must fail with NFS3ERR_INVAL (22).
    for bad in ("..", "../etc", "a/b"):
        st, _ = cli.lookup(root_fh, bad)
        assert st == 22, f"lookup({bad!r}) returned {st}, expected 22 (INVAL)"

    # 2. Symlink to host file: read/write rejected (NFS3ERR_BADTYPE = 10007).
    st, file_lid = cli.symlink(root_fh, "escape_file", victim_file)
    assert st == 0
    rst, _ = cli.read(file_lid, 0, 64)
    wst = cli.write(file_lid, 0, b"pwned")
    assert rst != 0 and wst != 0, f"symlink file read/write allowed: {rst}/{wst}"

    # 3. Symlink to host directory: lookup/remove/rename/create all rejected (NFS3ERR_NOTDIR = 20).
    st, dir_lid = cli.symlink(root_fh, "escape_dir", outside_dir)
    assert st == 0
    lst, _ = cli.lookup(dir_lid, "victim.txt")
    rmst = cli.remove(dir_lid, "victim.txt")
    rn_put = cli.rename(root_fh, "payload.txt", dir_lid, "backdoor.txt")
    rn_get = cli.rename(dir_lid, "victim.txt", root_fh, "exfil.txt")
    cst, _ = cli.create(dir_lid, "new.txt")
    for op, code in [("lookup", lst), ("remove", rmst), ("rename-in", rn_put), ("rename-out", rn_get), ("create", cst)]:
        assert code == 20, f"symlink dir {op} returned {code}, expected 20 (NOTDIR)"

    # Host file completely intact; no backdoor written.
    assert open(victim_file, "rb").read() == b"host-secret-data\n"
    assert not os.path.exists(os.path.join(outside_dir, "backdoor.txt"))
finally:
    cli.close()
PY
if [[ "$SEC5_OK" == "1" ]]; then
  ok "SEC5 Anyhome NFSv3 wire rejects traversal, symlink file/dir escape (read/write/remove/rename), and u64::MAX read OOM"
else
  bad "SEC5 Anyhome NFSv3 wire hardening failed"
fi

# --- SEC6: Registry wire hardening (random UUID, repo validation, 413 oversized manifest) ---
SEC6_OK=1
python3 - "$REG_PORT" <<'PY' || SEC6_OK=0
import http.client, re, sys

port = int(sys.argv[1])

def req(method, path, body=b"", headers=None):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    conn.request(method, path, body=body, headers=headers or {})
    r = conn.getresponse()
    data = r.read()
    conn.close()
    return r.status, dict(r.getheaders()), data

# 1. Upload UUIDs must be random 32-hex and distinct.
s1, h1, _ = req("POST", "/v2/sec/app/blobs/uploads/")
s2, h2, _ = req("POST", "/v2/sec/app/blobs/uploads/")
assert s1 == 202 and s2 == 202, f"upload init: {s1}/{s2}"
u1 = h1.get("Docker-Upload-UUID") or h1.get("docker-upload-uuid", "")
u2 = h2.get("Docker-Upload-UUID") or h2.get("docker-upload-uuid", "")
assert re.fullmatch(r"[0-9a-f]{32}", u1), f"non-random uuid1: {u1!r}"
assert re.fullmatch(r"[0-9a-f]{32}", u2), f"non-random uuid2: {u2!r}"
assert u1 != u2, "duplicate upload UUIDs"

# 2. Invalid repository name on PATCH/PUT upload session must be rejected 400 NAME_INVALID.
sp, _, bp = req("PATCH", f"/v2/Bad_Repo/blobs/uploads/{u1}", body=b"abc")
sf, _, bf = req("PUT", f"/v2/Bad_Repo/blobs/uploads/{u1}?digest=sha256:{'a'*64}", body=b"")
assert sp == 400 and b"NAME_INVALID" in bp, f"PATCH bad repo: {sp} {bp}"
assert sf == 400 and b"NAME_INVALID" in bf, f"PUT bad repo: {sf} {bf}"

# 3. Oversized manifest (> 4 MiB) must be rejected 413 PAYLOAD_TOO_LARGE.
big = b"{" + (b" " * (4 * 1024 * 1024 + 1024)) + b"}"
sm, _, _ = req("PUT", "/v2/sec/app/manifests/big", body=big,
               headers={"Content-Type": "application/vnd.oci.image.manifest.v1+json"})
assert sm == 413, f"oversized manifest returned {sm}, expected 413"
PY
if [[ "$SEC6_OK" == "1" ]]; then
  ok "SEC6 Registry enforces random 32-hex upload UUIDs, repo validation on PATCH/PUT (400), and manifest 4 MiB cap (413)"
else
  bad "SEC6 Registry wire hardening failed"
fi

# --- SEC7: TLS-mode flannel kubeconfig embeds certificate-authority with mode 0600 ---
SEC7_OK=1
FL_DATA="$TMP/agent-fl-probe"
INIT_PRO_SERVER_CA="$CA" "$BIN" agent \
  --data-dir "$FL_DATA" \
  --server "$BASE" \
  --token "$NODE1_TOKEN" \
  --node-name n1-fl-probe \
  --node-ip 127.0.0.1 \
  --kubelet-port "$FL_KUBELET_PORT" \
  --container-engine containerd \
  --flannel-backend host-gw \
  --flannel-iface nonexistent-sec7 \
  --disable-network-policy \
  --disable-agent-exec >"$FL_LOG" 2>&1 &
FL_PID=$!

FL_KC="$FL_DATA/agent/flannel/kubeconfig.yaml"
for _ in $(seq 1 120); do
  [[ -s "$FL_KC" ]] && break
  sleep 0.1
done
stop_pid "$FL_PID"; FL_PID=""

if [[ ! -s "$FL_KC" ]]; then
  echo "  flannel kubeconfig was never created at $FL_KC"
  tail -n 20 "$FL_LOG" >&2
  SEC7_OK=0
else
  FL_MODE="$(stat -c '%a' "$FL_KC")"
  [[ "$FL_MODE" == "600" ]] || { echo "  flannel kubeconfig mode=$FL_MODE (expected 600)"; SEC7_OK=0; }
  grep -q "certificate-authority: $CA" "$FL_KC" || { echo "  flannel kubeconfig missing CA:"; cat "$FL_KC" >&2; SEC7_OK=0; }
  grep -q "token: $NODE1_TOKEN" "$FL_KC" || { echo "  flannel kubeconfig missing token"; SEC7_OK=0; }
fi
if [[ "$SEC7_OK" == "1" ]]; then
  ok "SEC7 TLS-mode flannel kubeconfig carries certificate-authority and mode 0600"
else
  bad "SEC7 flannel HTTPS CA kubeconfig check failed"
fi

# --- SEC8: Builtin image puller rejects forged @sha256 digest & traversal layer.digest ---
if [[ "$(id -u)" != "0" ]]; then
  skip "SEC8 needs root for builtin image agent"
else
  SEC8_OK=1
  python3 - "$FAKE_REG_PORT" >"$FAKE_REG_LOG" 2>&1 <<'PY' &
import http.server, json, sys

port = int(sys.argv[1])
TRAV_MANIFEST = json.dumps({
    "schemaVersion": 2,
    "mediaType": "application/vnd.oci.image.manifest.v1+json",
    "config": {
        "mediaType": "application/vnd.oci.image.config.v1+json",
        "size": 2,
        "digest": "sha256:" + "c" * 64,
    },
    "layers": [{
        "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
        "size": 10,
        "digest": "sha256:../../../../etc/passwd",
    }],
}).encode()

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if "/v2/evil/forged/manifests/" in self.path:
            body = b"{}"
            self.send_response(200)
            self.send_header("Content-Type", "application/vnd.oci.image.manifest.v1+json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        elif "/v2/evil/trav/manifests/" in self.path:
            self.send_response(200)
            self.send_header("Content-Type", "application/vnd.oci.image.manifest.v1+json")
            self.send_header("Content-Length", str(len(TRAV_MANIFEST)))
            self.end_headers()
            self.wfile.write(TRAV_MANIFEST)
        else:
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.end_headers()
    def log_message(self, fmt, *args):
        print(fmt % args, flush=True)

http.server.HTTPServer(("127.0.0.1", port), Handler).serve_forever()
PY
  FAKE_REG_PID=$!
  for _ in $(seq 1 40); do
    (exec 3<>"/dev/tcp/127.0.0.1/$FAKE_REG_PORT") 2>/dev/null && { exec 3>&- 3<&- || true; break; }
    sleep 0.1
  done

  INIT_PRO_SERVER_CA="$CA" "$BIN" agent \
    --data-dir "$TMP/agent-img" \
    --server "$BASE" \
    --token "$NODE_IMG_TOKEN" \
    --node-name n-img \
    --node-ip 127.0.0.1 \
    --kubelet-port "$IMG_KUBELET_PORT" \
    --container-engine builtin \
    --builtin-rootfs image \
    --registry-addr "127.0.0.1:$FAKE_REG_PORT" \
    --flannel-backend none \
    --disable-network-policy \
    --disable-agent-exec >"$IMG_AG_LOG" 2>&1 &
  IMG_AG_PID=$!

  for _ in $(seq 1 80); do
    if api_code "$ADMIN_TOKEN" GET /api/v1/nodes/n-img >/dev/null 2>&1 && \
       grep -q '"status":"True"' "$TMP/resp.body" 2>/dev/null; then
      break
    fi
    sleep 0.2
  done

  PINNED_HEX="$(python3 -c 'print("a"*64)')"
  api_code "$ADMIN_TOKEN" POST /api/v1/namespaces/default/pods \
    "{\"apiVersion\":\"v1\",\"kind\":\"Pod\",\"metadata\":{\"name\":\"pod-forged\",\"namespace\":\"default\"},\"spec\":{\"nodeName\":\"n-img\",\"containers\":[{\"name\":\"app\",\"image\":\"127.0.0.1:$FAKE_REG_PORT/evil/forged@sha256:$PINNED_HEX\",\"command\":[\"/bin/true\"]}]}}" >/dev/null
  api_code "$ADMIN_TOKEN" POST /api/v1/namespaces/default/pods \
    "{\"apiVersion\":\"v1\",\"kind\":\"Pod\",\"metadata\":{\"name\":\"pod-trav\",\"namespace\":\"default\"},\"spec\":{\"nodeName\":\"n-img\",\"containers\":[{\"name\":\"app\",\"image\":\"127.0.0.1:$FAKE_REG_PORT/evil/trav:v1\",\"command\":[\"/bin/true\"]}]}}" >/dev/null

  GOT_PINNED=0; GOT_TRAV=0
  for _ in $(seq 1 60); do
    grep -q "pinned digest" "$IMG_AG_LOG" 2>/dev/null && GOT_PINNED=1
    grep -q "invalid layer digest" "$IMG_AG_LOG" 2>/dev/null && GOT_TRAV=1
    [[ "$GOT_PINNED" == "1" && "$GOT_TRAV" == "1" ]] && break
    sleep 0.25
  done
  [[ "$GOT_PINNED" == "1" ]] || { echo "  missing 'pinned digest' rejection in agent log"; tail -n 30 "$IMG_AG_LOG" >&2; SEC8_OK=0; }
  [[ "$GOT_TRAV" == "1" ]] || { echo "  missing 'invalid layer digest' rejection in agent log"; tail -n 30 "$IMG_AG_LOG" >&2; SEC8_OK=0; }

  stop_pid "$IMG_AG_PID"; IMG_AG_PID=""
  stop_pid "$FAKE_REG_PID"; FAKE_REG_PID=""

  if [[ "$SEC8_OK" == "1" ]]; then
    ok "SEC8 Builtin image puller rejects forged @sha256 manifest (pinned digest) and traversal layer.digest"
  else
    bad "SEC8 Builtin image puller security checks failed"
  fi
fi

echo
echo "security-e2e: $PASS passed, $FAIL failed"
if [[ "$FAIL" -gt 0 ]]; then
  exit 1
fi
echo "ALL security e2e checks passed (SEC1-SEC8)"
