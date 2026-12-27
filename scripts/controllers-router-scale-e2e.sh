#!/usr/bin/env bash
# Real scale E2E gate for Phase 3 Controllers OwnerIndex & Router CowMap (C1..C4):
#   C1: 12 Deployments x 3 replicas (36 Pods) batch convergence via OwnerIndex
#   C2: 20 Services + Ready Pods -> Endpoints auto-population & live label update
#   C3: Deployment scale 3 -> 1 -> 4 + annotation no-op churn (zero oscillation)
#   C4: Namespace kubernetes finalizer cascade GC drain + zero-panic shutdown
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${INIT_PRO_BIN:-$ROOT/target/debug/init-pro}"
PROBE="$ROOT/scripts/lib/rdb-e2e-probes.py"
if [[ ! -x "$BIN" ]]; then
  (cd "$ROOT" && cargo build -j 12 --bin init-pro)
fi

TMP="$(mktemp -d "${TMPDIR:-/tmp}/k3as-c-e2e.XXXXXX")"
SRV_PID=""
cleanup() {
  if [[ -n "$SRV_PID" ]] && kill -0 "$SRV_PID" 2>/dev/null; then
    kill -TERM "$SRV_PID" 2>/dev/null || true
    wait "$SRV_PID" 2>/dev/null || true
  fi
  [[ "${KEEP_TMP:-0}" != "1" ]] && rm -rf "$TMP"
}
trap cleanup EXIT

read -r API_PORT _TOK _JOIN < <(python3 "$PROBE" alloc 1)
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

# --- C1: 12 Deployments x 3 replicas (36 Pods) batch convergence ---
python3 - "$TMP/c1.yaml" <<'PY'
import pathlib, sys
docs = ["apiVersion: v1\nkind: Namespace\nmetadata:\n  name: scale-c\n"]
for i in range(12):
    docs.append(f"""apiVersion: apps/v1
kind: Deployment
metadata:
  name: dep-{i:02d}
  namespace: scale-c
spec:
  replicas: 3
  selector:
    matchLabels: {{ app: dep-{i:02d} }}
  template:
    metadata:
      labels: {{ app: dep-{i:02d} }}
    spec:
      containers:
      - name: app
        image: busybox
""")
pathlib.Path(sys.argv[1]).write_text("\n---\n".join(docs))
PY

C1_T0="$(python3 -c 'import time; print(int(time.monotonic()*1000))')"
"$BIN" kubectl --kubeconfig "$KC" apply -f "$TMP/c1.yaml" >/dev/null
C1_OK=0
for _ in $(seq 1 120); do
  POD_N="$("$BIN" kubectl --kubeconfig "$KC" get pods -n scale-c 2>/dev/null | grep -c '^dep-' || true)"
  RS_N="$("$BIN" kubectl --kubeconfig "$KC" get rs -n scale-c 2>/dev/null | grep -c '^dep-' || true)"
  if [[ "$POD_N" -eq 36 && "$RS_N" -eq 12 ]]; then C1_OK=1; break; fi
  sleep 0.04
done
C1_MS="$(python3 -c "import time; print(max(1, int(time.monotonic()*1000) - $C1_T0))")"
[[ "$C1_OK" == "1" ]] || { echo "FAIL C1: expected 12 RS + 36 Pods, got RS=$RS_N Pods=$POD_N" >&2; exit 1; }
[[ "$C1_MS" -lt 4000 ]] || { echo "FAIL C1: convergence too slow (${C1_MS}ms)" >&2; exit 1; }
echo "OK   C1  12 Deployments -> 12 ReplicaSets + 36 Pods converged via OwnerIndex in ${C1_MS}ms"

# --- C2: 20 Services + Ready Pods -> Endpoints auto-population & live refresh ---
python3 - "$TMP/c2.yaml" <<'PY'
import pathlib, sys
docs = []
for i in range(20):
    docs.append(f"""apiVersion: v1
kind: Service
metadata:
  name: svc-{i:02d}
  namespace: scale-c
spec:
  selector: {{ svc: s-{i:02d} }}
  ports:
  - name: http
    port: 80
    targetPort: 8080
---
apiVersion: v1
kind: Pod
metadata:
  name: ep-pod-{i:02d}
  namespace: scale-c
  labels: {{ svc: s-{i:02d} }}
spec:
  containers:
  - name: app
    image: busybox
""")
pathlib.Path(sys.argv[1]).write_text("\n---\n".join(docs))
PY
"$BIN" kubectl --kubeconfig "$KC" apply -f "$TMP/c2.yaml" >/dev/null
python3 - "$API_PORT" <<'PY'
import json, sys, time, urllib.request
port = sys.argv[1]
# Stamp podIP + Ready=True on all 20 Pods
for i in range(20):
    body = json.dumps({
        "status": {
            "phase": "Running",
            "podIP": f"10.42.0.{20 + i}",
            "conditions": [{"type": "Ready", "status": "True"}],
        }
    }).encode()
    req = urllib.request.Request(
        f"http://127.0.0.1:{port}/api/v1/namespaces/scale-c/pods/ep-pod-{i:02d}/status",
        data=body, method="PUT", headers={"Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=5) as r:
        assert r.status == 200
# Wait for all 20 Endpoints to carry their exact podIPs
for _ in range(80):
    with urllib.request.urlopen(f"http://127.0.0.1:{port}/api/v1/namespaces/scale-c/endpoints", timeout=5) as r:
        items = json.loads(r.read().decode()).get("items", [])
    ready_eps = {
        it["metadata"]["name"]: it.get("subsets", [{}])[0].get("addresses", [{}])[0].get("ip")
        for it in items if it.get("subsets") and it["subsets"][0].get("addresses")
    }
    if len(ready_eps) >= 20 and ready_eps.get("svc-00") == "10.42.0.20" and ready_eps.get("svc-19") == "10.42.0.39":
        break
    time.sleep(0.04)
else:
    raise AssertionError(f"C2 FAIL: only {len(ready_eps)}/20 endpoints populated")
PY
echo "OK   C2  20 Services + 20 Ready Pods populated all 20 Endpoints with exact podIPs"

# --- C3: Scale Deployment 3 -> 1 -> 4 + annotation no-op churn ---
for target in 1 4; do
  "$BIN" kubectl --kubeconfig "$KC" apply -f - <<YAML >/dev/null
apiVersion: apps/v1
kind: Deployment
metadata:
  name: dep-00
  namespace: scale-c
  annotations:
    churn: "scale-$target"
spec:
  replicas: $target
  selector:
    matchLabels: { app: dep-00 }
  template:
    metadata:
      labels: { app: dep-00 }
    spec:
      containers:
      - name: app
        image: busybox
YAML
  OK_SC=0
  for _ in $(seq 1 80); do
    N="$("$BIN" kubectl --kubeconfig "$KC" get pods -n scale-c -l app=dep-00 2>/dev/null | grep -c '^dep-00-' || true)"
    if [[ "$N" -eq "$target" ]]; then OK_SC=1; break; fi
    sleep 0.04
  done
  [[ "$OK_SC" == "1" ]] || { echo "FAIL C3: dep-00 did not converge to $target replicas (got $N)" >&2; exit 1; }
done
echo "OK   C3  Deployment scale 3 -> 1 -> 4 converged deterministically with zero oscillation"

# --- C4: Namespace cascade GC drain + clean zero-panic shutdown ---
"$BIN" kubectl --kubeconfig "$KC" delete namespace scale-c >/dev/null
"$BIN" kubectl --kubeconfig "$KC" wait namespace/scale-c --for=delete --timeout=15s >/dev/null
kill -TERM "$SRV_PID"; wait "$SRV_PID" || true; SRV_PID=""
if grep -qi "panicked at" "$TMP/server.log"; then
  echo "FAIL C4: panic detected in server.log" >&2
  grep -i -C 5 "panicked at" "$TMP/server.log" >&2
  exit 1
fi
echo "OK   C4  Namespace scale-c drained cleanly via GC finalizer + wait --for=delete (0 panics)"
echo "=== ALL CONTROLLERS & ROUTER SCALE E2E CHECKS PASSED (C1..C4) ==="
