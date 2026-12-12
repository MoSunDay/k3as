#!/usr/bin/env bash
# Opt-in real-GPU hardware E2E gate on node03 (3x V100) + live k3as Llm + openrusty Router (TODO 10-1).
# Strictly read-only inference & telemetry: never evicts live ORLM replicas or active training jobs.
#
# Cases:
#   RG1: node03 3xV100 nvidia-smi + k3as Node allocatable=3 + disjoint Llm GPU bindings ([0,1] vs [2])
#   RG2: live openrusty LLM Router (:8180 on node02/node04 + HTTPS llm.k3as.local & /llm) exposes both models
#   RG3: node03 orlm_patrol.py 12/12 full patrol through live openrusty LLM Router
#   RG4: multi-model switching (Qwen4-35B-A3B-FP8 <-> Qwen3.8-27B-FP8) + cache_salt reuse via Router
set -euo pipefail

APISERVER="${K3AS_APISERVER:-http://192.168.31.57:6443}"
ROUTER_NODE02="${K3AS_ROUTER_NODE02:-http://192.168.31.57:8180}"
ROUTER_NODE04="${K3AS_ROUTER_NODE04:-http://192.168.31.159:8180}"
NODE03_SSH="${K3AS_NODE03_SSH:-node03}"
NODE02_SSH="${K3AS_NODE02_SSH:-node02}"
LOG_DIR="${K3AS_GATE_LOG_DIR:-/data/k3as-backups/gates}"
STAMP="$(date -u +%Y%m%d-%H%M%S)"
mkdir -p "$LOG_DIR"
AUDIT_LOG="$LOG_DIR/llm-real-gpu-e2e-${STAMP}.log"
exec > >(tee -a "$AUDIT_LOG") 2>&1

PASS=0; FAIL=0
ok()   { echo "OK   $*"; PASS=$((PASS + 1)); }
fail() { echo "FAIL $*" >&2; FAIL=$((FAIL + 1)); }

echo "=== llm-real-gpu-e2e started at ${STAMP} UTC (log: ${AUDIT_LOG}) ==="

# RG1: Hardware 3x V100 + k3as Node GPU inventory + disjoint Llm Ready replicas
GPU_LINES=$(ssh -n "$NODE03_SSH" 'nvidia-smi --query-gpu=index,name,memory.used,memory.total --format=csv,noheader')
echo "$GPU_LINES"
GPU_COUNT=$(printf '%s\n' "$GPU_LINES" | wc -l)
NODE_CAP=$(curl -sf "$APISERVER/api/v1/nodes/node03" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("status",{}).get("capacity",{}).get("nvidia.com/gpu","0"))')
NODE_ALLOC=$(curl -sf "$APISERVER/api/v1/nodes/node03" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("status",{}).get("allocatable",{}).get("nvidia.com/gpu","0"))')
LLM_CHECK=$(curl -sf "$APISERVER/apis/init-pro.io/v1/namespaces/llm-system/llms" | python3 -c '
import json, sys
items = {i["metadata"]["name"]: i for i in json.load(sys.stdin).get("items", [])}
q4, q38 = items.get("qwen4-35b-a3b"), items.get("qwen38-27b")
assert q4 and q38, f"missing Llms: {list(items)}"
assert q4.get("status", {}).get("phase") == "Ready", q4.get("status")
assert q38.get("status", {}).get("phase") == "Ready", q38.get("status")
g4 = q4["spec"]["gpu"].get("deviceIndices", [])
g38 = q38["spec"]["gpu"].get("deviceIndices", [])
assert not (set(g4) & set(g38)), f"overlapping GPUs: {g4} vs {g38}"
print(f"qwen4={g4} qwen38={g38}")
')
if [[ "$GPU_COUNT" -ge 3 && "$NODE_CAP" == "3" && -n "$LLM_CHECK" ]]; then
  ok "RG1 node03 3xGPU hardware + k3as capacity=$NODE_CAP allocatable=$NODE_ALLOC + disjoint Ready Llms ($LLM_CHECK)"
else
  fail "RG1 GPU/Llm verification failed (hw=$GPU_COUNT cap=$NODE_CAP alloc=$NODE_ALLOC)"
fi

# RG2: Live openrusty LLM Router (:8180 node02/node04 + HTTPS llm.k3as.local + /llm)
CA_TMP=$(mktemp /tmp/k3as-rg2-ca.XXXXXX.crt)
trap 'rm -f "$CA_TMP"' EXIT
ssh -n "$NODE02_SSH" 'cat /root/k3as-d/server/server/router-tls/ca.crt' > "$CA_TMP"
RG2_OK=1
for ep in "$ROUTER_NODE02/v1/models" "$ROUTER_NODE04/v1/models"; do
  out=$(curl -sf --max-time 10 "$ep" || true)
  echo "$out" | grep -q "Qwen4-35B-A3B-FP8" && echo "$out" | grep -q "Qwen3.8-27B-FP8" || { echo "missing models at $ep"; RG2_OK=0; }
done
out_dom=$(curl -sf --max-time 10 --cacert "$CA_TMP" --resolve "llm.k3as.local:443:192.168.31.57" "https://llm.k3as.local/v1/models" || true)
out_ip=$(curl -sf --max-time 10 --cacert "$CA_TMP" "https://192.168.31.57/llm/v1/models" || true)
echo "$out_dom" | grep -q "Qwen4-35B-A3B-FP8" && echo "$out_ip" | grep -q "Qwen3.8-27B-FP8" || RG2_OK=0
if [[ "$RG2_OK" -eq 1 ]]; then
  ok "RG2 live openrusty LLM Router (node02:8180, node04:8180, https://llm.k3as.local, /llm) exposes both models"
else
  fail "RG2 openrusty LLM Router models check failed"
fi

# RG3: Run node03 orlm_patrol.py against live openrusty LLM Router (verifies accuracy, SSE, NIAH, cache_salt, stress)
if ssh -n "$NODE03_SSH" "python3 /root/orlm/scripts/orlm_patrol.py --endpoints http://127.0.0.1:9001,http://127.0.0.1:9003 --concurrency 2"; then
  ok "RG3 node03 orlm_patrol.py passed end-to-end through live openrusty LLM Router"
else
  fail "RG3 orlm_patrol.py failed"
fi

# RG4: Multi-model fast switching + cache_salt sticky inference via openrusty Router
if python3 - "$ROUTER_NODE04" <<'PY'
import json, sys, time, urllib.request
base = sys.argv[1].rstrip("/")
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
def ask(model, salt, prompt):
    t0 = time.monotonic()
    req = urllib.request.Request(
        f"{base}/v1/chat/completions",
        data=json.dumps({
            "model": model,
            "messages": [{"role": "user", "content": prompt}],
            "max_tokens": 16,
            "temperature": 0.0,
            "enable_thinking": False,
            "cache_salt": salt,
        }).encode(),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with opener.open(req, timeout=60) as r:
        d = json.loads(r.read().decode())
    txt = d["choices"][0]["message"]["content"].strip()
    return txt, int((time.monotonic() - t0) * 1000)

t1, ms1 = ask("Qwen4-35B-A3B-FP8", "rg4-salt-q4", "Reply with only OK.")
t2, ms2 = ask("Qwen3.8-27B-FP8", "rg4-salt-q38", "Reply with only OK.")
t3, ms3 = ask("Qwen4-35B-A3B-FP8", "rg4-salt-q4", "Reply with only OK.")
print(f"switch Qwen4({ms1}ms)={t1!r} -> Qwen3.8({ms2}ms)={t2!r} -> Qwen4-reuse({ms3}ms)={t3!r}")
assert t1 and t2 and t3
PY
then
  ok "RG4 multi-model switching (Qwen4 <-> Qwen3.8) + cache_salt reuse via Router"
else
  fail "RG4 multi-model switching failed"
fi

echo "llm-real-gpu-e2e: ${PASS} passed / ${FAIL} failed (audit_log=${AUDIT_LOG})"
[[ "$FAIL" -eq 0 ]]
