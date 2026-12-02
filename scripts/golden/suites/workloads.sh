# Real-workload behavior suite (B1 STS + B2 DS; the B4 CronWorkflow tick
# lives in the overflow shard cronworkflows.sh): real pods over ONE
# self-contained server+agent pair (G25/G29 pattern).
# Sourced by golden-conformance.sh; runs in the main script's shell
# (helpers: check_body/check_status/check_method/ok, $BASE, $GOLDEN, $BIN).
# Owned by plan item: B1+B2 (+B4 via cronworkflows.sh). Check-ID range
# reserved: G60-G66. Hard cap 400 lines.
#
#   G60  StatefulSet ordinals run as REAL containerd sandboxes on the agent
#        node; per-ordinal PVCs exist and stay Pending (Q22: never Bound).
#   G61  OrderedReady: ordinal 1 must not exist while ordinal 0 is not Ready
#        AND g61-sts-0 was observed Running+Ready=False (never-ready latch),
#        every observation read strictly checked (a READ-FAIL is never "no
#        pods") and a final pre-delete read gating the PASS.
#   G62  DaemonSet: exactly one real pod, pinned to the single ready Node.
#   G63  Node deletion: the DS pod bound to the gone Node is deleted, the Node
#        does not resurrect, no orphan DS pod stays.
#   G64  CronWorkflow tick fires a child Workflow `<cwf>-<unix>` with the
#        upstream child label + CronWorkflow ownerReference. (cronworkflows.sh)
#   G65  the child Workflow runs to Succeeded on the agent (airgap wfstep).
#        (cronworkflows.sh)
#   G66  no stampede: at most one child per due cron tick (minute boundary).
#        (cronworkflows.sh)
#
# ONE pair serves all of B1/B2/B4 (three G25-style pairs would triple the
# wall clock for no extra coverage). Order across the two shards: STS -> DS
# placement -> [cronworkflows.sh: CronWorkflow] -> node deletion LAST: the
# kubelet registers its Node exactly once (crates/kubelet/src/node.rs
# `ensure_node` runs before the heartbeat loop, which only GETs) so a deleted
# Node never comes back and nothing created after G63 could run. THIS shard
# owns the pair: it boots it, runs G60-G62 and leaves it UP; cronworkflows.sh
# (sourced right after) runs G64-G66 on the same pair and hands it back
# through `wl_pair_tail` (G63 + the shared teardown, defined at the end of
# this file). Suite-local vars only (WL_*); SRV2 and AGENT_PID are handed
# back cleared, exactly like G25/G29. Vendor+cc detection and the SKIP-not-fail
# gates mirror G25 verbatim (Q25).

WL_VENDOR_BIN=""
if [[ -n "${INIT_PRO_VENDOR_BIN:-}" && -f "$INIT_PRO_VENDOR_BIN/containerd" ]]; then
  WL_VENDOR_BIN="$INIT_PRO_VENDOR_BIN"
else
  for c in "$(dirname "$BIN")/../../vendor/bin" "$(dirname "$BIN")/../vendor/bin" "$PWD/vendor/bin" "$ROOT/vendor/bin"; do
    if [[ -f "$c/containerd" ]]; then WL_VENDOR_BIN="$c"; break; fi
  done
fi

if [[ -z "$WL_VENDOR_BIN" ]]; then
  echo "SKIP G60-G66 real-workload behavior (no vendored containerd; build with INIT_PRO_VENDOR=1)"
elif ! command -v cc >/dev/null 2>&1; then
  echo "SKIP G60-G66 real-workload behavior (no cc for the airgap images, Q27)"
elif [[ "${CNI0_STALE:-0}" -eq 1 ]]; then
  # S40c coexistence policy (nodes.sh): real sandboxes cannot pass CNI setup
  # behind a foreign cni0 — one actionable SKIP, not a battery of false FAILs.
  echo "SKIP G60-G66 real-workload behavior (host cni0 holds ${CNI0_IP:-?} — stale CNI state from another cluster; ip link delete cni0 to recover)"
else
  WLTMP="$(mktemp -d)"; WLSRV="$(mktemp)"; WLAG="$(mktemp)"
  WL_PORT="$(pick_port)"
  "$BIN" server --data-dir "$WLTMP/srv" --bind-address 127.0.0.1 --https-listen-port "$WL_PORT" >"$WLSRV" 2>&1 &
  SRV2=$!
  for _ in $(seq 1 60); do grep -q "discovery listening" "$WLSRV" && break; sleep 0.1; done
  WLBASE="http://127.0.0.1:${WL_PORT}"
  WL_NODE="wl-node"
  WL_PAUSE_REF="init-pro.local/pause:0.1"
  WL_STEP_REF="init-pro.local/wfstep:0.1"
  "$SCRIPT_DIR/build-pause-image.sh" "$WLTMP/pause.tar" "$WL_PAUSE_REF" >/dev/null 2>&1 || true
  "$SCRIPT_DIR/build-workflow-image.sh" "$WLTMP/wfstep.tar" "$WL_STEP_REF" >/dev/null 2>&1 || true
  INIT_PRO_SANDBOX_IMAGE="$WL_PAUSE_REF" "$BIN" agent --data-dir "$WLTMP/ag" --token dev --disable-agent-exec \
      --server "$WLBASE" --node-name "$WL_NODE" >"$WLAG" 2>&1 &
  AGENT_PID=$!
  for _ in $(seq 1 300); do grep -q "containerd healthy" "$WLAG" && break; sleep 0.1; done
  INIT_PRO_DATA_DIR="$WLTMP/ag" "$BIN" ctr -n k8s.io images import "$WLTMP/pause.tar" >/dev/null 2>&1 || true
  INIT_PRO_DATA_DIR="$WLTMP/ag" "$BIN" ctr -n k8s.io images import "$WLTMP/wfstep.tar" >/dev/null 2>&1 || true
  WL_PODS="$WLBASE/api/v1/namespaces/default/pods"

  # Suite-local readers. wl_pods prints "<name> <phase> <Ready|-> <node>" per
  # pod whose name starts with $1; wl_sandboxes counts READY CRI sandboxes by
  # the same prefix (the real-containerd leg of G60/G62).
  # A FAILED pod-list read (curl error, HTTP >= 400, non-JSON body) prints the
  # single line "READ-FAIL <why>" instead of an empty list: empty output now
  # means a VALID empty JSON list, so no case can mistake an API outage for
  # "no pods" (G61). The function always exits 0 — the harness runs under
  # `set -e`, a non-zero status would abort the run; failure is signalled by
  # the sentinel line alone.
  wl_pods() {
    local body rc out
    body="$(curl -s -f --max-time 10 "$WL_PODS" 2>/dev/null)" || rc=$?
    if [[ -n "${rc:-}" ]]; then echo "READ-FAIL curl=$rc"; return 0; fi
    out="$(printf '%s' "$body" | python3 -c '
import json,sys
prefix=sys.argv[1]
try:
    items=json.load(sys.stdin).get("items",[])
except Exception:
    sys.exit(3)
if not isinstance(items,list):
    sys.exit(3)
for p in items:
    m=p.get("metadata",{})
    n=m.get("name","")
    if not n.startswith(prefix): continue
    s=p.get("status") or {}
    c={x.get("type"):x.get("status") for x in s.get("conditions",[])}
    print(n, s.get("phase",""), c.get("Ready","-"), p.get("spec",{}).get("nodeName","-"))
' "$1" 2>/dev/null)" || { echo "READ-FAIL json"; return 0; }
    [[ -n "$out" ]] && printf '%s\n' "$out"
    return 0
  }
  wl_sandboxes() {
    INIT_PRO_DATA_DIR="$WLTMP/ag" "$BIN" crictl pods -o json 2>/dev/null | python3 -c '
import json,sys
prefix=sys.argv[1]
try: items=json.load(sys.stdin).get("items",[])
except Exception: items=[]
print(sum(1 for i in items
          if i.get("metadata",{}).get("name","").startswith(prefix)
          and i.get("state") == "SANDBOX_READY"))' "$1" 2>/dev/null || echo 0
  }

  # ---- B1 (G60): StatefulSet, 2 replicas, per-ordinal claims ----
  cat > "$WLTMP/sts.json" <<EOF
{"apiVersion":"apps/v1","kind":"StatefulSet","metadata":{"name":"g60-sts","namespace":"default"},
 "spec":{"replicas":2,"serviceName":"g60-sts","selector":{"matchLabels":{"app":"g60-sts"}},
  "template":{"metadata":{"labels":{"app":"g60-sts"}},
   "spec":{"containers":[{"name":"pause","image":"$WL_PAUSE_REF"}]}},
  "volumeClaimTemplates":[{"metadata":{"name":"data"},
   "spec":{"accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":"1Mi"}}}}]}}
EOF
  WL_STS_POST="$(curl -s -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: application/json' \
    --data-binary "@$WLTMP/sts.json" "$WLBASE/apis/apps/v1/namespaces/default/statefulsets")"
  WL_STS_READY=0
  for _ in $(seq 1 180); do
    ST="$(wl_pods g60-sts-)"
    if grep -q '^g60-sts-0 Running True ' <<<"$ST" && grep -q '^g60-sts-1 Running True ' <<<"$ST"; then
      WL_STS_READY=1; break
    fi
    sleep 0.5
  done
  WL_ON_NODE="$(grep -c "wl-node$" <<<"$(wl_pods g60-sts-)" || true)"
  WL_SBX="$(wl_sandboxes g60-sts-)"
  WL_PVC="$(curl -s "$WLBASE/api/v1/namespaces/default/persistentvolumeclaims" | python3 -c '
import json,sys
try: items=json.load(sys.stdin).get("items",[])
except Exception: items=[]
ph={i["metadata"]["name"]:(i.get("status") or {}).get("phase") for i in items
    if i["metadata"]["name"].startswith("data-g60-sts-")}
need={"data-g60-sts-0","data-g60-sts-1"}
good = need <= set(ph) and all(v in (None,"Pending") for v in ph.values())
print("PVC-OK" if good else "PVC-BAD %s" % sorted(ph.items()))' 2>/dev/null || true)"
  if [[ "$WL_STS_POST" == "201" && "$WL_STS_READY" -eq 1 && "$WL_ON_NODE" -eq 2 \
        && "$WL_SBX" -ge 2 && "$WL_PVC" == "PVC-OK" ]]; then
    ok "G60  statefulset ordinals Running+Ready as real sandboxes; per-ordinal PVCs stay Pending  (T3.1b/Q22, real stack)"
    PASS=$((PASS+1))
  else
    echo "FAIL G60  statefulset on the real stack (post=$WL_STS_POST ready=$WL_STS_READY on-node=$WL_ON_NODE sandboxes=$WL_SBX $WL_PVC; server: $WLSRV agent: $WLAG)"
    wl_pods g60-sts- >&2 || true
    FAIL=$((FAIL+1))
  fi

  # ---- B1 (G61): OrderedReady must not create ordinal 1 while ordinal 0 is
  # not Ready. The gate is an EXPLICIT never-ready readinessProbe, not
  # crash-loop timing: g61-sts-0 runs the long-running WL_PAUSE_REF container
  # (a bare `for(;;) pause();` static binary that serves nothing) with
  # httpGet /healthz:8080, periodSeconds 1, failureThreshold 1,
  # initialDelaySeconds 0. Every probe is a connection failure, so the
  # container stays Ready=False forever (kubelet/src/probes.rs + status.rs)
  # and controllers/statefulset.rs `pod_gate_ready` never opens ordinal 1.
  # The retired wfstep --fail probe was NOT deterministic: the container can
  # be observed Running+Ready before it exits, so a breach looked like a race.
  # No SKIP path: the ordinal-1 absence assertion below is strict either way.
  # Object existence is NOT liveness evidence: a Pending g61-sts-0 with no
  # sandbox also withholds ordinal 1, so PASS latches >=1 wl_pods `g61-sts-0
  # Running False ` observation (a REAL sandbox in the never-ready gate).
  # Read discipline: every observation read is STRICT — wl_pods answers a
  # failed read (curl/HTTP/JSON) with a READ-FAIL line, never an empty list —
  # so any read failure before OR after the latch makes the verdict
  # INCONCLUSIVE, and the PASS also needs a FINAL successful read taken after
  # the bounded 20s window and before the delete (g61-sts-0 Running False, no
  # g61-sts-1): an ordinal 1 that appears after the loop's last read can no
  # longer slip through. The OK wording is a bounded-window claim, not a
  # mathematical "forever".
  cat > "$WLTMP/sts61.json" <<EOF
{"apiVersion":"apps/v1","kind":"StatefulSet","metadata":{"name":"g61-sts","namespace":"default"},
 "spec":{"replicas":2,"serviceName":"g61-sts","selector":{"matchLabels":{"app":"g61-sts"}},
  "template":{"metadata":{"labels":{"app":"g61-sts"}},
   "spec":{"containers":[{"name":"c","image":"$WL_PAUSE_REF",
     "readinessProbe":{"httpGet":{"path":"/healthz","port":8080},"initialDelaySeconds":0,"periodSeconds":1,"failureThreshold":1}}]}}}}
EOF
  WL61_POST="$(curl -s --max-time 10 -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: application/json' \
    --data-binary "@$WLTMP/sts61.json" "$WLBASE/apis/apps/v1/namespaces/default/statefulsets" || true)"
  WL61_ORD0=0; WL61_NEVER_READY=0; WL61_BREACH=0; WL61_READFAIL=0
  for _ in $(seq 1 40); do
    ST61="$(wl_pods g61-sts-)"
    grep -q '^READ-FAIL' <<<"$ST61" && WL61_READFAIL=1
    grep -q '^g61-sts-0 ' <<<"$ST61" && WL61_ORD0=1
    grep -q '^g61-sts-0 Running False ' <<<"$ST61" && WL61_NEVER_READY=1
    if grep -q '^g61-sts-1 ' <<<"$ST61"; then WL61_BREACH=1; break; fi
    sleep 0.5
  done
  WL61_NOTREADY="$(curl -s --max-time 10 "$WLBASE/apis/apps/v1/namespaces/default/statefulsets/g61-sts" \
    | python3 -c 'import json,sys
try: print((json.load(sys.stdin).get("status") or {}).get("readyReplicas",0))
except Exception: print("?")' 2>/dev/null || echo '?')"
  # Any non-numeric answer (curl/HTTP/JSON failure) is a read failure too.
  [[ "$WL61_NOTREADY" =~ ^[0-9]+$ ]] || WL61_READFAIL=1
  # The FINAL observation is a PASS gate, not a diagnostic: taken after the
  # window and BEFORE the delete, it is the last chance to catch an ordinal 1
  # that appeared after the loop's final read.
  WL61_STATE="$(wl_pods g61-sts-)"
  WL61_FINAL_OK=0
  if ! grep -q '^READ-FAIL' <<<"$WL61_STATE" \
     && grep -q '^g61-sts-0 Running False ' <<<"$WL61_STATE" \
     && ! grep -q '^g61-sts-1 ' <<<"$WL61_STATE"; then
    WL61_FINAL_OK=1
  fi
  curl -s --max-time 10 -o /dev/null -X DELETE "$WLBASE/apis/apps/v1/namespaces/default/statefulsets/g61-sts" || true
  for _ in $(seq 1 60); do
    [[ -z "$(wl_pods g61-sts-)" ]] && break
    sleep 0.5
  done
  if [[ "$WL61_POST" == "201" && "$WL61_ORD0" -eq 1 && "$WL61_NEVER_READY" -eq 1 && "$WL61_BREACH" -eq 0 \
        && "$WL61_READFAIL" -eq 0 && "$WL61_FINAL_OK" -eq 1 ]]; then
    ok "G61  orderedready: ordinal 1 withheld across the 20s never-ready window + the final pre-delete read (g61-sts-0 Running Ready=False, no g61-sts-1)  (T3.1b, real stack)"
    PASS=$((PASS+1))
  else
    if [[ "$WL61_BREACH" -eq 1 ]]; then
      echo "FAIL G61  orderedready breached: g61-sts-1 exists while g61-sts-0 is not Ready (post=$WL61_POST ord0=$WL61_ORD0 never_ready=$WL61_NEVER_READY sts.readyReplicas=$WL61_NOTREADY)"
    elif [[ "$WL61_READFAIL" -eq 1 ]]; then
      echo "FAIL G61  orderedready inconclusive: an observation read FAILED (READ-FAIL is never 'no pods'; post=$WL61_POST ord0=$WL61_ORD0 never_ready=$WL61_NEVER_READY final_ok=$WL61_FINAL_OK sts.readyReplicas=$WL61_NOTREADY)"
    elif [[ "$WL61_FINAL_OK" -ne 1 ]]; then
      echo "FAIL G61  orderedready inconclusive: the final pre-delete read did not show g61-sts-0 Running Ready=False with no g61-sts-1 (post=$WL61_POST ord0=$WL61_ORD0 never_ready=$WL61_NEVER_READY sts.readyReplicas=$WL61_NOTREADY)"
    else
      echo "FAIL G61  orderedready inconclusive: POST/ord0/never-ready latch unmet (post=$WL61_POST ord0=$WL61_ORD0 breach=$WL61_BREACH never_ready=$WL61_NEVER_READY sts.readyReplicas=$WL61_NOTREADY)"
    fi
    echo "     observed pods (final read): $WL61_STATE"
    echo "     server log: $WLSRV"
    echo "     agent log: $WLAG"
    echo "     hint: g61-sts-0 must stay Ready=False (never-ready readinessProbe on pause); ordinal 1 appearing means the OrderedReady gate regressed; READ-FAIL means the apiserver read itself failed."
    FAIL=$((FAIL+1))
  fi

  # ---- B2 (G62): DaemonSet, one real pod pinned to the single ready Node.
  # No nodeSelector: an absent/empty constraint matches every node
  # (controllers/daemonset.rs `node_matches`), so the DS must place exactly
  # one pod on wl-node (the pair has exactly one Node) as a REAL sandbox.
  cat > "$WLTMP/ds.json" <<EOF
{"apiVersion":"apps/v1","kind":"DaemonSet","metadata":{"name":"g62-ds","namespace":"default"},
 "spec":{"selector":{"matchLabels":{"app":"g62-ds"}},
  "template":{"metadata":{"labels":{"app":"g62-ds"}},
   "spec":{"containers":[{"name":"pause","image":"$WL_PAUSE_REF"}]}}}}
EOF
  WL_DS_POST="$(curl -s -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: application/json' \
    --data-binary "@$WLTMP/ds.json" "$WLBASE/apis/apps/v1/namespaces/default/daemonsets")"
  WL_NODES="$(curl -s "$WLBASE/api/v1/nodes" | python3 -c '
import json,sys
try: items=json.load(sys.stdin).get("items",[])
except Exception: items=[]
print(" ".join(sorted(i["metadata"]["name"] for i in items)))' 2>/dev/null || true)"
  WL_DS_OK=0
  for _ in $(seq 1 90); do
    SD="$(wl_pods g62-ds-)"
    if [[ "$(grep -c "^g62-ds-.* $WL_NODE$" <<<"$SD" || true)" -eq 1 ]] \
       && [[ "$(wc -l <<<"$SD")" -eq 1 ]] \
       && grep -q "^g62-ds-.* Running True $WL_NODE$" <<<"$SD" \
       && [[ "$(wl_sandboxes g62-ds-)" -eq 1 ]] \
       && curl -s "$WLBASE/apis/apps/v1/namespaces/default/daemonsets/g62-ds" \
            | grep -q '"desiredNumberScheduled":1'; then
      WL_DS_OK=1; break
    fi
    sleep 0.5
  done
  if [[ "$WL_DS_POST" == "201" && "$WL_NODES" == "$WL_NODE" && "$WL_DS_OK" -eq 1 ]]; then
    ok "G62  daemonset: exactly 1 real pod pinned to the only ready node ($WL_NODE)  (T3.1b, real stack)"
    PASS=$((PASS+1))
  else
    echo "FAIL G62  daemonset placement (post=$WL_DS_POST nodes='$WL_NODES' ok=$WL_DS_OK pods: $(wl_pods g62-ds-))"
    FAIL=$((FAIL+1))
  fi

  # ---- B4 (G64-G66): the CronWorkflow real tick runs in cronworkflows.sh
  # (the 400-line overflow shard, sourced right after this one while the
  # pair is still UP) and hands the pair back through `wl_pair_tail` below.

  # The tail cronworkflows.sh hands the pair back to, exactly once: the B2
  # G63 node-deletion following — LAST by the block order — plus the shared
  # teardown, kept next to the G62 leg they depend on ($WL_DS_OK). An early
  # exit before it runs is covered by golden-conformance.sh's cleanup
  # (WLTMP shim/mount sweep).
  wl_pair_tail() {
    # ---- B2 (G63): node-deletion following — LAST (see the block comment):
    # delete the Node object and require the controller + kubelet truth: the DS
    # pod bound to the gone Node is deleted (daemonset.rs placement_victims:
    # pods on non-matching nodes are victims — this IS the node-lifecycle
    # reaction), the Node does NOT resurrect (kubelet/src/node.rs registers
    # once; the heartbeat only GETs), and no orphan DS pod appears.
    WL_NODE_DEL="$(curl -s -o /dev/null -w '%{http_code}' -X DELETE "$WLBASE/api/v1/nodes/$WL_NODE")"
    WL63_GONE=0; WL63_ORPHAN=""; WL63_CODE=""; DS63="?"
    for _ in $(seq 1 40); do
      WL63_CODE="$(curl -s -o /dev/null -w '%{http_code}' "$WLBASE/api/v1/nodes/$WL_NODE" || true)"
      SD63="$(wl_pods g62-ds-)"
      DS63="$(curl -s "$WLBASE/apis/apps/v1/namespaces/default/daemonsets/g62-ds" | python3 -c '
import json,sys
try: print((json.load(sys.stdin).get("status") or {}).get("desiredNumberScheduled","?"))
except Exception: print("?")' 2>/dev/null || true)"
      if [[ "$WL63_CODE" == "404" && -z "$SD63" && "$DS63" == "0" ]]; then
        WL63_GONE=1; break
      fi
      [[ -n "$SD63" ]] && WL63_ORPHAN="$SD63"
      sleep 0.5
    done
    if [[ "$WL_NODE_DEL" == "200" && "$WL63_GONE" -eq 1 && "$WL_DS_OK" -eq 1 ]]; then
      ok "G63  node delete: DS pod on the gone node deleted, node stays gone, no orphan  (T3.1b, real stack)"
      PASS=$((PASS+1))
    elif [[ "$WL_DS_OK" -ne 1 ]]; then
      echo "FAIL G63  node-deletion following skipped: the G62 leg never observed the DS pod on $WL_NODE, so this verdict would be vacuous (del=$WL_NODE_DEL node404=$WL63_CODE orphan-desired=$DS63)"
      FAIL=$((FAIL+1))
    else
      echo "FAIL G63  node-deletion following (del=$WL_NODE_DEL node404=$WL63_CODE orphan-desired=$DS63 pods='$WL63_ORPHAN')"
      FAIL=$((FAIL+1))
    fi

    # Teardown mirroring G25/G29: owners already deleted (g61 above, g64 in
    # cronworkflows.sh, g60 here) so GC cascades the pods and the kubelet
    # tears every sandbox down BEFORE the agent stops containerd — no mounts
    # pinned under the data-dir.
    curl -s -o /dev/null -X DELETE "$WLBASE/apis/apps/v1/namespaces/default/statefulsets/g60-sts" || true
    for _ in $(seq 1 120); do
      CNT="$(wl_sandboxes "")"
      [[ "$CNT" == "0" ]] && break
      sleep 0.5
    done
    kill "$SRV2" 2>/dev/null || true; wait "$SRV2" 2>/dev/null || true; SRV2=""
    kill -TERM "$AGENT_PID" 2>/dev/null || true; wait "$AGENT_PID" 2>/dev/null || true; AGENT_PID=""
    assert_no_run_shims "$WLTMP" || FAIL=$((FAIL+1))
    rm -rf "$WLTMP" "$WLSRV" "$WLAG" 2>/dev/null || true
  }
fi
