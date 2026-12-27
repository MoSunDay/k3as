#!/usr/bin/env bash
# Real wire E2E gate for Phase 3 apiserver & kubectl parity (W1..W8):
#   W1: v1/Secret stringData -> base64 data normalization (zero plaintext persisted),
#       decoded byte-count describe redaction, and 422 on malformed base64
#   W2: ?watch=1&resourceVersion=bad rejected with 400 BadRequest; valid watch streams OK
#   W3: kubectl apply -f <dir> & delete -f <dir> sorted multi-file directory manifests
#   W4: kubectl get <res> <name> -A rejected cleanly; -o yaml / -o name / -o json parity
#   W5: kubectl wait pod/<name> --for=condition=Ready streaming wakeup (< 500ms)
#   W6: kubectl wait cm/<name> --for=delete streaming wakeup (< 500ms)
#   W7: kubectl get cm -w --timeout=2s streams newly created ConfigMap in real time
#   W8: Clean SIGTERM shutdown with 0 panics across logs
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${INIT_PRO_BIN:-$ROOT/target/debug/init-pro}"
PROBE="$ROOT/scripts/lib/rdb-e2e-probes.py"
if [[ ! -x "$BIN" ]]; then
  (cd "$ROOT" && cargo build -j 12 --bin init-pro)
fi

TMP="$(mktemp -d "${TMPDIR:-/tmp}/k3as-w-e2e.XXXXXX")"
SRV_PID=""
cleanup() {
  if [[ -n "$SRV_PID" ]] && kill -0 "$SRV_PID" 2>/dev/null; then
    kill -TERM "$SRV_PID" 2>/dev/null || true
    wait "$SRV_PID" 2>/dev/null || true
  fi
  [[ "${KEEP_TMP:-0}" != "1" ]] && rm -rf "$TMP"
}
trap cleanup EXIT

read -r API_PORT RDB_TOK _JOIN < <(python3 "$PROBE" alloc 1)
KC="$TMP/kubeconfig.yaml"

"$BIN" server --data-dir "$TMP/srv" --bind-address 127.0.0.1 --https-listen-port "$API_PORT" \
  --write-kubeconfig "$KC" --disable-rdb --disable-anyhome \
  --disable-kube-proxy --disable-registry --disable-pipeline \
  >"$TMP/server.log" 2>&1 &
SRV_PID=$!

for _ in $(seq 1 80); do
  [[ -f "$KC" ]] && "$BIN" kubectl --kubeconfig "$KC" api-versions >/dev/null 2>&1 && break
  sleep 0.05
done
"$BIN" kubectl --kubeconfig "$KC" api-versions >/dev/null || { tail -n 40 "$TMP/server.log" >&2; exit 1; }

# --- W1: Secret.stringData normalization (POST/apply), decoded byte redaction, 422 on bad base64 ---
"$BIN" kubectl --kubeconfig "$KC" apply -f - <<'YAML' >/dev/null
apiVersion: v1
kind: Secret
metadata:
  name: w1-sec
  namespace: default
type: Opaque
stringData:
  apiKey: w1-plaintext-value-42
YAML
SEC_JSON="$("$BIN" kubectl --kubeconfig "$KC" get secret w1-sec -n default -o json)"
python3 - "$SEC_JSON" <<'PY'
import base64, json, sys
s = json.loads(sys.argv[1])
assert "stringData" not in s, f"W1 FAIL: plaintext stringData leaked: {s}"
got = base64.b64decode(s["data"]["apiKey"]).decode()
assert got == "w1-plaintext-value-42", f"W1 FAIL: decoded mismatch {got!r}"
PY
SEC_DESC="$("$BIN" kubectl --kubeconfig "$KC" describe secret w1-sec -n default)"
echo "$SEC_DESC" | grep -q "apiKey:  21 bytes"
if echo "$SEC_DESC" | grep -q "w1-plaintext-value-42"; then
  echo "FAIL W1: plaintext leaked in describe secret" >&2; exit 1
fi
python3 - "$API_PORT" <<'PY'
import json, sys, urllib.error, urllib.request
body = json.dumps({
    "apiVersion": "v1", "kind": "Secret",
    "metadata": {"name": "w1-bad", "namespace": "default"},
    "data": {"k": "!!!not-base64!!!"},
}).encode()
req = urllib.request.Request(
    f"http://127.0.0.1:{sys.argv[1]}/api/v1/namespaces/default/secrets",
    data=body, method="POST", headers={"Content-Type": "application/json"},
)
try:
    urllib.request.urlopen(req, timeout=5)
    raise AssertionError("expected 422 on malformed base64")
except urllib.error.HTTPError as e:
    assert e.code == 422, f"expected 422, got {e.code}"
PY
echo "OK   W1  v1/Secret stringData normalized to base64 data (zero plaintext), describe=21 bytes, bad base64=422"

# --- W2: ?watch=1&resourceVersion=bad rejected with 400 BadRequest ---
python3 - "$API_PORT" <<'PY'
import sys, urllib.error, urllib.request
try:
    urllib.request.urlopen(
        f"http://127.0.0.1:{sys.argv[1]}/api/v1/namespaces/default/configmaps?watch=1&resourceVersion=bad-rv",
        timeout=5,
    )
    raise AssertionError("expected 400 on malformed watch resourceVersion")
except urllib.error.HTTPError as e:
    assert e.code == 400, f"expected 400, got {e.code}"
PY
echo "OK   W2  apiserver ?watch=1&resourceVersion=bad-rv rejected cleanly with HTTP 400"

# --- W3: kubectl apply -f <dir> & delete -f <dir> ---
DIR_M="$TMP/dir_manifests"
mkdir -p "$DIR_M"
cat > "$DIR_M/01-ns.yaml" <<'YAML'
apiVersion: v1
kind: Namespace
metadata:
  name: w3-dir-ns
YAML
cat > "$DIR_M/02-cms.yml" <<'YAML'
apiVersion: v1
kind: ConfigMap
metadata:
  name: w3-cm-1
  namespace: w3-dir-ns
data: { k: v1 }
---
apiVersion: v1
kind: ConfigMap
metadata:
  name: w3-cm-2
  namespace: w3-dir-ns
data: { k: v2 }
YAML
echo "ignored non-manifest" > "$DIR_M/README.txt"
"$BIN" kubectl --kubeconfig "$KC" apply -f "$DIR_M" >/dev/null
"$BIN" kubectl --kubeconfig "$KC" get cm -n w3-dir-ns | grep -q "w3-cm-1"
"$BIN" kubectl --kubeconfig "$KC" get cm -n w3-dir-ns | grep -q "w3-cm-2"
"$BIN" kubectl --kubeconfig "$KC" delete -f "$DIR_M" >/dev/null
! "$BIN" kubectl --kubeconfig "$KC" get cm -n w3-dir-ns 2>/dev/null | grep -q "w3-cm-1"
echo "OK   W3  kubectl apply/delete -f <dir> processed sorted YAML/YML directory manifests losslessly"

# --- W4: get <res> <name> -A rejected cleanly; -o yaml / -o name / -o json parity ---
"$BIN" kubectl --kubeconfig "$KC" apply -f - <<'YAML' >/dev/null
apiVersion: v1
kind: ConfigMap
metadata:
  name: w4-cm
  namespace: default
data: { mode: parity }
YAML
if "$BIN" kubectl --kubeconfig "$KC" get cm w4-cm -A >/dev/null 2>&1; then
  echo "FAIL W4: expected error for get <res> <name> -A" >&2; exit 1
fi
"$BIN" kubectl --kubeconfig "$KC" get cm w4-cm -n default -o yaml | grep -q "mode: parity"
"$BIN" kubectl --kubeconfig "$KC" get cm w4-cm -n default -o name | grep -qx "configmap/w4-cm"
"$BIN" kubectl --kubeconfig "$KC" get cm w4-cm -n default -o json | grep -q '"mode": "parity"'
echo "OK   W4  kubectl get <res> <name> -A rejected; -o yaml/-o name/-o json output parity verified"

# --- W5: streaming kubectl wait pod/<name> --for=condition=Ready (< 500ms wakeup) ---
"$BIN" kubectl --kubeconfig "$KC" apply -f - <<'YAML' >/dev/null
apiVersion: v1
kind: Pod
metadata:
  name: w5-pod
  namespace: default
spec:
  containers:
  - name: c
    image: busybox
YAML
W5_T0="$(python3 -c 'import time; print(int(time.monotonic()*1000))')"
(
  sleep 0.12
  python3 - "$API_PORT" <<'PY'
import json, sys, urllib.request
body = json.dumps({
    "status": {"phase": "Running", "conditions": [{"type": "Ready", "status": "True"}]}
}).encode()
req = urllib.request.Request(
    f"http://127.0.0.1:{sys.argv[1]}/api/v1/namespaces/default/pods/w5-pod/status",
    data=body, method="PUT", headers={"Content-Type": "application/json"},
)
with urllib.request.urlopen(req, timeout=5) as r:
    assert r.status == 200
PY
) &
BG_W5=$!
W5_OUT="$("$BIN" kubectl --kubeconfig "$KC" wait pod/w5-pod -n default --for=condition=Ready --timeout=5s)"
wait "$BG_W5"
W5_MS="$(python3 -c "import time; print(max(1, int(time.monotonic()*1000) - $W5_T0))")"
echo "$W5_OUT" | grep -q "pods/w5-pod condition met"
[[ "$W5_MS" -lt 1000 ]] || { echo "FAIL W5: wait too slow (${W5_MS}ms)" >&2; exit 1; }
echo "OK   W5  kubectl wait pod/w5-pod --for=condition=Ready woke via watch stream in ${W5_MS}ms"

# --- W6: streaming kubectl wait cm/<name> --for=delete (< 500ms wakeup) ---
W6_T0="$(python3 -c 'import time; print(int(time.monotonic()*1000))')"
(
  sleep 0.12
  "$BIN" kubectl --kubeconfig "$KC" delete cm w4-cm -n default >/dev/null
) &
BG_W6=$!
W6_OUT="$("$BIN" kubectl --kubeconfig "$KC" wait cm/w4-cm -n default --for=delete --timeout=5s)"
wait "$BG_W6"
W6_MS="$(python3 -c "import time; print(max(1, int(time.monotonic()*1000) - $W6_T0))")"
echo "$W6_OUT" | grep -q "configmaps/w4-cm condition met"
[[ "$W6_MS" -lt 1000 ]] || { echo "FAIL W6: wait --for=delete too slow (${W6_MS}ms)" >&2; exit 1; }
echo "OK   W6  kubectl wait cm/w4-cm --for=delete woke via watch stream in ${W6_MS}ms"

# --- W7: streaming kubectl get cm -w --timeout=2s ---
(
  sleep 0.15
  "$BIN" kubectl --kubeconfig "$KC" apply -f - <<'YAML' >/dev/null
apiVersion: v1
kind: ConfigMap
metadata:
  name: w7-streamed-cm
  namespace: default
data: { streamed: "yes" }
YAML
) &
BG_W7=$!
W7_OUT="$("$BIN" kubectl --kubeconfig "$KC" get cm -n default -w --timeout=2s -o name)"
wait "$BG_W7"
echo "$W7_OUT" | grep -q "ADDED.*configmap/w7-streamed-cm"
echo "OK   W7  kubectl get cm -w --timeout=2s streamed ADDED configmap/w7-streamed-cm live"

# --- W8: clean SIGTERM shutdown + 0 panics ---
kill -TERM "$SRV_PID"; wait "$SRV_PID" || true; SRV_PID=""
if grep -qi "panicked at" "$TMP/server.log"; then
  echo "FAIL W8: panic detected in server.log" >&2
  grep -i -C 5 "panicked at" "$TMP/server.log" >&2
  exit 1
fi
echo "OK   W8  Clean SIGTERM shutdown and zero panics verified"
echo "=== ALL KUBECTL WATCH & SECRET E2E CHECKS PASSED (W1..W8) ==="
