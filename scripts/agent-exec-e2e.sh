#!/usr/bin/env bash
# T7.1 Phase B (Q37): real-machine e2e probe over the node-side Agent
# execution loop. Boots `init-pro server` + several `init-pro agent`s and
# asserts, over the REAL apiserver HTTP surface:
#
#   G1  REQUIRED: a bound Agent (spec.nodeName set) is executed by the
#       agent's opencoder stub: Pending -> Running -> Succeeded, condition
#       Ready=True reason=Completed, message carries the `[session e2e-ok-s]`
#       marker the stub prints (merge-patch write-back proof). The happy-path
#       executor (agent2) runs under its own BOUNDED exec budget (default
#       120 s, `AGENT_EXEC_E2E_HAPPY_TIMEOUT_SECS`) so a cold NFS mount or a
#       host I/O stall can never masquerade as ExecTimeout.
#   G2  REQUIRED: the run WORKDIR is the workspace (Q36/Q37 contract): the
#       stub drops `marker.txt` into its cwd; in anyhome mode it MUST land
#       in <server-data>/anyhome/fs/agent/e2e-g1/, in local-fallback mode in
#       <agent-data>/agent-ws/e2e-g1/.
#   G3  REQUIRED: stub exit 7 -> phase Failed, reason RunnerFailed, message
#       carries "exit 7".
#   G4  REQUIRED: hung stub (sleep 60) -> phase Failed reason ExecTimeout.
#       G4 runs on a DEDICATED timeout executor (agent4) booted explicitly
#       with INIT_PRO_AGENT_EXEC_TIMEOUT_SECS=3, so the strict 3 s assertion
#       shares no budget with the G1/G3 happy path (agent2).
#   G5  REQUIRED: agent WITHOUT a runner binary (INIT_PRO_AGENT_RUNNER_BIN
#       pointing at a missing path => discover returns None, no fallback)
#       keeps its Agent Pending with Ready=False reason=RunnerMissing.
#   G6  REQUIRED (anyhome mode): the server-side keeper scaffolded the
#       shared workspace bytes (skills/ tools/ mem/ + prompt.md) under
#       <server-data>/anyhome/fs/agent/e2e-g1/.
#   G7  INFORMATIONAL: `--disable-agent-exec` keeps bound Agents Pending.
#
# SKIP doctrine (mirrors anyhome-e2e.sh): no curl -> SKIP the whole run
# (the probes are HTTP-only). Missing root/mount.nfs does NOT skip: the run
# degrades to the node-local workspace fallback (agent2 gets
# `--anyhome-addr=""`, annotation-only mode) and G6 is dropped.
#
# Usage: scripts/agent-exec-e2e.sh
#   INIT_PRO_BIN=...  reuse a specific binary (default target/debug/init-pro)
#   KEEP_TMP=1        keep the temp dir (default: inherit KEEP_LOGS)
#   AGENT_EXEC_E2E_HAPPY_TIMEOUT_SECS=N
#                     bounded exec budget for the G1/G3 happy-path executor
#                     agent2 (default 120). G4 keeps its own strict 3 s
#                     executor (agent4) and is NOT affected by this knob.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
BIN="${INIT_PRO_BIN:-$TARGET_DIR/debug/init-pro}"

[[ -x "$BIN" ]] || { echo "error: $BIN not found. Run 'cargo build'." >&2; exit 1; }
command -v curl >/dev/null 2>&1 || { echo "SKIP agent-exec-e2e: no curl (probes are HTTP-only)"; exit 0; }

skip() { echo "SKIP agent-exec-e2e: $*"; exit 0; }

# --- preflight ---------------------------------------------------------------
MOUNT_NFS="$(command -v mount.nfs 2>/dev/null || true)"
for c in /sbin/mount.nfs /usr/sbin/mount.nfs /usr/local/sbin/mount.nfs; do
  [[ -n "$MOUNT_NFS" ]] && break
  [[ -x "$c" ]] && MOUNT_NFS="$c"
done
IS_ROOT=0; [[ "$(id -u)" == "0" ]] && IS_ROOT=1
NFS_MODE=0
if [[ "$IS_ROOT" == "1" && -n "$MOUNT_NFS" ]]; then NFS_MODE=1; fi

# --- happy-path exec budget ---------------------------------------------------
# G1/G3 run on agent2 and must NOT share G4's strict 3 s budget: a cold NFS
# mount or a host I/O stall on a loaded gate host can easily exceed 3 s and
# would misreport the happy path as ExecTimeout. The budget stays BOUNDED
# (never unbounded) and is overridable for slower hosts.
HAPPY_TIMEOUT_SECS="${AGENT_EXEC_E2E_HAPPY_TIMEOUT_SECS:-120}"
[[ "$HAPPY_TIMEOUT_SECS" =~ ^[1-9][0-9]*$ ]] || {
  echo "error: AGENT_EXEC_E2E_HAPPY_TIMEOUT_SECS must be a positive integer, got '$HAPPY_TIMEOUT_SECS'" >&2
  exit 2
}
# Poll slack on top of the exec budget: the status merge-patch and the watch
# cadence still need to land after the runner exits.
HAPPY_POLL_SECS=$((HAPPY_TIMEOUT_SECS + 30))

pick_port() {
  if command -v python3 >/dev/null 2>&1; then
    python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()' 2>/dev/null \
      || echo $((20000 + RANDOM % 10000))
  else
    echo $((20000 + RANDOM % 10000))
  fi
}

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

PASS=0; FAIL=0; WARN=0
ok()   { echo "OK    $*"; PASS=$((PASS+1)); }
bad()  { echo "FAIL  $*"; FAIL=$((FAIL+1)); }
warn() { echo "WARN  $*"; WARN=$((WARN+1)); }

PORT="$(pick_port)"        # anyhome NFS plane
API_PORT="$(pick_port)"    # apiserver
BASE="http://127.0.0.1:$API_PORT"
TMP="$(mktemp -d /tmp/agent-exec-e2e.XXXXXX)"
DATA="$TMP/server-data"
SRV_LOG="$TMP/server.log"
AG1_LOG="$TMP/agent1.log"; AG2_LOG="$TMP/agent2.log"; AG3_LOG="$TMP/agent3.log"
AG4_LOG="$TMP/agent4.log"
SRV_PID=""; AG1_PID=""; AG2_PID=""; AG3_PID=""; AG4_PID=""

# The behavior-switching opencoder stub: the LAST positional arg is the
# task prompt (spec.prompt), so one binary serves every probe.
STUB="$TMP/opencoder"
cat > "$STUB" <<'STUBEOF'
#!/bin/sh
export PATH=/bin:/usr/bin
task=""
for a in "$@"; do task="$a"; done
case "$task" in
  e2e-fail)   echo "[session e2e-fail-s]" >&2; exit 7 ;;
  e2e-hang)   sleep 60 ;;
  e2e-marker) echo "marker $task" > marker.txt; echo "[session e2e-ok-s]" >&2; exit 0 ;;
  *)          echo "[session e2e-ok-s]" >&2; exit 0 ;;
esac
STUBEOF
chmod 755 "$STUB"

# KEEP_TMP=1 keeps the temp dir; by default it follows KEEP_LOGS (the
# all-gates log-retention switch), so a kept gate run keeps this run's
# logs too.
KEEP_TMP="${KEEP_TMP:-${KEEP_LOGS:-0}}"
cleanup() {
  trap - EXIT INT TERM
  echo
  echo "agent-exec e2e: tearing down ..."
  for p in "$AG4_PID" "$AG3_PID" "$AG2_PID" "$AG1_PID" "$SRV_PID"; do stop_pid "$p"; done
  # Belt-and-braces: an executor SIGKILLed mid-attempt could orphan its stub
  # child (the stub sleeps 60 s for G4). The stub path is unique to this run,
  # so the sweep can only ever match this run's processes.
  if command -v pkill >/dev/null 2>&1; then
    pkill -f "$STUB" 2>/dev/null || true
  fi
  # The per-address workspace root mounts stay for the loop's lifetime by
  # design; the run is over, so unmount them before the datadir rm (an
  # EBUSY here would also leak system-wide mounts into other gates).
  while read -r _ mp _; do
    case "$mp" in "$TMP"/*) umount -f "$mp" 2>/dev/null || umount -l "$mp" 2>/dev/null || true ;; esac
  done < /proc/self/mounts
  if [[ "$KEEP_TMP" == "1" ]]; then
    echo "agent-exec e2e: logs kept at $TMP (KEEP_TMP=1)"
    return
  fi
  rm -rf "$TMP" 2>/dev/null || true
  echo "agent-exec e2e: bye."
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

post_agent() { # name node prompt [workspace-annotation]
  local name="$1" node="$2" prompt="$3" ann="${4:-}" body annjson=""
  if [[ -n "$ann" ]]; then
    annjson=",\"annotations\":{\"init-pro.io/workspace\":\"$ann\"}"
  fi
  body="{\"apiVersion\":\"init-pro.io/v1\",\"kind\":\"Agent\",\"metadata\":{\"name\":\"$name\",\"namespace\":\"default\"$annjson},\"spec\":{\"prompt\":\"$prompt\",\"nodeName\":\"$node\"},\"status\":{\"phase\":\"Pending\"}}"
  curl -s -o "$TMP/post-$name.out" -w '%{http_code}' -X POST \
    -H 'Content-Type: application/json' --data-binary "$body" \
    "$BASE/apis/init-pro.io/v1/namespaces/default/agents"
}

# poll_agent NAME SECONDS PHASE [REASON]: 0 iff the object reaches PHASE
# (and, when given, a Ready condition with that reason) within SECONDS.
# The per-request --max-time only bounds one hung GET; the SECONDS budget
# and the 0.5 s cadence are unchanged.
poll_agent() {
  local name="$1" budget="$2" phase="$3" reason="${4:-}" url raw i
  url="$BASE/apis/init-pro.io/v1/namespaces/default/agents/$name"
  for i in $(seq 1 $((budget * 2))); do
    raw="$(curl -s --max-time 2 "$url" || true)"
    if echo "$raw" | grep -q "\"phase\":\"$phase\""; then
      if [[ -z "$reason" ]] || echo "$raw" | grep -q "\"reason\":\"$reason\""; then
        printf '%s' "$raw" > "$TMP/obs-$name.json"
        return 0
      fi
    fi
    sleep 0.5
  done
  printf '%s' "$raw" > "$TMP/obs-$name.json"
  return 1
}

# Last observed status of one Agent, straight from the compact JSON
# poll_agent saved (phase + the first condition's reason/message). Used by
# the G1 failure path so the report says WHERE the attempt actually got to.
obs_status() { # name
  local f="$TMP/obs-$1.json" phase reason message
  if [[ ! -s "$f" ]]; then
    echo "    (no observation recorded for $1)"
    return 0
  fi
  phase="$(grep -o '"phase":"[^"]*"' "$f" 2>/dev/null | head -1 || true)"
  reason="$(grep -o '"reason":"[^"]*"' "$f" 2>/dev/null | head -1 || true)"
  message="$(grep -o '"message":"[^"]*"' "$f" 2>/dev/null | head -1 || true)"
  echo "    phase:   ${phase:-<none>}"
  echo "    reason:  ${reason:-<none>}"
  echo "    message: ${message:-<none>}"
}

# Key diagnostics from one agent log: the agent/runner/exec/sandbox/error
# lines (fallback: the plain tail) -- enough to see WHY a G1 attempt died.
agent_log_diag() { # logfile [lines]
  local log="$1" n="${2:-25}" hits
  if [[ ! -s "$log" ]]; then
    echo "    (empty log at $log)"
    return 0
  fi
  hits="$(grep -Ei 'agent|runner|exec|sandbox|error|fail|warn|panic' "$log" 2>/dev/null | tail -n "$n" || true)"
  if [[ -n "$hits" ]]; then
    echo "$hits"
  else
    tail -n "$n" "$log" 2>/dev/null || true
  fi
}

# --- boot server + agents ----------------------------------------------------
# Server: anyhome on $PORT; controllers/scheduler/kube-proxy off (the probes
# use PRE-BOUND agents, so no scheduler is needed to fill spec.nodeName).
"$BIN" server \
  --data-dir "$DATA" \
  --bind-address 127.0.0.1 \
  --https-listen-port "$API_PORT" \
  --anyhome-addr "127.0.0.1:$PORT" \
  --disable-controller-manager \
  --disable-scheduler \
  --disable-kube-proxy >"$SRV_LOG" 2>&1 &
SRV_PID=$!

for _ in $(seq 1 60); do
  curl -sf --max-time 2 -o /dev/null "$BASE/readyz" 2>/dev/null && break
  curl -sf --max-time 2 -o /dev/null "$BASE/api/v1/namespaces/default/configmaps" 2>/dev/null && break
  kill -0 "$SRV_PID" 2>/dev/null || break
  sleep 0.5
done
if ! curl -sf --max-time 2 -o /dev/null "$BASE/api/v1/namespaces/default/configmaps"; then
  echo "--- server log ($SRV_LOG) ---"; cat "$SRV_LOG" || true
  bad "server never answered on $BASE"
  echo "agent-exec e2e: $PASS passed, $FAIL failed, $WARN warnings"
  exit 1
fi
ok "S1  server up on $BASE (anyhome on 127.0.0.1:$PORT)"

# Workspace mode for the EXECUTOR agents (agent2 = happy path, agent4 = G4
# timeout): NFS subpath mounts when root + mount.nfs exist (the real Q36/Q37
# flow), node-local fallback otherwise.
if [[ "$NFS_MODE" == "1" ]]; then
  EXEC_ADDR="127.0.0.1:$PORT"
else
  EXEC_ADDR=""   # empty --anyhome-addr = annotation-only mode (local fallback)
fi

# agent2: the happy-path executor (G1/G3). Its exec budget is BOUNDED but
# sized for cold NFS/host I/O (HAPPY_TIMEOUT_SECS); G4 does NOT run here.
AG2_FLAGS=(--data-dir "$TMP/agent2-data" --server "$BASE" --token e2e-token --node-name e2e-agent2 --kubelet-port 10261 --flannel-backend none)
if [[ -n "$EXEC_ADDR" ]]; then
  AG2_FLAGS+=(--anyhome-addr "$EXEC_ADDR")
else
  AG2_FLAGS+=(--anyhome-addr="")   # empty = annotation-only (local fallback)
fi
INIT_PRO_AGENT_RUNNER_BIN="$STUB" INIT_PRO_AGENT_EXEC_TIMEOUT_SECS="$HAPPY_TIMEOUT_SECS" \
  "$BIN" agent "${AG2_FLAGS[@]}" >"$AG2_LOG" 2>&1 &
AG2_PID=$!

# agent4: the DEDICATED G4 timeout executor. It MUST carry the strict 3 s
# budget (the G4 assertion depends on it) and the same workspace mode as
# agent2 so the timeout path is exercised exactly as before; e2e-g4 is the
# only Agent ever bound to this node.
AG4_FLAGS=(--data-dir "$TMP/agent4-data" --server "$BASE" --token e2e-token --node-name e2e-agent4 --kubelet-port 10264 --flannel-backend none)
if [[ -n "$EXEC_ADDR" ]]; then
  AG4_FLAGS+=(--anyhome-addr "$EXEC_ADDR")
else
  AG4_FLAGS+=(--anyhome-addr="")   # empty = annotation-only (local fallback)
fi
INIT_PRO_AGENT_RUNNER_BIN="$STUB" INIT_PRO_AGENT_EXEC_TIMEOUT_SECS=3 \
  "$BIN" agent "${AG4_FLAGS[@]}" >"$AG4_LOG" 2>&1 &
AG4_PID=$!

# agent3: NO runner binary (override points at a missing path; discovery
# treats an explicit-but-missing override as RunnerMissing, no fallback).
INIT_PRO_AGENT_RUNNER_BIN="$TMP/definitely-not-here" \
  "$BIN" agent \
    --data-dir "$TMP/agent3-data" \
    --server "$BASE" \
    --token e2e-token \
    --node-name e2e-agent3 --kubelet-port 10262 \
    --flannel-backend none \
    --anyhome-addr="" >"$AG3_LOG" 2>&1 &
AG3_PID=$!

# agent1: the loop is OFF entirely (--disable-agent-exec); bound Agents
# must stay Pending forever (G7).
"$BIN" agent \
    --data-dir "$TMP/agent1-data" \
    --server "$BASE" \
    --token e2e-token \
    --node-name e2e-agent1 --kubelet-port 10263 \
    --flannel-backend none \
    --disable-agent-exec >"$AG1_LOG" 2>&1 &
AG1_PID=$!

sleep 1
# S2 doubles as a boot gate: every agent process must still be alive. A dead
# executor would otherwise surface later as a confusing per-case failure.
DEAD_AGENTS=""
for spec in "agent1:$AG1_PID" "agent2:$AG2_PID" "agent3:$AG3_PID" "agent4:$AG4_PID"; do
  _name="${spec%%:*}"; _pid="${spec#*:}"
  [[ -n "$_pid" ]] || continue
  kill -0 "$_pid" 2>/dev/null || DEAD_AGENTS="$DEAD_AGENTS $_name"
done
if [[ -z "$DEAD_AGENTS" ]]; then
  ok "S2  4 agents booted (executor mode: $( [[ $NFS_MODE == 1 ]] && echo anyhome-nfs || echo local-fallback ); happy exec budget: ${HAPPY_TIMEOUT_SECS}s, G4 timeout executor: 3s)"
else
  bad "S2  agents exited during boot:$DEAD_AGENTS"
  for _name in $DEAD_AGENTS; do
    case "$_name" in
      agent1) _log="$AG1_LOG" ;;
      agent2) _log="$AG2_LOG" ;;
      agent3) _log="$AG3_LOG" ;;
      agent4) _log="$AG4_LOG" ;;
    esac
    echo "--- S2 ${_name} log: key lines (full log: $_log) ---"
    agent_log_diag "$_log" 25
  done
fi

# --- G1: happy path (REQUIRED) ----------------------------------------------
# Poll budget = happy exec budget + slack: a cold NFS/host attempt may
# legitimately take tens of seconds, but it stays bounded either way.
CODE="$(post_agent e2e-g1 e2e-agent2 e2e-marker || echo 000)"
if poll_agent e2e-g1 "$HAPPY_POLL_SECS" Succeeded Completed \
   && grep -q "session e2e-ok-s" "$TMP/obs-e2e-g1.json"; then
  ok "G1  agent executed to Succeeded (Ready=True Completed, session marker in status.message)"
else
  bad "G1  agent did not reach Succeeded/Completed (POST code: $CODE)"
  echo "--- G1 last observed status (e2e-g1) ---"
  obs_status e2e-g1
  echo "--- G1 executor agent log: key lines (full log: $AG2_LOG) ---"
  agent_log_diag "$AG2_LOG" 25
  if grep -q '"reason":"ExecTimeout"' "$TMP/obs-e2e-g1.json" 2>/dev/null; then
    echo "--- G1 hint: the happy-path attempt hit ExecTimeout under the ${HAPPY_TIMEOUT_SECS}s budget;"
    echo "    raise AGENT_EXEC_E2E_HAPPY_TIMEOUT_SECS on slow hosts, or inspect workspace I/O above ---"
  fi
fi

# --- G2: workdir is the workspace (REQUIRED) ---------------------------------
if [[ "$NFS_MODE" == "1" ]]; then
  WS_MARKER="$DATA/anyhome/fs/agent/e2e-g1/marker.txt"
else
  WS_MARKER="$TMP/agent2-data/agent-ws/e2e-g1/marker.txt"
fi
if grep -q "marker e2e-marker" "$WS_MARKER" 2>/dev/null; then
  ok "G2  stub cwd was the workspace ($WS_MARKER)"
else
  bad "G2  marker.txt missing at $WS_MARKER"
  echo "--- G2 workspace listing ($(dirname "$WS_MARKER")) ---"
  ls -la "$(dirname "$WS_MARKER")" 2>/dev/null || echo "    (workspace dir absent)"
  agent_log_diag "$AG2_LOG" 15
fi

# --- G3: nonzero exit -> RunnerFailed (REQUIRED) ------------------------------
CODE="$(post_agent e2e-g3 e2e-agent2 e2e-fail || echo 000)"
if poll_agent e2e-g3 "$HAPPY_POLL_SECS" Failed RunnerFailed \
   && grep -q "exit 7" "$TMP/obs-e2e-g3.json"; then
  ok "G3  nonzero exit surfaced as Failed/RunnerFailed (exit 7 in message)"
else
  bad "G3  agent did not surface RunnerFailed (POST code: $CODE)"
  echo "--- G3 last observed status (e2e-g3) ---"
  obs_status e2e-g3
  echo "--- G3 executor agent log: key lines (full log: $AG2_LOG) ---"
  agent_log_diag "$AG2_LOG" 25
fi

# --- G4: hang -> ExecTimeout (REQUIRED) --------------------------------------
# Dedicated timeout executor (agent4): strict 3 s budget + the unchanged
# 60 s stub hang. The assertion stays exactly as strict as before (a 30 s
# poll is ample for the 3 s kill + status write-back).
CODE="$(post_agent e2e-g4 e2e-agent4 e2e-hang || echo 000)"
if poll_agent e2e-g4 30 Failed ExecTimeout; then
  ok "G4  hung runner killed and marked Failed/ExecTimeout (dedicated 3s executor)"
else
  bad "G4  hung agent did not surface ExecTimeout (POST code: $CODE)"
  echo "--- G4 last observed status (e2e-g4) ---"
  obs_status e2e-g4
  echo "--- G4 timeout executor (agent4) log: key lines (full log: $AG4_LOG) ---"
  agent_log_diag "$AG4_LOG" 25
fi

# --- G5: no runner binary -> RunnerMissing, stays Pending (REQUIRED) ----------
CODE="$(post_agent e2e-g5 e2e-agent3 noprompt || echo 000)"
if poll_agent e2e-g5 30 Pending RunnerMissing; then
  ok "G5  runnerless agent stays Pending with Ready=False RunnerMissing"
else
  bad "G5  runnerless agent did not report RunnerMissing (POST code: $CODE)"
  echo "--- G5 last observed status (e2e-g5) ---"
  obs_status e2e-g5
  echo "--- G5 runnerless agent (agent3) log: key lines (full log: $AG3_LOG) ---"
  agent_log_diag "$AG3_LOG" 25
fi

# --- G6: keeper scaffold of the shared workspace bytes -----------------------
if [[ "$NFS_MODE" == "1" ]]; then
  WS_DIR="$DATA/anyhome/fs/agent/e2e-g1"
  if [[ -d "$WS_DIR/skills" && -d "$WS_DIR/tools" && -d "$WS_DIR/mem" && -f "$WS_DIR/prompt.md" ]]; then
    ok "G6  keeper scaffolded skills/ tools/ mem/ prompt.md in the anyhome export"
  else
    bad "G6  keeper scaffold incomplete under $WS_DIR"
    echo "--- G6 workspace listing ($WS_DIR) ---"
    ls -la "$WS_DIR" 2>/dev/null || echo "    (workspace dir absent)"
  fi
else
  WS_DIR="$TMP/agent2-data/agent-ws/e2e-g1"
  if [[ -d "$WS_DIR/skills" && -d "$WS_DIR/mem" && -L "$WS_DIR/.opencoder/skills" ]]; then
    ok "G6  node-local scaffold present (skills/ mem/ + .opencoder/skills bridge)"
  else
    warn "G6  node-local scaffold incomplete under $WS_DIR (informational)"
  fi
fi

# --- G7: --disable-agent-exec keeps Agents Pending (INFORMATIONAL) ------------
CODE="$(post_agent e2e-g7 e2e-agent1 "" || echo 000)"
if poll_agent e2e-g7 6 Pending && ! grep -q '"phase":"Running"' "$TMP/obs-e2e-g7.json"; then
  ok "G7  --disable-agent-exec kept the bound Agent Pending (informational)"
else
  warn "G7  disabled-loop agent changed phase (informational, POST code: $CODE)"
fi

# --- summary ------------------------------------------------------------------
echo
echo "agent-exec e2e: $PASS passed, $FAIL failed, $WARN warnings"
if [[ "$FAIL" == "0" ]]; then
  echo "ALL agent-exec e2e required checks passed (G1-G5$( [[ $NFS_MODE == 1 ]] && echo +G6 ))"
  exit 0
fi
echo "agent-exec e2e FAILED" >&2
exit 1
