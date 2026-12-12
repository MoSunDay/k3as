#!/usr/bin/env bash
# Offline CI-required E2E gate for init-pro.io/v1 Llm + GPU ledger + openrusty
# vllm-kv-scheduler body:cache_salt affinity (TODO 10-1).
#
# Proves LR1-LR8 with ZERO real GPUs or model downloads:
#   LR1: apply 2 Llm CRDs -> scheduled & Ready on disjoint fake GPUs (0, 1)
#   LR2: clone3 host-direct launch with CUDA_VISIBLE_DEVICES=0/1 + :ro model dir
#   LR3: built-in openrusty LLM Router exposes /v1/models automatically
#   LR4: Router /v1/chat/completions non-streaming + SSE streaming ([DONE])
#   LR5: vllm-kv-scheduler body:cache_salt sticky routing (8/8 pinned to 1 replica)
#   LR6: multi-GPU mutual exclusion -> 3rd Llm stays Pending while 2/2 GPUs held
#   LR7: deleting llm-a frees GPU ledger -> pending llm-c promotes to Ready
#   LR8: deleting all Llm resources empties GPU ledger (0 allocated, 0 leaked)
#
# Preconditions: pre-built init-pro binary, real root (clone3 pivot_root), curl, python3.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
BIN="${INIT_PRO_BIN:-$TARGET_DIR/debug/init-pro}"
if [[ ! -x "$BIN" && -x "$TARGET_DIR/release/init-pro" ]]; then
  BIN="$TARGET_DIR/release/init-pro"
fi
FAKE_ORLM="$ROOT/scripts/lib/fake-orlm.py"
NODE="llm-fake-node"
MODEL_ALIAS="stub-qwen"

skip() { echo "SKIP llm-router-e2e: $*"; exit 0; }
ok()   { echo "OK   $*"; PASS=$((PASS + 1)); }
fail() { echo "FAIL $*" >&2; FAIL=$((FAIL + 1)); }

[[ -x "$BIN" ]] || skip "no binary at $BIN (build first)"
[[ -f "$FAKE_ORLM" ]] || skip "missing $FAKE_ORLM"
command -v curl >/dev/null || skip "curl missing"
command -v python3 >/dev/null || skip "python3 missing"
[[ "$(id -u)" == "0" ]] || skip "needs real root (clone3 host-direct)"
"$BIN" server --help 2>&1 | grep -q -- '--llm-router-listen' || skip "binary lacks --llm-router-listen"
"$BIN" agent --help 2>&1 | grep -q -- '--gpu-inventory' || skip "binary lacks --gpu-inventory"

pick_port() {
  python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()'
}
stop_pid() {
  local pid="$1" i
  kill -TERM "$pid" 2>/dev/null || { wait "$pid" 2>/dev/null || true; return 0; }
  for i in $(seq 1 40); do kill -0 "$pid" 2>/dev/null || break; sleep 0.2; done
  kill -KILL "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
}

API_PORT="$(pick_port)"
REG_PORT="$(pick_port)"
ROUTER_PORT="$(pick_port)"
KUBELET_PORT="$(pick_port)"
P1="$(pick_port)"
P2="$(pick_port)"
P3="$(pick_port)"
PY3_BIN="$(command -v python3)"
BASE="http://127.0.0.1:${API_PORT}"
ROUTER="http://127.0.0.1:${ROUTER_PORT}"
DD="$(mktemp -d /tmp/init-pro-llm-router-e2e.XXXXXX)"
SRV_LOG="$DD/server.log"
AGENT_LOG="$DD/agent.log"
MODEL_DIR="$DD/models/$MODEL_ALIAS"
SPILL_DIR="$DD/spill"
STUB_BIN="$DD/fake-orlm"
SRV_PID=""; AGENT_PID=""
PASS=0; FAIL=0

cleanup() {
  trap - EXIT
  [[ -n "${AGENT_PID:-}" ]] && { stop_pid "$AGENT_PID"; AGENT_PID=""; }
  [[ -n "${SRV_PID:-}" ]] && { stop_pid "$SRV_PID"; SRV_PID=""; }
  rm -rf "$DD" 2>/dev/null || true
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

mkdir -p "$MODEL_DIR" "$SPILL_DIR"
printf '{"model_type":"stub"}\n' > "$MODEL_DIR/config.json"
cat > "$STUB_BIN" <<WRAP
#!/bin/sh
exec "$PY3_BIN" "$FAKE_ORLM" "\$@"
WRAP
chmod 0755 "$STUB_BIN"

# 1. Boot isolated server (with built-in openrusty LLM Router) + builtin agent (2 fake GPUs)
"$BIN" server \
  --data-dir "$DD/srv" \
  --bind-address 127.0.0.1 \
  --https-listen-port "$API_PORT" \
  --registry-addr "127.0.0.1:${REG_PORT}" \
  --llm-router-listen "127.0.0.1:${ROUTER_PORT}" \
  >"$SRV_LOG" 2>&1 &
SRV_PID=$!

for _ in $(seq 1 100); do
  grep -q "discovery listening" "$SRV_LOG" 2>/dev/null && break
  sleep 0.1
done
grep -q "discovery listening" "$SRV_LOG" || { echo "server failed to boot:"; tail -n 30 "$SRV_LOG"; exit 1; }

INIT_PRO_ORLM_BIN="$STUB_BIN" "$BIN" agent \
  --data-dir "$DD/agent" \
  --token dev \
  --server "$BASE" \
  --node-name "$NODE" \
  --container-engine builtin \
  --builtin-rootfs host \
  --kubelet-port "$KUBELET_PORT" \
  --registry-addr "127.0.0.1:${REG_PORT}" \
  --gpu-inventory "fake:nvidia.com/gpu:2" \
  >"$AGENT_LOG" 2>&1 &
AGENT_PID=$!

# Wait for Node registration with 2 fake GPUs
for _ in $(seq 1 60); do
  gpus=$(curl -sf "$BASE/api/v1/nodes/$NODE" 2>/dev/null | python3 -c 'import json,sys; d=json.load(sys.stdin); print(d.get("status",{}).get("allocatable",{}).get("nvidia.com/gpu","0"))' 2>/dev/null || echo 0)
  [[ "$gpus" == "2" ]] && break
  sleep 0.25
done
[[ "${gpus:-0}" == "2" ]] || { echo "agent failed to advertise 2 fake GPUs:"; tail -n 30 "$AGENT_LOG"; exit 1; }

curl -sf -X POST "$BASE/api/v1/namespaces" -H "Content-Type: application/json" \
  -d '{"apiVersion":"v1","kind":"Namespace","metadata":{"name":"llm-e2e"}}' >/dev/null

apply_llm() {
  local name="$1" port="$2"
  curl -sf -X POST "$BASE/apis/init-pro.io/v1/namespaces/llm-e2e/llms" -H "Content-Type: application/json" -d "{
    \"apiVersion\": \"init-pro.io/v1\",
    \"kind\": \"Llm\",
    \"metadata\": {\"name\": \"$name\", \"namespace\": \"llm-e2e\"},
    \"spec\": {
      \"engine\": \"orlm\",
      \"gpu\": {\"count\": 1, \"resource\": \"nvidia.com/gpu\"},
      \"models\": [{\"alias\": \"$MODEL_ALIAS\", \"path\": \"$MODEL_DIR\", \"default\": true}],
      \"runtime\": {\"spillDir\": \"$SPILL_DIR\", \"defaultModel\": \"$MODEL_ALIAS\"},
      \"serve\": {\"port\": $port, \"exposeViaRouter\": true, \"routerPathPrefix\": \"/v1\", \"cacheSaltAffinity\": true}
    }
  }" >/dev/null
}

wait_llm_phase() {
  local name="$1" want="$2" tries="${3:-80}"
  for _ in $(seq 1 "$tries"); do
    local ph
    ph=$(curl -sf "$BASE/apis/init-pro.io/v1/namespaces/llm-e2e/llms/$name" 2>/dev/null | python3 -c 'import json,sys; print(json.load(sys.stdin).get("status",{}).get("phase",""))' 2>/dev/null || echo "")
    if [[ "$ph" == "$want" ]]; then return 0; fi
    sleep 0.25
  done
  return 1
}

# LR1: Apply 2 replicas -> both Ready on disjoint GPUs
apply_llm llm-a "$P1"
apply_llm llm-b "$P2"
if wait_llm_phase llm-a Ready 80 && wait_llm_phase llm-b Ready 80; then
  ok "LR1 2 Llm replicas scheduled & Ready on 2 fake GPUs"
else
  fail "LR1 replicas did not reach Ready"
  curl -sS "$BASE/apis/init-pro.io/v1/namespaces/llm-e2e/llms"
  tail -n 30 "$AGENT_LOG"
fi

# LR2: clone3 CUDA_VISIBLE_DEVICES distinct (0 vs 1)
G1=$(curl -sf "http://127.0.0.1:$P1/health" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("cuda_visible_devices",""))')
G2=$(curl -sf "http://127.0.0.1:$P2/health" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("cuda_visible_devices",""))')
if [[ -n "$G1" && -n "$G2" && "$G1" != "$G2" ]]; then
  ok "LR2 clone3 injected disjoint CUDA_VISIBLE_DEVICES (llm-a=$G1, llm-b=$G2)"
else
  fail "LR2 expected disjoint CUDA_VISIBLE_DEVICES, got llm-a='$G1' llm-b='$G2'"
fi

# LR3: Router auto-exposes /v1/models
MODELS_OK=0
for _ in $(seq 1 40); do
  if curl -sf "$ROUTER/v1/models" 2>/dev/null | grep -q "$MODEL_ALIAS"; then
    MODELS_OK=1; break
  fi
  sleep 0.25
done
if [[ "$MODELS_OK" -eq 1 ]]; then
  ok "LR3 openrusty LLM Router auto-exposed /v1/models ($MODEL_ALIAS)"
else
  fail "LR3 Router /v1/models missing $MODEL_ALIAS"
fi

# LR4: Non-streaming + SSE streaming chat completions through Router
CHAT_JSON=$(curl -sf -X POST "$ROUTER/v1/chat/completions" -H "Content-Type: application/json" \
  -d "{\"model\":\"$MODEL_ALIAS\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}],\"cache_salt\":\"salt-lr4\"}")
SSE_OUT=$(curl -sf -X POST "$ROUTER/v1/chat/completions" -H "Content-Type: application/json" \
  -d "{\"model\":\"$MODEL_ALIAS\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}],\"stream\":true,\"cache_salt\":\"salt-lr4\"}")
if echo "$CHAT_JSON" | grep -q '"replica_port"' && echo "$SSE_OUT" | grep -q 'data: \[DONE\]'; then
  ok "LR4 Router /v1/chat/completions JSON + SSE streaming ([DONE])"
else
  fail "LR4 chat/SSE check failed: json=$CHAT_JSON sse=$SSE_OUT"
fi

# LR5: vllm-kv-scheduler WASM body:cache_salt sticky affinity (2 replicas live, 8/8 identical salt -> same replica)
STICKY_RES=$(python3 - "$ROUTER" "$MODEL_ALIAS" "$P1" "$P2" <<'PY'
import json, sys, time, urllib.request
router, model, p1, p2 = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4])
def hit(salt):
    req = urllib.request.Request(
        f"{router}/v1/chat/completions",
        data=json.dumps({"model": model, "messages": [{"role": "user", "content": "ping"}], "cache_salt": salt}).encode(),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=10) as r:
        return json.loads(r.read().decode())["replica_port"]

seen = set()
for attempt in range(40):
    seen.add(hit(f"warmup-probe-{attempt}"))
    if {p1, p2}.issubset(seen):
        break
    time.sleep(0.15)
assert {p1, p2}.issubset(seen), f"Router did not activate both replicas ({p1},{p2}); seen={seen}"

hits = [hit("sticky-salt-alpha-10-1") for _ in range(8)]
assert len(set(hits)) == 1, f"salt did not stick to 1 replica: {hits}"
print(f"replicas={sorted(seen)} pinned_port={hits[0]} hits={len(hits)}/{len(hits)}")
PY
) && ok "LR5 body:cache_salt sticky affinity ($STICKY_RES)" || fail "LR5 sticky affinity failed"

# LR6: Multi-GPU mutual exclusion -> 3rd Llm stays Pending when 2/2 GPUs held
apply_llm llm-c "$P3"
sleep 2.5
PH_C=$(curl -sf "$BASE/apis/init-pro.io/v1/namespaces/llm-e2e/llms/llm-c" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("status",{}).get("phase",""))')
if [[ "$PH_C" == "Pending" || -z "$PH_C" ]] && ! curl -sf --max-time 1 "http://127.0.0.1:$P3/health" >/dev/null 2>&1; then
  ok "LR6 3rd Llm llm-c held Pending under 2/2 GPU saturation (no double-bind)"
else
  fail "LR6 llm-c unexpectedly started under saturation: phase=$PH_C"
fi

# LR7: Delete llm-a -> GPU ledger frees GPU -> pending llm-c promotes to Ready
curl -sf -X DELETE "$BASE/apis/init-pro.io/v1/namespaces/llm-e2e/llms/llm-a" >/dev/null
if wait_llm_phase llm-c Ready 100; then
  G3=$(curl -sf "http://127.0.0.1:$P3/health" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("cuda_visible_devices",""))')
  if [[ "$G3" == "$G1" ]]; then
    ok "LR7 deleting llm-a freed GPU $G1 and promoted pending llm-c to Ready"
  else
    fail "LR7 llm-c bound unexpected GPU '$G3' (expected freed '$G1')"
  fi
else
  fail "LR7 llm-c did not promote to Ready after deleting llm-a"
fi

# LR8: Delete remaining Llm resources -> GPU ledger 0 allocated
curl -sf -X DELETE "$BASE/apis/init-pro.io/v1/namespaces/llm-e2e/llms/llm-b" >/dev/null
curl -sf -X DELETE "$BASE/apis/init-pro.io/v1/namespaces/llm-e2e/llms/llm-c" >/dev/null
LEDGER_EMPTY=0
for _ in $(seq 1 50); do
  alloc_cnt=$(python3 -c "import json,pathlib; p=pathlib.Path('$DD/agent/gpu-ledger.json'); d=json.loads(p.read_text()) if p.exists() else {}; print(len(d.get('allocations', d.get('entries', {}))))" 2>/dev/null || echo 99)
  if [[ "$alloc_cnt" == "0" ]]; then
    LEDGER_EMPTY=1; break
  fi
  sleep 0.25
done
if [[ "$LEDGER_EMPTY" -eq 1 ]]; then
  ok "LR8 all Llm deleted and gpu-ledger.json cleanly emptied (0 allocated)"
else
  fail "LR8 gpu-ledger.json still has allocations after cleanup"
fi

echo "llm-router-e2e: ${PASS} passed / ${FAIL} failed"
[[ "$FAIL" -eq 0 ]]
