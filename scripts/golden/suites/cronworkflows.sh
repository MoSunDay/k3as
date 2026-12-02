# Overflow valve for workloads.sh: the B4 CronWorkflow real tick (G64-G66),
# split out so neither real-workload shard exceeds the 400-line cap.
# Sourced by golden-conformance.sh; runs in the main script's shell
# (helpers: check_body/check_status/check_method/ok, counters PASS/FAIL,
# $BASE, $GOLDEN, $BIN; `set -euo pipefail` is already on).
# Owned by plan item: B4. Check-ID range reserved: G64-G66 (the block moved
# here VERBATIM from workloads.sh; behavior and IDs unchanged). Hard cap 400
# lines.
#
# ONE server+agent pair serves B1/B2/B4 (G25/G29 pattern). workloads.sh owns
# the pair: it boots it, runs G60-G62 and leaves it UP; golden-conformance.sh
# sources this shard right after, so the block below continues on the SAME
# pair ($WLBASE, $WLTMP, $WL_STEP_REF, the wl_pods reader) and then hands the
# pair back through `wl_pair_tail` — the G63 node-deletion following (LAST by
# the workloads.sh block order: the kubelet registers its Node exactly once)
# plus the shared teardown, both defined at the end of workloads.sh next to
# the G62 leg they depend on. When workloads.sh SKIPped (no vendor bundle, no
# cc, or a stale host cni0) WLTMP is unset and this shard returns at once:
# that SKIP line already names G60-G66.

[[ -n "${WLTMP:-}" ]] || return 0

# ---- B4 (G64-G66): CronWorkflow real tick. `* * * * *` avoids timezone
# edges (the engine is UTC/naive, cronworkflow.rs + cron_expr.rs) and the
# first tick fires eagerly (no anchor on disk yet). Forbid exercises the
# policy field; the child inherits spec.workflowSpec verbatim.
python3 - "$WLTMP/cwf.json" "$WL_STEP_REF" <<'PY'
import json,sys
spec={"schedule":"* * * * *","concurrencyPolicy":"Forbid",
 "workflowSpec":{"entrypoint":"main","templates":[{"name":"main","container":{"name":"main",
 "image":sys.argv[2],"command":["wfstep"],"args":["g64"]}}]}}
json.dump({"apiVersion":"argoproj.io/v1alpha1","kind":"CronWorkflow",
 "metadata":{"name":"g64-cwf","namespace":"default"},"spec":spec},open(sys.argv[1],"w"))
PY
WL_CWF_POST="$(curl -s -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: application/json' \
  --data-binary "@$WLTMP/cwf.json" "$WLBASE/apis/argoproj.io/v1alpha1/namespaces/default/cronworkflows")"
WL_WFS="$WLBASE/apis/argoproj.io/v1alpha1/namespaces/default/workflows"
# wl_children prints "<name> <phase>" for every Workflow in default/.
wl_children() {
  curl -s "$WL_WFS" | python3 -c '
import json,sys
try: items=json.load(sys.stdin).get("items",[])
except Exception: items=[]
for w in items:
  print(w.get("metadata",{}).get("name",""), w.get("status",{}).get("phase",""))' 2>/dev/null || true
}
# G64: the tick fires `<cwf>-<unix-seconds>` with the upstream child label
# workflows.argoproj.io/cron-workflow + a CronWorkflow ownerReference, and
# only a real fire advances status.lastScheduledTime (cronworkflow.rs fire).
WL_CHILD=""
for _ in $(seq 1 60); do
  WL_CHILD="$(wl_children | awk '$1 ~ /^g64-cwf-[0-9]+$/ {print $1; exit}')"
  [[ -n "$WL_CHILD" ]] && break
  sleep 0.5
done
WL64_META=""
if [[ -n "$WL_CHILD" ]]; then
  WL64_META="$(curl -s "$WL_WFS/$WL_CHILD" | python3 -c '
import json,sys
try: d=json.load(sys.stdin)
except Exception: d={}
m=d.get("metadata",{})
lbl=(m.get("labels") or {}).get("workflows.argoproj.io/cron-workflow","")
own=[o.get("kind") for o in m.get("ownerReferences",[])]
print("CHILD-OK" if lbl=="g64-cwf" and "CronWorkflow" in own else "CHILD-BAD")' 2>/dev/null || true)"
fi
WL64_ANCHOR="$(curl -s "$WLBASE/apis/argoproj.io/v1alpha1/namespaces/default/cronworkflows/g64-cwf" \
  | grep -c lastScheduledTime || true)"
if [[ "$WL_CWF_POST" == "201" && -n "$WL_CHILD" && "$WL64_META" == "CHILD-OK" && "$WL64_ANCHOR" -ge 1 ]]; then
  ok "G64  cronworkflow tick fired child $WL_CHILD (label + ownerRef + lastScheduledTime)  (T7.3 Scope C, real stack)"
  PASS=$((PASS+1))
else
  echo "FAIL G64  cronworkflow child (post=$WL_CWF_POST child='$WL_CHILD' meta=$WL64_META anchor=$WL64_ANCHOR)"
  FAIL=$((FAIL+1))
fi

# G65: the child executes to Succeeded on the agent (airgap wfstep step,
# restartPolicy Never -> the 0 exit is the verdict).
WL_PHASE=""
for _ in $(seq 1 180); do
  WL_PHASE="$(wl_children | awk -v c="$WL_CHILD" '$1==c {print $2; exit}')"
  [[ "$WL_PHASE" == "Succeeded" || "$WL_PHASE" == "Failed" || "$WL_PHASE" == "Error" ]] && break
  sleep 0.5
done
if [[ "$WL_PHASE" == "Succeeded" ]]; then
  ok "G65  cronworkflow child Workflow Succeeded on the agent/containerd pair  (T7.3 Scope C, real stack)"
  PASS=$((PASS+1))
else
  echo "FAIL G65  child workflow phase=$WL_PHASE (child='$WL_CHILD'; server: $WLSRV agent: $WLAG)"
  FAIL=$((FAIL+1))
fi

# G66: no stampede — with `* * * * *` the only further due points are the
# minute boundaries after the eager fire, so the child count may never
# exceed 1 + crossed boundaries (one child per tick, lastScheduledTime
# anchor). A child-per-reconcile bug blows past the bound immediately.
WL_STAMP=1
for _ in $(seq 1 24); do
  WL_STAMP_V="$(curl -s "$WL_WFS" | python3 -c '
import json,sys,time
try: items=json.load(sys.stdin).get("items",[])
except Exception: items=[]
fires=[int(w["metadata"]["name"].rsplit("-",1)[1]) for w in items
     if w.get("metadata",{}).get("name","").startswith("g64-cwf-")
     and w["metadata"]["name"].rsplit("-",1)[1].isdigit()]
now=int(time.time())
bound=(1 + sum(1 for b in range(min(fires)+1,now+1) if b%60==0)) if fires else 0
print("STAMP-OK" if len(fires)>=1 and len(fires)<=bound
    else "STAMP-BAD count=%d bound=%d" % (len(fires), bound))' 2>/dev/null || true)"
  [[ "$WL_STAMP_V" == "STAMP-OK" ]] || { WL_STAMP=0; break; }
  sleep 1
done
# The anchor must be one of the real fire seconds (it advances only on a
# fire); give the write-if-changed status a short bounded settle.
WL_KIDS="$(wl_children | awk '$1 ~ /^g64-cwf-[0-9]+$/ {print $1}')"
WL_ANCHOR=0
for _ in $(seq 1 12); do
  WL_ANCHOR="$(curl -s "$WLBASE/apis/argoproj.io/v1alpha1/namespaces/default/cronworkflows/g64-cwf" | python3 -c '
import json,sys,calendar,time
names=sys.argv[1:]
try: d=json.load(sys.stdin)
except Exception: d={}
ts=(d.get("status") or {}).get("lastScheduledTime") or ""
if not ts or not names:
  print(0); raise SystemExit
try:
  t=calendar.timegm(time.strptime(ts,"%Y-%m-%dT%H:%M:%SZ"))
  fires={int(n.rsplit("-",1)[1]) for n in names if n.rsplit("-",1)[1].isdigit()}
  print(1 if t in fires else 0)
except Exception:
  print(0)' $WL_KIDS 2>/dev/null || true)"
  [[ "$WL_ANCHOR" == "1" ]] && break
  sleep 0.5
done
if [[ "$WL_STAMP" -eq 1 && "$WL_ANCHOR" == "1" ]]; then
  ok "G66  no stampede: 1 child per due tick over the window + anchored lastScheduledTime  (T7.3 Scope C, real stack)"
  PASS=$((PASS+1))
else
  echo "FAIL G66  cronworkflow tick discipline ($WL_STAMP_V anchor-matches-fire=$WL_ANCHOR children: $(wl_children | tr '\n' ' '))"
  FAIL=$((FAIL+1))
fi
# Owner delete first: GC cascades the children, the kubelet tears their
# sandboxes down before the pair stops.
curl -s -o /dev/null -X DELETE "$WLBASE/apis/argoproj.io/v1alpha1/namespaces/default/cronworkflows/g64-cwf" || true
for _ in $(seq 1 60); do
  [[ -z "$(wl_children | awk '$1 ~ /^g64-cwf-/')" ]] && break
  sleep 0.5
done

# Hand the pair back (exactly once): G63 node deletion LAST + the teardown.
wl_pair_tail
