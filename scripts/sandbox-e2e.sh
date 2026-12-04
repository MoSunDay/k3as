#!/usr/bin/env bash
# T7.7 (Q63): privileged-Linux e2e for the hardened Agent sandbox — the
# real-machine acceptance of the Q63 containment plane over a real
# `init-pro server` + seven `init-pro agent`s (a1: sandbox+broker node with
# credential canaries in its host env; a2: sandbox node with a 5 s exec
# budget; a3: node WITHOUT INIT_PRO_AGENT_SANDBOX but with the legacy
# runner staged; a4: MANDATING node -- INIT_PRO_AGENT_REQUIRE_SANDBOX=1;
# a5: the REAL hardened `agent-runner` in normal mode behind the
# per-attempt broker; a6: the REAL hardened `agent-runner` on a sandbox
# node WITHOUT a broker -- SA9h; a7: a plain node with NO legacy and NO
# hardened runner at all -- SA6), an ELF runner stub staged into the
# private rootfs, the real hardened `agent-runner` (probe mode SA8, normal
# mode SA9) and loopback python3 fake providers.
#
#   SA1  policy determinism: exit 0 -> Succeeded/Completed; exit 7 ->
#        Failed/RunnerFailed "exit 7"; allowTools ["ssh"] -> Failed/
#        PolicyViolation ("policies may only narrow"); a legacy (no
#        spec.sandbox) Agent still runs the Q37 path on a3.
#   SA2  identity + fs/net containment: uid/gid 1000/1000, CapEff 0,
#        NoNewPrivs 1, hostname = agent name, rootfs NOT writable,
#        workspace writable, fresh netns (connect to the LIVE loopback
#        provider fails).
#   SA3  broker lifecycle: socket alive while Running, sandbox env carries
#        the IN-CONTAINER endpoint /broker/provider.sock, revoked at end.
#   SA4  cgroup limits inside the sandbox (268435456 / 64 / "50000
#        100000") + four-way cleanup (natural exit, orphan descendants
#        via cgroup.kill, hang -> ExecTimeout, delete mid-run): no engine
#        process / attempt cgroup / socket after each terminal state.
#   SA5  credential canaries: sandbox env dump, engine log, agent log, the
#        a1 Agent status objects and server.log contain neither the host env
#        key nor the broker credential; the provider log stays EMPTY (no
#        egress).
#   SA6  fail-closed: a hardened Agent on a7 (NO legacy runner, NO hardened
#        runner, no sandbox config) stays Pending/SandboxUnavailable >= 6 s,
#        no engine, never executes. a3 cannot prove this: its staged legacy
#        runner opens the run-loop gate for every Agent, so the per-record
#        routing regression (legacy RunnerMissing on an empty node) would
#        be masked there.
#   SA7  node-level mandatory hardening: on the mandating node (a4) a
#        legacy (no spec.sandbox) Agent stays Pending/SandboxRequired
#        >= 6 s — the legacy stub never runs, no engine ever spawns.
#   SA8  the D7 in-process tool-dispatch seam (real `agent-runner`, probe
#        mode on the HOST — no LLM): fail-closed policy load, ordinary
#        tool dispatch passes the gate, a denied class is a deterministic
#        exit 4 + the secret-free 6-key audit JSONL, unknown tool = 5,
#        malformed policy = 1.
#   SA9  the real Q63 provider path (D8) on a5: the hardened `agent-runner`
#        runs a NORMAL LLM session inside the sandbox (no credential, no
#        network; INIT_PRO_AGENT_BROKER=/broker/provider.sock is the only
#        provider surface; the node stages the debug runner's loader/libc
#        closure into the private rootfs). SA9a: Succeeded/Completed, the
#        reply is mirrored to .init-pro/reply.md and the loopback provider
#        (which 401s without the broker credential) saw exactly
#        POST /v1/chat/completions with it. SA9b: providerOperations
#        ["embeddings"] widens the operator baseline -> PolicyViolation;
#        providerOperations [] -> exit 7 BEFORE any socket I/O (provider
#        log unchanged); a raw {"op":"evil"} frame on the live socket is
#        refused as not allowlisted. SA9c: no canary in the sa9 workspace,
#        the engine dir, the agent log, the sa9 Agent status objects or
#        server.log; the credential exists only in the provider log, and the
#        host env key never rides upstream.
#        SA9h: normal mode WITHOUT a broker fails closed — the hardened
#        runner is hardened-only (no direct ChatClient / api_key fallback;
#        Q37 legacy is the separate opencoder CLI). Host side: the REAL
#        runner with a workspace config naming the reachable provider9 + a
#        fake key, OPENAI_API_KEY set, INIT_PRO_AGENT_BROKER unset -> exit 7
#        with the secret-free reason and provider9 sees NO request. In the
#        sandbox (a6): the same Agent shape -> Failed/RunnerFailed "exit 7",
#        still no provider request.
#
# SKIP doctrine (engine-selftest parity): missing root, cc, cgroup v2,
# python3 or curl => one SKIP line, exit 0. Anything else FAILs.
# Usage: scripts/sandbox-e2e.sh  (INIT_PRO_BIN / AGENT_RUNNER_BIN overrides)
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
BIN="${INIT_PRO_BIN:-${CARGO_TARGET_DIR:-$ROOT/target}/debug/init-pro}"
# The real hardened agent-runner (T7.7 D7, SA8): an [[bin]] of the `agent`
# crate — NEVER linked into the init-pro multicall (Q36 D1 libsql guard).
RUNNER="${AGENT_RUNNER_BIN:-}"
if [[ -z "$RUNNER" ]]; then
  for c in "${CARGO_TARGET_DIR:-$ROOT/target}/release/agent-runner" \
           "${CARGO_TARGET_DIR:-$ROOT/target}/debug/agent-runner"; do
    [[ -x "$c" ]] && { RUNNER="$c"; break; }
  done
fi

skip() { echo "SKIP sandbox-e2e: $*"; exit 0; }
[[ -x "$BIN" ]] || { echo "error: $BIN not found. Run 'cargo build'." >&2; exit 1; }
[[ -n "$RUNNER" && -x "$RUNNER" ]] || skip "no hardened agent-runner binary found (run 'cargo build --workspace'; or set AGENT_RUNNER_BIN)"
command -v curl >/dev/null 2>&1 || skip "no curl (probes are HTTP-only)"
command -v python3 >/dev/null 2>&1 || skip "no python3 (fake provider)"
command -v cc >/dev/null 2>&1 || skip "no cc (ELF sandbox runner fixture)"
command -v pgrep >/dev/null 2>&1 || skip "no pgrep"
[[ "$(id -u)" -eq 0 ]] || skip "requires real root (clone3/mount namespaces)"
[[ -f /sys/fs/cgroup/cgroup.controllers ]] || skip "cgroup v2 is not mounted"

pick_port() {
  python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()' 2>/dev/null \
    || echo $((20000 + RANDOM % 10000))
}
stop_pid() {  # TERM, up to 5 s grace, then KILL + reap
  local p="$1"
  [[ -n "$p" ]] || return 0
  kill -TERM "$p" 2>/dev/null || true
  for _ in $(seq 1 50); do kill -0 "$p" 2>/dev/null || return 0; sleep 0.1; done
  kill -KILL "$p" 2>/dev/null || true
  wait "$p" 2>/dev/null || true
}

PASS=0; FAIL=0
ok()  { echo "OK    $*"; PASS=$((PASS+1)); }
bad() { echo "FAIL  $*"; FAIL=$((FAIL+1)); }
note(){ echo "----  $*"; }

API_PORT="$(pick_port)"; PROV_PORT="$(pick_port)"
BASE="http://127.0.0.1:$API_PORT"
TMP="$(mktemp -d /tmp/sandbox-e2e.XXXXXX)"
A1="$TMP/a1-data"; A2="$TMP/a2-data"; A3="$TMP/a3-data"; A4="$TMP/a4-data"
A5="$TMP/a5-data"; A6="$TMP/a6-data"; A7="$TMP/a7-data"
SRV_PID=""; A1_PID=""; A2_PID=""; A3_PID=""; A4_PID=""; A5_PID=""; A6_PID=""; A7_PID=""; PROV_PID=""; PROV9_PID=""
FAKE_OPENAI="$ROOT/scripts/lib/fake-openai.py"

KEEP_TMP="${KEEP_TMP:-0}"
cleanup() {
  trap - EXIT INT TERM
  echo; echo "sandbox e2e: tearing down ..."
  for p in "$A7_PID" "$A6_PID" "$A5_PID" "$A4_PID" "$A3_PID" "$A2_PID" "$A1_PID" "$PROV9_PID" "$PROV_PID" "$SRV_PID"; do stop_pid "$p"; done
  pkill -f "engine serve --socket $TMP/" 2>/dev/null || true  # failed-check strays
  if [[ "$KEEP_TMP" == "1" ]]; then echo "sandbox e2e: logs kept at $TMP (KEEP_TMP=1)"; return; fi
  rm -rf "$TMP" 2>/dev/null || true
  echo "sandbox e2e: bye."
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

# --- ELF runner stub staged into the private rootfs -----------------------------
# Production stages only the runner and its ELF loader/DT_NEEDED closure;
# the fixture therefore has no shebang or sibling-busybox dependency. The
# unconditional reports mkdir doubles as the execution marker for SA6.
mkdir -p "$TMP/runner"
cc -O2 -Wall -Wextra -Werror -DPROVIDER_PORT="$PROV_PORT" \
  -o "$TMP/runner/stub" "$ROOT/scripts/lib/sandbox-stub.c"
chmod 755 "$TMP/runner/stub"

# --- legacy Q37 stub (HOST paths; runs uncontained on a3) ------------------------
cat > "$TMP/legacy-stub" <<'LEGACY'
#!/bin/sh
task=""
for a in "$@"; do task="$a"; done
mkdir -p reports
case "$task" in
  *) echo "[session sa1-legacy-s]" >&2; exit 0 ;;
esac
LEGACY
chmod 755 "$TMP/legacy-stub"

# --- fake provider (loopback-only upstream; log must stay EMPTY) -----------------
cat > "$TMP/provider.py" <<'PY'
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer
port = int(sys.argv[1]); log = open(sys.argv[2], "a", buffering=1)
class H(BaseHTTPRequestHandler):
    def _note(self):
        log.write("%s %s Authorization=%s\n" % (self.command, self.path, self.headers.get("Authorization", "-")))
    def do_GET(self):
        self._note(); self._send()
    def do_POST(self):
        self._note(); self.rfile.read(int(self.headers.get("Content-Length") or 0)); self._send()
    def _send(self):
        body = b'{"ok":true}'
        self.send_response(200); self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
    def log_message(self, *a):
        pass
HTTPServer(("127.0.0.1", port), H).serve_forever()
PY
python3 "$TMP/provider.py" "$PROV_PORT" "$TMP/provider.log" &
PROV_PID=$!
for _ in $(seq 1 40); do
  curl -sf -o /dev/null "http://127.0.0.1:$PROV_PORT/" 2>/dev/null && break
  kill -0 "$PROV_PID" 2>/dev/null || break; sleep 0.25
done
curl -sf -o /dev/null "http://127.0.0.1:$PROV_PORT/" || { echo "provider never answered" >&2; exit 1; }
: > "$TMP/provider.log"   # the readiness probe must not count as egress

# --- boot server + agents ---------------------------------------------------------
"$BIN" server --data-dir "$TMP/server-data" --bind-address 127.0.0.1 \
  --https-listen-port "$API_PORT" --disable-controller-manager \
  --disable-scheduler --disable-kube-proxy --disable-anyhome >"$TMP/server.log" 2>&1 &
SRV_PID=$!
for _ in $(seq 1 60); do
  curl -sf -o /dev/null "$BASE/readyz" 2>/dev/null && break
  curl -sf -o /dev/null "$BASE/api/v1/namespaces/default/configmaps" 2>/dev/null && break
  kill -0 "$SRV_PID" 2>/dev/null || break; sleep 0.5
done
curl -sf -o /dev/null "$BASE/api/v1/namespaces/default/configmaps" \
  || { echo "--- server log ---"; cat "$TMP/server.log"; echo "server never answered on $BASE" >&2; exit 1; }
note "S0  server up on $BASE, fake provider on 127.0.0.1:$PROV_PORT"

# Review isolation gaps: the node reads its broker knobs from the AGENT's own
# environment, so a host INIT_PRO_AGENT_BROKER_* would silently turn a
# no-broker/plain node (a2/a3/a4/a6/a7) into a broker node and void the
# SA4c/SA6/SA9h "no broker" premises. The same leak applies to the rest of
# the agent-exec family: a host INIT_PRO_AGENT_SANDBOX /
# INIT_PRO_AGENT_REQUIRE_SANDBOX would turn a plain node into a sandbox /
# mandating node, a host INIT_PRO_AGENT_RUNNER_BIN /
# INIT_PRO_AGENT_HARDENED_RUNNER_BIN would stage a runner the node must not
# have (on a7 that would open the run-loop gate and void the SA6 premise),
# and INIT_PRO_AGENT_EXEC_TIMEOUT_SECS would override the per-node budgets.
# Every node therefore launches with the whole reserved family removed; the
# nodes that configure a knob re-state it explicitly. Targeted `env -u`
# keeps the rest of the environment (PATH/HOME/proxies) intact -- no
# env_clear.
CLEAN_AGENT_ENV=(
  -u INIT_PRO_AGENT_BROKER
  -u INIT_PRO_AGENT_BROKER_UPSTREAM
  -u INIT_PRO_AGENT_BROKER_OPS
  -u INIT_PRO_AGENT_BROKER_CREDENTIAL
  -u INIT_PRO_AGENT_BROKER_CREDENTIAL_HEADER
  -u INIT_PRO_AGENT_BROKER_TIMEOUT
  -u INIT_PRO_AGENT_SANDBOX
  -u INIT_PRO_AGENT_REQUIRE_SANDBOX
  -u INIT_PRO_AGENT_HARDENED_RUNNER_BIN
  -u INIT_PRO_AGENT_RUNNER_BIN
  -u INIT_PRO_AGENT_EXEC_TIMEOUT_SECS
)
# start_agent DD LOG NODE KUBELET_PORT [ENV=V ...]; PID lands in $!.
start_agent() {
  local dd="$1" logf="$2" node="$3" kp="$4"; shift 4
  env "${CLEAN_AGENT_ENV[@]}" "$@" "$BIN" agent --data-dir "$dd" --server "$BASE" --token e2e-token \
    --node-name "$node" --kubelet-port "$kp" --flannel-backend none \
    --anyhome-addr= >"$logf" 2>&1 &
}
# a1: hardened sandbox + per-attempt broker; host env has canaries it must NEVER see.
# T7.7 D7: the sandbox exec is the HARDENED agent-runner, so the stub rides
# INIT_PRO_AGENT_HARDENED_RUNNER_BIN (the legacy INIT_PRO_AGENT_RUNNER_BIN
# only proves the legacy runner slot is staged for node readiness).
start_agent "$A1" "$TMP/a1.log" sbx-a1 10273 \
  INIT_PRO_AGENT_SANDBOX=1 \
  INIT_PRO_AGENT_RUNNER_BIN="$TMP/runner/stub" \
  INIT_PRO_AGENT_HARDENED_RUNNER_BIN="$TMP/runner/stub" \
  INIT_PRO_AGENT_BROKER_UPSTREAM="http://127.0.0.1:$PROV_PORT" \
  INIT_PRO_AGENT_BROKER_OPS="chat, embed" \
  INIT_PRO_AGENT_BROKER_CREDENTIAL="secret-canary-sbx" \
  OPENROUTER_API_KEY="env-canary-zz9"
A1_PID=$!
# a2: hardened sandbox, 5 s exec budget (SA4c), no broker (host knobs stripped).
start_agent "$A2" "$TMP/a2.log" sbx-a2 10274 \
  INIT_PRO_AGENT_SANDBOX=1 \
  INIT_PRO_AGENT_RUNNER_BIN="$TMP/runner/stub" \
  INIT_PRO_AGENT_HARDENED_RUNNER_BIN="$TMP/runner/stub" \
  INIT_PRO_AGENT_EXEC_TIMEOUT_SECS=5
A2_PID=$!
# a3: NO sandbox plane, legacy runner staged (SA1d Q37 parity only). It
# cannot carry SA6 any more: the staged legacy runner opens the run-loop
# gate for EVERY Agent, which would mask the per-record routing regression
# (that is a7's job below).
start_agent "$A3" "$TMP/a3.log" sbx-a3 10275 \
  INIT_PRO_AGENT_RUNNER_BIN="$TMP/legacy-stub"
A3_PID=$!
# a4: MANDATING node (SA7): INIT_PRO_AGENT_REQUIRE_SANDBOX=true (the clap
# bool env accepts only true/false) — a legacy Agent must be refused
# outright; the legacy stub is staged as a tripwire (if the mandate leaked,
# sa7-legacy would run it and leave its marker).
start_agent "$A4" "$TMP/a4.log" sbx-a4 10276 \
  INIT_PRO_AGENT_SANDBOX=1 \
  INIT_PRO_AGENT_REQUIRE_SANDBOX=true \
  INIT_PRO_AGENT_RUNNER_BIN="$TMP/legacy-stub" \
  INIT_PRO_AGENT_HARDENED_RUNNER_BIN="$TMP/runner/stub"
A4_PID=$!
# a5 (SA9): the REAL hardened agent-runner in normal mode. It rides
# INIT_PRO_AGENT_HARDENED_RUNNER_BIN. The node stages ONLY this file and
# its ELF dependency closure (never the parent directory); the debug build
# is dynamically linked, so the node stages its loader + libc
# closure into the private rootfs (D8). The broker upstream is a SECOND
# fake-openai instance that demands the broker credential (401 otherwise),
# answers after --delay (keeps the per-attempt socket observable) and logs
# every request. Ops are OpenAI-style relative paths: the policy token is
# the same string the broker joins onto the upstream base. The broker
# credential is the COMPLETE header value (`Bearer …`): the node injects
# it verbatim, so a bare token would be answered with 401 upstream.
mkdir -p "$TMP/runner9"; cp "$RUNNER" "$TMP/runner9/agent-runner"; chmod 755 "$TMP/runner9/agent-runner"
PROV9_PORT="$(pick_port)"
python3 "$FAKE_OPENAI" --port "$PROV9_PORT" --model fake-sbx9 --delay 2 \
  --log "$TMP/provider9.log" --require-auth "Bearer secret-canary-sbx9" >"$TMP/provider9.out" 2>&1 &
PROV9_PID=$!
for _ in $(seq 1 40); do
  curl -sf -o /dev/null "http://127.0.0.1:$PROV9_PORT/health" 2>/dev/null && break
  kill -0 "$PROV9_PID" 2>/dev/null || break; sleep 0.25
done
curl -sf -o /dev/null "http://127.0.0.1:$PROV9_PORT/health" || { echo "provider9 never answered" >&2; cat "$TMP/provider9.out"; exit 1; }
start_agent "$A5" "$TMP/a5.log" sbx-a5 10277 \
  INIT_PRO_AGENT_SANDBOX=1 \
  INIT_PRO_AGENT_RUNNER_BIN="$TMP/runner9/agent-runner" \
  INIT_PRO_AGENT_HARDENED_RUNNER_BIN="$TMP/runner9/agent-runner" \
  INIT_PRO_AGENT_BROKER_UPSTREAM="http://127.0.0.1:$PROV9_PORT/v1" \
  INIT_PRO_AGENT_BROKER_OPS="chat/completions" \
  INIT_PRO_AGENT_BROKER_CREDENTIAL="Bearer secret-canary-sbx9" \
  OPENROUTER_API_KEY="env-canary-zz9"
A5_PID=$!
# a6 (SA9h): the REAL hardened agent-runner on a sandbox node WITHOUT a
# broker (no INIT_PRO_AGENT_BROKER_UPSTREAM/OPS/CREDENTIAL => the node spawns
# no per-attempt broker and the sandbox env carries no INIT_PRO_AGENT_BROKER;
# CLEAN_AGENT_ENV above strips any host value, so the absence is the test's
# premise rather than an accident of the invoking environment).
# Normal mode must FAIL CLOSED (exit 7 -> RunnerFailed), never fall back to
# a direct provider client; the legacy runner slot is only the readiness
# tripwire (the hardened Agent never runs it).
start_agent "$A6" "$TMP/a6.log" sbx-a6 10278 \
  INIT_PRO_AGENT_SANDBOX=1 \
  INIT_PRO_AGENT_RUNNER_BIN="$TMP/runner9/agent-runner" \
  INIT_PRO_AGENT_HARDENED_RUNNER_BIN="$TMP/runner9/agent-runner"
A6_PID=$!
# a7 (SA6): a plain node with NO legacy runner, NO hardened runner and no
# sandbox config -- nothing staged at all. Merely unsetting the knobs is
# NOT enough: the node auto-discovers `target/{release,debug}/agent-runner`
# next to the running binary and `link_repos/opencoder/target/release/
# opencoder` in a dev tree, which would stage a runner behind the test's
# back (a legacy runner opens the run-loop gate and masks the regression
# the case exists for). Both override knobs therefore point at a path that
# does not exist: the legacy staging yields None (RunnerMissing
# degradation) and the hardened staging fails closed into None (warned) --
# the startup line asserts `runner=None hardened_runner=None
# sandbox_config=false hardened_stack_ready=false` in SA6.
NO_RUNNER="$TMP/no-such-runner"
start_agent "$A7" "$TMP/a7.log" sbx-a7 10279 \
  INIT_PRO_AGENT_RUNNER_BIN="$NO_RUNNER" \
  INIT_PRO_AGENT_HARDENED_RUNNER_BIN="$NO_RUNNER"
A7_PID=$!
sleep 2
note "S1  agents booted (a1 sandbox+broker, a2 sandbox 5s-budget, a3 plain+legacy runner, a4 mandating, a5 real runner+broker, a6 real runner NO broker, a7 NO runner at all)"

AGENTS="/apis/init-pro.io/v1/namespaces/default/agents"
SANDBOX=',"sandbox":{"mode":"hardened","limits":{"cpuMillis":500,"memoryBytes":268435456,"pidsMax":64}}'

# post NAME NODE PROMPT [SPEC_FRAGMENT] — "" (explicit) = legacy Q37, no
# spec.sandbox; omitting the arg = the standard hardened sandbox fragment.
# Fragments carry their own leading comma (they splice after "nodeName").
post() {
  local name="$1" node="$2" prompt="$3" frag="${4-$SANDBOX}" body
  body='{"apiVersion":"init-pro.io/v1","kind":"Agent","metadata":{"name":"NAME","namespace":"default"},"spec":{"prompt":"PROMPT","nodeName":"NODE"FRAG},"status":{"phase":"Pending"}}'
  body="${body/NAME/$name}"; body="${body/PROMPT/$prompt}"; body="${body/NODE/$node}"; body="${body/FRAG/$frag}"
  curl -s -o "$TMP/post-$name.out" -w '%{http_code}' -X POST \
    -H 'Content-Type: application/json' --data-binary "$body" "$BASE$AGENTS"
}

# poll NAME SECONDS PHASE [REASON]: 0 iff reached in budget; last body kept
# at $TMP/obs-$name.json for substring assertions.
poll() {
  local name="$1" budget="$2" phase="$3" reason="${4:-}" url raw=""
  url="$BASE$AGENTS/$name"
  for _ in $(seq 1 $((budget * 2))); do
    raw="$(curl -s "$url" || true)"
    if echo "$raw" | grep -q "\"phase\":\"$phase\"" \
       && { [[ -z "$reason" ]] || echo "$raw" | grep -q "\"reason\":\"$reason\""; }; then
      printf '%s' "$raw" > "$TMP/obs-$name.json"; return 0
    fi
    sleep 0.5
  done
  printf '%s' "$raw" > "$TMP/obs-$name.json"; return 1
}

# no_leftovers LABEL DATADIR NAME: after 2 s teardown grace the attempt name
# prefix has NO engine process, cgroup dir, or sockets (four-way AS4 face).
# A leak is counted through `bad` and returns 1; call sites append `|| true`
# so the first leak never aborts the suite under `set -e` (the summary at the
# end still reports it and the run still exits 1).
no_leftovers() {
  local label="$1" dd="$2" name="$3"
  sleep 2
  if pgrep -f "engine serve --socket $dd/run/engine/$name-" >/dev/null 2>&1; then
    bad "$label engine process still alive for $name"; return 1
  fi
  if ls -d "/sys/fs/cgroup/init-pro/$name-"* >/dev/null 2>&1; then
    bad "$label cgroup dir leaked for $name"; return 1
  fi
  if ls "$dd/run/engine/$name-"*.sock >/dev/null 2>&1 \
     || ls "$dd/run/agent-broker/$name-"*.sock >/dev/null 2>&1; then
    bad "$label socket leaked for $name"; return 1
  fi
  ok "$label no engine process / cgroup / sockets left for $name"
}

# --- SA1: policy determinism -------------------------------------------------------
CODE="$(post sa1-ok sbx-a1 sa1-ok || echo 000)"
if poll sa1-ok 40 Succeeded Completed; then
  ok "SA1a exit 0 -> Succeeded/Completed"
else
  bad "SA1a no Succeeded/Completed (POST $CODE; $(tail -2 "$TMP/a1.log" 2>/dev/null | tr '\n' ' '))"
fi
CODE="$(post sa1-fail sbx-a1 sa1-fail || echo 000)"
if poll sa1-fail 40 Failed RunnerFailed && grep -q "exit 7" "$TMP/obs-sa1-fail.json"; then
  ok "SA1b exit 7 -> Failed/RunnerFailed (exit 7 in message)"
else
  bad "SA1b no RunnerFailed/exit 7 (POST $CODE)"
fi
CODE="$(post sa1-widen sbx-a1 sa1-ok ",\"policy\":{\"allowTools\":[\"ssh\"]}$SANDBOX" || echo 000)"
if poll sa1-widen 40 Failed PolicyViolation \
   && grep -q "policies may only narrow" "$TMP/obs-sa1-widen.json"; then
  ok "SA1c allowTools [ssh] widens the baseline -> PolicyViolation (deterministic deny)"
else
  bad "SA1c widening not denied as PolicyViolation (POST $CODE)"
fi
CODE="$(post sa1-legacy sbx-a3 sa1-legacy "" || echo 000)"
if poll sa1-legacy 40 Succeeded Completed; then
  ok "SA1d legacy (no spec.sandbox) Agent still runs the Q37 path on a3"
else
  bad "SA1d legacy path broken (POST $CODE)"
fi

# --- SA2: identity + fs/net containment ---------------------------------------------
CODE="$(post sa2-identity sbx-a1 sa2-identity || echo 000)"
R="$A1/agent-ws/sa2-identity/reports/sa2.txt"
if poll sa2-identity 40 Succeeded Completed && [[ -f "$R" ]] \
   && [[ "$(sed -n 1p "$R")" == "1000" && "$(sed -n 2p "$R")" == "1000" ]] \
   && grep -q "CapEff:[[:space:]]*0000000000000000" "$R" \
   && grep -q "NoNewPrivs:[[:space:]]*1" "$R" \
   && grep -qx "sa2-identity" "$R" \
   && grep -q "rootfs-readonly-ok" "$R" && grep -q "ws-write-ok" "$R" \
   && grep -q "netns-isolated-ok" "$R" && ! grep -q "NET-EGRESS" "$R"; then
  ok "SA2  uid/gid 1000/1000, CapEff 0, NoNewPrivs 1, hostname, ro rootfs, rw workspace, net-isolated"
else
  bad "SA2  containment observations wrong (POST $CODE): $(tr '\n' '|' < "$R" 2>/dev/null)"
fi

# --- SA3: per-attempt broker lifecycle -----------------------------------------------
CODE="$(post sa3-socket sbx-a1 sa3-socket || echo 000)"
SOCK=""; LIVE_OK=0
if poll sa3-socket 40 Running; then
  SOCK="$(ls "$A1/run/agent-broker/sa3-socket-"*.sock 2>/dev/null | head -1 || true)"
  [[ -S "$SOCK" ]] && LIVE_OK=1
fi
if poll sa3-socket 40 Succeeded Completed; then
  if [[ "$LIVE_OK" != "1" ]]; then
    bad "SA3  broker socket not observed while Running (POST $CODE)"
  elif [[ -e "$SOCK" ]]; then
    bad "SA3  broker socket NOT revoked after the attempt ($SOCK)"
  elif grep -q "^INIT_PRO_AGENT_BROKER=/broker/provider.sock$" "$A1/agent-ws/sa3-socket/reports/sa3-env.txt"; then
    ok "SA3  broker socket live during Running, env=/broker/provider.sock, revoked at end"
  else
    bad "SA3  env lacks the in-container broker endpoint: $(tr '\n' '|' < "$A1/agent-ws/sa3-socket/reports/sa3-env.txt" 2>/dev/null)"
  fi
  no_leftovers SA3 "$A1" sa3-socket || true
else
  bad "SA3  sa3-socket never Completed (POST $CODE)"
fi

# --- SA4: cgroup limits + four-way cleanup ---------------------------------------------
CODE="$(post sa4-limits sbx-a1 sa4-limits || echo 000)"
L="$A1/agent-ws/sa4-limits/reports/sa4-limits.txt"
if poll sa4-limits 40 Succeeded Completed \
   && grep -qx 64 "$L" && grep -qx 268435456 "$L" && grep -qx "50000 100000" "$L"; then
  ok "SA4a sandbox cgroup limits: pids 64, memory 268435456, cpu 50000 100000"
else
  bad "SA4a limits wrong (POST $CODE): $(tr '\n' '|' < "$L" 2>/dev/null)"
fi
CODE="$(post sa4-kids sbx-a2 sa4-kids || echo 000)"
if poll sa4-kids 40 Succeeded Completed; then
  sleep 2
  if pgrep -f "[/]runner/stub.*sa4-kids" >/dev/null 2>&1; then
    bad "SA4b orphan descendants survived the natural exit (cgroup.kill gap)"
  else
    ok "SA4b orphan sleep descendants reaped by the attempt teardown"
  fi
  no_leftovers SA4b "$A2" sa4-kids || true
else
  bad "SA4b run missing (POST $CODE)"
fi
CODE="$(post sa4-hang sbx-a2 sa4-hang || echo 000)"
if poll sa4-hang 40 Failed ExecTimeout; then
  ok "SA4c hung runner (60 s) killed at the 5 s budget -> Failed/ExecTimeout"
  no_leftovers SA4c "$A2" sa4-hang || true
else
  bad "SA4c no ExecTimeout (POST $CODE)"
fi
CODE="$(post sa4-cancel sbx-a1 sa4-cancel || echo 000)"
if poll sa4-cancel 40 Running; then
  curl -s -o /dev/null -X DELETE "$BASE$AGENTS/sa4-cancel"
  GONE=0
  for _ in $(seq 1 40); do
    curl -sf -o /dev/null "$BASE$AGENTS/sa4-cancel" 2>/dev/null || { GONE=1; break; }
    sleep 0.5
  done
  if [[ "$GONE" == "1" ]]; then
    ok "SA4d delete mid-run removed the object"
    no_leftovers SA4d "$A1" sa4-cancel || true
  else
    bad "SA4d object survived DELETE"
  fi
else
  bad "SA4d never reached Running (POST $CODE)"
fi

# --- SA5: credential canaries never reach the sandbox or logs ---------------------------
S5=0
for f in "$A1/agent-ws/sa3-socket/reports/sa3-env.txt" "$A1/agent-ws/sa2-identity/reports/sa2.txt"; do
  grep -q "canary" "$f" 2>/dev/null && { bad "SA5  canary leaked into sandbox env dump ($f)"; S5=1; }
done
grep -rq "canary" "$A1/run/engine/" 2>/dev/null && { bad "SA5  canary leaked into an engine log"; S5=1; }
grep -q "canary" "$TMP/a1.log" 2>/dev/null && { bad "SA5  canary leaked into the agent log"; S5=1; }
# A credential that rode a runner stderr line into a condition message, or the
# API server itself, must not pass silently either: the a1 Agents' status
# objects (sa4-cancel is deleted mid-run and has no object left) + server.log.
for n in sa1-ok sa1-fail sa1-widen sa2-identity sa3-socket sa4-limits; do
  curl -s -o "$TMP/s5-$n.json" "$BASE$AGENTS/$n" 2>/dev/null || true
  grep -q "canary" "$TMP/s5-$n.json" 2>/dev/null && { bad "SA5  canary leaked into the $n Agent status object"; S5=1; }
done
grep -q "canary" "$TMP/server.log" 2>/dev/null && { bad "SA5  canary leaked into server.log"; S5=1; }
[[ -s "$TMP/provider.log" ]] && { bad "SA5  provider saw egress: $(cat "$TMP/provider.log")"; S5=1; }
[[ "$S5" == "0" ]] && ok "SA5  no env key / broker credential in sandbox env, engine log, agent log, Agent status or server.log; provider log empty"

# --- SA6: fail-closed on the node without the sandbox plane -----------------------------
# a7 has NOTHING staged: no legacy runner, no hardened runner, no sandbox
# config. The run-loop gate is per RECORD: the hardened Agent must still
# reach the attempt and hear Pending/SandboxUnavailable. The old GLOBAL
# gate reported the legacy RunnerMissing here (pointing the operator at
# INIT_PRO_AGENT_RUNNER_BIN, the wrong knob) and the attempt never ran; on
# a3 that was invisible because the staged legacy runner opens the gate.
CODE="$(post sa6-failclosed sbx-a7 sa1-ok || echo 000)"
if poll sa6-failclosed 15 Pending SandboxUnavailable; then
  sleep 6
  if poll sa6-failclosed 2 Pending SandboxUnavailable \
     && ! pgrep -f "engine serve --socket $A7/run/engine/sa6-failclosed-" >/dev/null 2>&1 \
     && ! ls -d "$A7/agent-ws/sa6-failclosed/reports" >/dev/null 2>&1; then
    ok "SA6  hardened Agent on a runner-less plain node (a7: no legacy/hardened runner, no sandbox config) stays Pending/SandboxUnavailable >= 6 s, no engine, never executed"
  else
    bad "SA6  fail-closed broke: $(grep -o '"reason":"[^"]*"' "$TMP/obs-sa6-failclosed.json" 2>/dev/null | head -1 || true)"
  fi
else
  bad "SA6  no Pending/SandboxUnavailable (POST $CODE; $(grep -o '"reason":"[^"]*"' "$TMP/obs-sa6-failclosed.json" 2>/dev/null | head -1 || true); $(tail -2 "$TMP/a7.log" 2>/dev/null | tr '\n' ' '))"
fi
# Premise guard: a7 really booted with nothing staged (ANSI stripped from
# the startup line). A stray host knob or a build-tree auto-discovery would
# stage a runner and turn SA6 into the a3 shape -- gate open for every
# Agent, silently green.
A7_START="$(sed 's/\x1b\[[0-9;]*m//g' "$TMP/a7.log" 2>/dev/null | grep -e 'agent runner starting' | head -1 || true)"
if [[ "$A7_START" == *"runner=None hardened_runner=None sandbox_config=false hardened_stack_ready=false"* ]]; then
  ok "SA6  premise: a7 booted with no legacy/hardened runner and no sandbox config (hardened_stack_ready=false)"
else
  bad "SA6  premise broken: a7 staged a runner or a sandbox config: ${A7_START:-no startup line}"
fi

# --- SA7: node-level mandatory hardening (mandating node refuses legacy) -------------
CODE="$(post sa7-legacy sbx-a4 sa7-legacy "" || echo 000)"
if poll sa7-legacy 15 Pending SandboxRequired; then
  sleep 6
  if poll sa7-legacy 2 Pending SandboxRequired \
     && ! pgrep -f "engine serve --socket $A4/run/engine/sa7-legacy-" >/dev/null 2>&1 \
     && ! ls -d "$A4/agent-ws/sa7-legacy/reports" >/dev/null 2>&1; then
    ok "SA7  mandating node (INIT_PRO_AGENT_REQUIRE_SANDBOX): legacy Agent Pending/SandboxRequired >= 6 s, no engine, legacy stub never ran"
  else
    bad "SA7  mandate broken: $(grep -o '"reason":"[^"]*"' "$TMP/obs-sa7-legacy.json" | head -1)"
  fi
else
  bad "SA7  no Pending/SandboxRequired (POST $CODE; $(tail -2 "$TMP/a4.log" 2>/dev/null | tr '\n' ' '))"
fi

# --- SA8: the D7 in-process tool-dispatch seam (real agent-runner, probe mode) -------
# The hardened agent-runner wraps the WHOLE tool registry behind the Q63
# central gate. Probe mode drives single dispatches on the HOST (no LLM, no
# sandbox) to pin the seam contract: the policy file is fail-closed input,
# allowed classes pass, denied classes are deterministic exit 4 + the
# secret-free 6-key audit JSONL, unknown tools are 5, malformed policy 1.
WS8="$TMP/sa8-ws"; mkdir -p "$WS8/reports" "$WS8/.init-pro"
printf 'sa8-read-marker-ok' > "$WS8/reports/sa8.txt"
POLICY_ALLOW="$WS8/.init-pro/policy.json"          # ordinary tools pass
POLICY_DENY="$WS8/.init-pro/policy-deny.json"      # empty class set: all denied
printf '%s' '{"tools":["ordinary"],"providerOperations":[],"binds":[],"limits":{"cpuMillis":500,"memoryBytes":268435456,"pidsMax":64},"uid":1000,"gid":1000}' > "$POLICY_ALLOW"
printf '%s' '{"tools":[],"providerOperations":[],"binds":[],"limits":{"cpuMillis":500,"memoryBytes":268435456,"pidsMax":64},"uid":1000,"gid":1000}' > "$POLICY_DENY"
probe() { # probe POLICY -- --probe NAME [--probe-input JSON] -> RC + sa8.out/sa8.err
  local pol="$1"; shift
  set +e
  "$RUNNER" --workdir "$WS8" --policy "$pol" --audit "$WS8/.init-pro/audit.jsonl" \
    --attempt sa8-attempt "$@" >"$TMP/sa8.out" 2>"$TMP/sa8.err"
  RC=$?
  set -e
}
probe "$POLICY_ALLOW" --probe read --probe-input '{"path":"reports/sa8.txt"}'
if [[ "$RC" == "0" ]] && grep -q "PROBE-OK" "$TMP/sa8.out" && grep -q "sa8-read-marker-ok" "$TMP/sa8.out"; then
  ok "SA8a allowed ordinary tool dispatches in-process (read -> PROBE-OK, exit 0)"
else
  bad "SA8a read probe not PROBE-OK/0 (rc=$RC; $(head -c 200 "$TMP/sa8.out" | tr '\n' ' '))"
fi
probe "$POLICY_DENY" --probe bash --probe-input '{"command":"id"}'
if [[ "$RC" == "4" ]] && grep -q "denied by the agent action policy" "$TMP/sa8.out" \
   && ! grep -q '"command"' "$WS8/.init-pro/audit.jsonl"; then
  ok "SA8b denied class -> deterministic exit 4, denial marker, no input echo in the audit"
else
  bad "SA8b denial contract broken (rc=$RC; $(head -c 200 "$TMP/sa8.out" | tr '\n' ' '))"
fi
if python3 - "$WS8/.init-pro/audit.jsonl" <<'PY'
import json, sys
lines = [l for l in open(sys.argv[1]) if l.strip()]
assert len(lines) == 1, f"expected exactly 1 audit line, got {len(lines)}"
ev = json.loads(lines[0])
assert sorted(ev.keys()) == ["action", "agent", "attempt", "reason", "toolClass", "type"], ev.keys()
assert ev["type"] == "ActionDenied" and ev["attempt"] == "sa8-attempt", ev
assert ev["action"] == "bash" and ev["toolClass"] == "ordinary", ev
PY
then
  ok "SA8c audit JSONL is the secret-free 6-key ActionDenied event for THIS attempt"
else
  bad "SA8c audit event shape wrong: $(cat "$WS8/.init-pro/audit.jsonl" 2>/dev/null | head -1)"
fi
probe "$POLICY_ALLOW" --probe nosuchtool
if [[ "$RC" == "5" ]]; then
  ok "SA8d unknown tool (incl. hallucinated names) -> exit 5"
else
  bad "SA8d unknown tool not exit 5 (rc=$RC)"
fi
printf 'not json' > "$WS8/.init-pro/policy-bad.json"
probe "$WS8/.init-pro/policy-bad.json" --probe read
if [[ "$RC" == "1" ]] && grep -q "fail-closed" "$TMP/sa8.err"; then
  ok "SA8e malformed policy file -> exit 1 (fail-closed, no dispatch)"
else
  bad "SA8e malformed policy not exit 1 (rc=$RC; $(head -c 200 "$TMP/sa8.err" | tr '\n' ' '))"
fi
probe "$POLICY_ALLOW" --probe-list
if [[ "$RC" == "0" ]] && grep -qx "bash" "$TMP/sa8.out" && grep -qx "read" "$TMP/sa8.out" \
   && ! grep -qx "task" "$TMP/sa8.out"; then
  ok "SA8f --probe-list advertises the ordinary surface only (task stays unadvertised)"
else
  bad "SA8f advertisement filter wrong: $(tr '\n' ' ' < "$TMP/sa8.out")"
fi

# --- SA9: the real Q63 provider path (hardened agent-runner, normal mode) ------
# The fake provider answers "echo:<prompt>"; the runner mirrors the final
# assistant text to <workspace>/.init-pro/reply.md (its stderr is not
# persisted by the sandbox). Provider lines: "<METHOD> <path> Authorization=<v>".
SBX9=',"sandbox":{"mode":"hardened","limits":{"cpuMillis":1000,"memoryBytes":1073741824,"pidsMax":128}}'
P9="$TMP/provider9.log"
CODE="$(post sa9-chat sbx-a5 "sa9 ping 9" "$SBX9" || echo 000)"
R9="$A5/agent-ws/sa9-chat/.init-pro/reply.md"
if poll sa9-chat 120 Succeeded Completed && grep -q "echo:" "$R9" 2>/dev/null \
   && grep -q "^POST /v1/chat/completions Authorization=Bearer secret-canary-sbx9$" "$P9" 2>/dev/null; then
  ok "SA9a real agent-runner in the sandbox: Succeeded/Completed, reply mirrored, provider saw POST /v1/chat/completions + broker credential"
else
  bad "SA9a brokered session failed (POST $CODE; $(grep -o '"reason":"[^"]*","message":"[^"]*"' "$TMP/obs-sa9-chat.json" 2>/dev/null | head -c 400); provider9: $(tail -2 "$P9" 2>/dev/null | tr '\n' '|'))"
fi
if grep -q "session sa9-chat-" "$TMP/obs-sa9-chat.json" 2>/dev/null; then
  ok "SA9f session id rode the runner stderr contract into the condition message"
else
  bad "SA9f no session id in the Completed message: $(grep -o '"message":"[^"]*"' "$TMP/obs-sa9-chat.json" 2>/dev/null | head -1)"
fi
no_leftovers SA9a "$A5" sa9-chat || true
CODE="$(post sa9-widen sbx-a5 sa9-widen ",\"policy\":{\"providerOperations\":[\"embeddings\"]}$SBX9" || echo 000)"
if poll sa9-widen 40 Failed PolicyViolation && grep -q "policies may only narrow" "$TMP/obs-sa9-widen.json"; then
  ok "SA9b providerOperations [embeddings] widens the operator ops -> Failed/PolicyViolation (policies may only narrow)"
else
  bad "SA9b widening not denied (POST $CODE)"
fi
P9_BEFORE="$(grep -c . "$P9" 2>/dev/null || true)"
CODE="$(post sa9-narrow sbx-a5 sa9-narrow ",\"policy\":{\"providerOperations\":[]}$SBX9" || echo 000)"
P9_AFTER="$(grep -c . "$P9" 2>/dev/null || true)"
if poll sa9-narrow 120 Failed RunnerFailed && grep -q "exit 7" "$TMP/obs-sa9-narrow.json" \
   && [[ "$P9_AFTER" == "$P9_BEFORE" ]]; then
  ok "SA9c providerOperations [] -> exit 7 (RunnerFailed) with NO provider request (client gate before any socket I/O)"
else
  bad "SA9c narrowing to [] did not fail closed before egress (POST $CODE; provider lines $P9_BEFORE -> $P9_AFTER)"
fi
no_leftovers SA9c "$A5" sa9-narrow || true
CODE="$(post sa9-raw sbx-a5 sa9-raw "$SBX9" || echo 000)"
SOCK9=""; for _ in $(seq 1 240); do
  SOCK9="$(ls "$A5"/run/agent-broker/sa9-raw-*.sock 2>/dev/null | head -1 || true)"
  [[ -S "$SOCK9" ]] && break; sleep 0.25
done
RAW9="$(python3 - "$SOCK9" <<'PY' 2>&1
import socket, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.settimeout(15)
s.connect(sys.argv[1]); s.sendall(b'{"op":"evil","payload":{"model":"x"}}'); s.shutdown(socket.SHUT_WR)
buf = b""
while True:
    chunk = s.recv(65536)
    if not chunk:
        break
    buf += chunk
print(buf.decode())
PY
)"
sleep 4   # the sa9-raw session itself is in flight (provider --delay 2)
if [[ "$RAW9" == '{"ok":false,"error":"operation not allowlisted: evil"}' ]] \
   && grep -q "^POST /v1/chat/completions Authorization=Bearer secret-canary-sbx9$" "$P9"; then
  ok "SA9d raw {"op":"evil"} on the live per-attempt socket -> not allowlisted; the real frame still carries the credential upstream"
else
  bad "SA9d raw deny wrong (socket '$SOCK9' reply '$RAW9')"
fi
if poll sa9-raw 120 Succeeded Completed; then
  ok "SA9g the concurrently running sa9-raw session still Completed"
else
  bad "SA9g sa9-raw never Completed (POST $CODE)"
fi
no_leftovers SA9d "$A5" sa9-raw || true
S9=0
grep -rq "canary" "$A5/agent-ws/sa9-chat" "$A5/agent-ws/sa9-raw" 2>/dev/null && { bad "SA9e canary leaked into a sa9 workspace"; S9=1; }
grep -rq "canary" "$A5/run/engine/" 2>/dev/null && { bad "SA9e canary leaked into an engine log"; S9=1; }
grep -q "canary" "$TMP/a5.log" 2>/dev/null && { bad "SA9e canary leaked into the a5 agent log"; S9=1; }
# Same channel as SA5, for the real runner: its stderr rides the condition
# message (SA9f), so the sa9 Agent status objects + server.log (checked here
# again because the SA9 sessions run AFTER the SA5 pass) must stay canary-free.
for n in sa9-chat sa9-widen sa9-narrow sa9-raw; do
  curl -s -o "$TMP/s9-$n.json" "$BASE$AGENTS/$n" 2>/dev/null || true
  grep -q "canary" "$TMP/s9-$n.json" 2>/dev/null && { bad "SA9e canary leaked into the $n Agent status object"; S9=1; }
done
grep -q "canary" "$TMP/server.log" 2>/dev/null && { bad "SA9e canary leaked into server.log"; S9=1; }
grep -q "env-canary-zz9" "$P9" 2>/dev/null && { bad "SA9e the host env key rode upstream"; S9=1; }
if ! grep -q "canary" "$P9" 2>/dev/null; then
  bad "SA9e the provider log lacks the broker credential (SA9a already failed upstream auth)"; S9=1
fi
if ! grep -q '"chat/completions"' "$A5/agent-ws/sa9-chat/.init-pro/policy.json" 2>/dev/null; then
  bad "SA9e policy.json does not carry the chat/completions provider operation"; S9=1
fi
[[ "$S9" == "0" ]] && ok "SA9e no canary in sa9 workspaces / engine dir / agent log / Agent status / server.log; credential only in the provider log (host env key never upstream); policy.json carries the op"

# --- SA9h: normal mode WITHOUT a broker fails closed (no direct fallback) ----------
# The hardened agent-runner is HARDENED-ONLY: with no INIT_PRO_AGENT_BROKER
# there is no direct ChatClient, no api_key/base_url read and no provider
# connection — exit 7 with a secret-free reason (Q63; the Q37 legacy direct
# path is the separate opencoder CLI). Host side: the REAL runner runs in
# normal mode with a workspace config naming the REACHABLE provider9 (+ a
# fake key) and OPENAI_API_KEY set — a legacy fallback would reach provider9
# and bump its log; it must not. In the sandbox: the same Agent shape on
# the broker-less node a6 -> Failed/RunnerFailed "exit 7".
WS9H="$TMP/sa9h-ws"; mkdir -p "$WS9H/.init-pro" "$TMP/sa9h-home" "$TMP/sa9h-xdg"
printf '%s' '{"tools":["ordinary"],"providerOperations":["chat/completions"],"binds":[],"limits":{"cpuMillis":1000,"memoryBytes":1073741824,"pidsMax":128},"uid":1000,"gid":1000}' > "$WS9H/.init-pro/policy.json"
printf '%s' "{\"model\":\"fake-direct/fake-model\",\"providers\":{\"fake-direct\":{\"base_url\":\"http://127.0.0.1:$PROV9_PORT/v1\",\"api_key\":\"sk-fake-sa9h-key\"}}}" > "$WS9H/opencoder.json"
P9H_BEFORE="$(grep -c . "$P9" 2>/dev/null || true)"
set +e
env "${CLEAN_AGENT_ENV[@]}" HOME="$TMP/sa9h-home" XDG_CONFIG_HOME="$TMP/sa9h-xdg" \
  OPENAI_API_KEY="sk-fake-sa9h-key" "$RUNNER" --workdir "$WS9H" \
  --policy "$WS9H/.init-pro/policy.json" --audit "$WS9H/.init-pro/audit.jsonl" \
  --attempt sa9h-attempt "sa9h no broker" >"$TMP/sa9h.out" 2>"$TMP/sa9h.err"
RC9H=$?
set -e
sleep 1
if [[ "$RC9H" == "7" ]] && grep -q "INIT_PRO_AGENT_BROKER" "$TMP/sa9h.err" && grep -q "fail-closed" "$TMP/sa9h.err" \
   && ! grep -rq "sk-fake-sa9h-key" "$TMP/sa9h.out" "$TMP/sa9h.err" "$P9" "$WS9H/.init-pro" 2>/dev/null \
   && [[ ! -e "$WS9H/.init-pro/reply.md" ]]; then
  ok "SA9h real agent-runner normal mode without INIT_PRO_AGENT_BROKER -> exit 7 with the secret-free fail-closed reason (fake key never read/leaked, no reply)"
else
  bad "SA9h host-side fail-closed broken (rc=$RC9H; $(head -c 300 "$TMP/sa9h.err" | tr '\n' ' '))"
fi
if [[ "$(grep -c . "$P9" 2>/dev/null || true)" == "$P9H_BEFORE" ]]; then
  ok "SA9h provider9 request count unchanged ($P9H_BEFORE) although a direct provider + key were reachable: no fallback egress"
else
  bad "SA9h provider9 saw a request from the broker-less runner ($P9H_BEFORE -> $(grep -c . "$P9" 2>/dev/null || true))"
fi
CODE="$(post sa9h-nobroker sbx-a6 sa9h-nobroker "$SBX9" || echo 000)"
if poll sa9h-nobroker 60 Failed RunnerFailed && grep -q "exit 7" "$TMP/obs-sa9h-nobroker.json" \
   && [[ "$(grep -c . "$P9" 2>/dev/null || true)" == "$P9H_BEFORE" ]] \
   && ! grep -rq "sk-fake-sa9h-key\|canary" "$A6/agent-ws/sa9h-nobroker" 2>/dev/null; then
  ok "SA9h in-sandbox: hardened Agent on the broker-less node (a6, real runner) -> Failed/RunnerFailed exit 7, no provider request, no credential in the workspace"
else
  bad "SA9h in-sandbox fail-closed broken (POST $CODE; $(grep -o '"reason":"[^"]*","message":"[^"]*"' "$TMP/obs-sa9h-nobroker.json" 2>/dev/null | head -c 300))"
fi
no_leftovers SA9h "$A6" sa9h-nobroker || true

# --- summary -------------------------------------------------------------------
echo; echo "sandbox e2e: $PASS passed, $FAIL failed"
if [[ "$FAIL" == "0" ]]; then echo "ALL sandbox e2e checks passed (SA1-SA9, T7.7/Q63)"; exit 0; fi
echo "sandbox e2e FAILED" >&2; exit 1
