# Golden Conformance Baseline (T0.6)

An immutable set of k3s/k8s wire-level behaviors that every later TODO must
keep green: this is the **Q59 supported-subset gate** (T0.6 — a supported
API stays upstream wire-compatible; Q2's full-conformance goal is historical
and no 100% claim is made). The harness `scripts/golden-conformance.sh`
boots a real `init-pro server` and diffs its responses against these
fixtures; the 15 per-layer suites (`storage.sh`, `controllers.sh`,
`scheduler.sh`, `nodes.sh`, `networking.sh`, `argoproj.sh`, `resources.sh`,
`workloads.sh`, `cronworkflows.sh`, `realtraffic.sh`, `nscascade.sh`,
`negative.sh`, `phase3.sh`, `sandbox.sh`, `auth.sh` — that list is the
complete set, in harness source order) live in `scripts/golden/suites/` and
are ALL sourced by the harness; G01-G05 are asserted by the harness itself.
`cronworkflows.sh` (G64-G66) is the 400-line overflow shard of `workloads.sh`
(G60-G63): the harness sources it right after `workloads.sh` on the SAME
real server+agent pair, so it SKIPs with `workloads.sh` (one SKIP line naming
G60-G66).

## Volatility

The only non-deterministic field is `APIVersions.serverAddress` (the bind
`host:port`); the harness normalizes it to the token `@@PORT@@` before diffing.
Everything else is byte-stable (sorted maps/sets, fixed verb lists, no
timestamps/uids/resourceVersions in discovery payloads).

## Cases

Current inventory: **89 distinct G ids** — the 5 harness-level checks G01-G05
(asserted by `scripts/golden-conformance.sh` itself) plus 84 case ids in the
15 shard scripts under `scripts/golden/suites/` (the numbering has gaps;
retired ids are never reused). A full run prints **97 OK assertion lines when
the best-effort g24 registry pull SKIPs, 98 when that pull runs and passes**
(the pull leg prints a second `OK G24` line under the SAME G24 id — it is
not a case id; the id count stays 89 either way) — multi-leg cases such as
G24/G25/G26/G30 emit one verdict per leg, so assertion lines are NOT case
ids. The authoritative id list is `e2e/cases.d/*.toml`
(the `runner = "golden"` suites + the `golden-conformance` gate suite),
machine-checked by `scripts/e2e-coverage.sh` (all-gates gate 9) against the
shards on disk and, with `--logs`, against the run's OK/SKIP tokens —
scope: only `battery` and `golden` rows are log-checked (each battery suite
against its own `e2e-<script>.sh.log`; all 15 golden shards union-checked
against the ONE gate-7 `*golden-conformance.log`); `gate`/`ci`/`manual`/
`tool` rows — including the `golden-conformance` gate row that carries
G01-G05 — are NOT log-checked, and `cases = []` suites are not counted; the
table below is a representative subset, not the inventory. (Registry-wide
there are 96 G-prefixed ids: these 89 golden ids plus the seven SINGLE-DIGIT
`G1`-`G7` case ids of the `agent-exec-e2e` battery suite, which are NOT
golden cases — the golden inventory is 89, never 96.) **Current evidence
status (review-fix r2, 2026-12-01c): PENDING.** The r2 round changed the
tree (pipeline finalizer + SSA subresource identity + doc lock-step), so
every all-gates / soak record below is OLD-CODE-FACE history: the r2
all-gates run and a new clean 10800 s soak on the r2 binary have NOT been
run yet — no r2 PASS is claimed here; the parent agent registers them.
Latest evidence-grade run (HISTORY, r1 code face; 2026-12-01 06:55:35 ->
07:19:58 +08, rc=0, all-gates
review-closeout r1 on the then-UNCOMMITTED working tree; lo+dummy0
isolated netns, `/tmp/all-gates-review-closeout-r1.log`, gate dir
`/tmp/init-pro-all-gates.uBfFFd/`, `07-golden-conformance.log`, gate 7 wall
245 s): **97 OK / 0 FAIL** with the strict-read `OK G61` line and the same
single best-effort `SKIP g24 sandbox smoke (registry unreachable)` line
(details in the G61 paragraph below); the host monitor logged
`external_heavy_io=none` in all 49 windows; the same binary (`ec9cd211…`)
later passed the standalone clean 10800 s soak (review-closeout soak r1,
that r1 code face's soak PASS -- see the Executed paragraph below and
the soak section of `e2e/README.md`). Previous evidence-grade run
(2026-11-30 22:52 -> 23:16, all-gates on the review-fixes working tree — the
first run of the strict-read G61 below; lo+dummy0 isolated netns,
`/tmp/all-gates-review-fixes-final-20261130.log`, gate dir
`/tmp/init-pro-all-gates.SYUHyp/`): **97 OK / 0 FAIL** with the same
strict-read `OK G61` line and the same single best-effort `SKIP g24` line —
HISTORY since the 2026-12-01 run (details in the G61 paragraph below).
Earlier evidence-grade run (2026-11-29 19:18, all-gates R1/G61 final on the
first-latch working tree; lo+dummy0 isolated netns,
`/tmp/all-gates-r1-g61-final-20261129.log`): **97 OK / 0 FAIL** with `OK
G61` under the never-ready latch — HISTORY only now: its G61 OK line carries
the pre-strict-read wording and semantics (details in the G61 paragraph
below). Earlier
evidence-grade run (2026-11-28, all-gates v4 inside a fresh net/mount/pid
namespace): **97 OK / 0 FAIL**, one best-effort `SKIP g24 sandbox smoke
(registry unreachable)` (G24 itself OK; the smoke check is not a registered
case). SKIP policy (Q25): a missing build prerequisite (vendored containerd
bundle, `cc`) SKIPs the whole case rather than failing it — a
build-configuration state is not a conformance break. On a host whose `cni0`
belongs to a live cluster (coexistence posture) the CNI-dependent cases SKIP
for the same reason; a green run made of SKIPs is not conformance evidence.

Post-review re-run (2026-11-29, all-gates v6 on the review-fixed working
tree — fixed w.r.t. the 2026-11-28 batch, but BEFORE the R1/G61 round
below; lo+dummy0 isolated netns, `/tmp/all-gates-post-review-final-v6.log`):
again **97 OK / 0 FAIL** with the same single best-effort `SKIP g24 sandbox
smoke` line. The only shard changes in that batch are teardown hygiene —
`scheduler.sh` G23 extender stub and `nodes.sh` G30 follow client are now
stopped with a bounded `SIGKILL` + `wait` (a child that inherited SIGTERM
ignored could hang the `wait` forever), and G26/G30 wait up to 120 x 0.5 s
for CRI sandbox convergence after the API pod-gone loop (a wait, not a
second gate; the existing drain and `assert_no_run_shims` stay
authoritative). **No assertion or timeout was loosened**; the fixtures and
the 89-id inventory are unchanged. (all-gates v4, 2026-11-28, predates the
review fixes.)

**G61 never-ready latch (2026-11-29, R1/G61 round) + strict-read hardening
(2026-11-30 review-fixes round) — the CURRENT semantics (the shard is unchanged
by review-fix r2), verified in the 2026-11-30 all-gates run and again in the
2026-12-01 review-closeout r1 run (old-code-face history; r2 all-gates PENDING):**
`workloads.sh` G61 (OrderedReady: ordinal 1 withheld while ordinal 0 is
not Ready) could pass vacuously — the old PASS condition `POST 201 && ord0
exists && no g61-sts-1` is also met by a **Pending `g61-sts-0` with no
sandbox**, since object existence is not liveness evidence and Pending
withholds ordinal 1 just the same. The `WL61_NEVER_READY` latch
(2026-11-29) made PASS additionally require at least one observation of
the wl_pods line `g61-sts-0 Running False ` (a real sandbox inside the
never-ready readinessProbe gate) inside the unchanged 20 s window (40 x
0.5 s). The 2026-11-30 hardening closes the reads the first latch still
trusted; PASS is now ALL of:
- **Whole-window latch, no breach**: all 40 reads of the 20 s window run;
  `g61-sts-0 Running False ` must have been observed (`WL61_NEVER_READY`,
  latched) and a `g61-sts-1 ` line in ANY read sets `WL61_BREACH` (loop
  breaks) -> FAIL `breached`.
- **Strict reads**: `wl_pods` answers a failed read (curl error, HTTP >=
  400, non-JSON body) with a single `READ-FAIL <why>` sentinel line, never
  an empty list, so an apiserver outage can no longer pass as "no pods".
  Any READ-FAIL in the window, or a non-numeric `status.readyReplicas`
  answer on the post-window StatefulSet status read (the field stays
  empty -> 0), sets `WL61_READFAIL` -> FAIL `inconclusive`: a failed last
  read is a FAIL, never evidence of absence.
- **Final pre-delete read is a PASS gate (`WL61_FINAL_OK`)**: one more
  read AFTER the window and BEFORE the DELETE must succeed and show
  `g61-sts-0 Running False ` with no `g61-sts-1 ` — an ordinal 1 that
  appeared after the loop's last read can no longer slip through.
Otherwise the case FAILs (`breached` / `inconclusive` / final-read /
latch-unmet, each echoing the observed values incl. `sts.readyReplicas`,
the final pod list and the server/agent log paths). POST, the status GET
and the DELETE all carry `--max-time 10`, and the POST is `|| true` so a
timeout reaches the diagnostic branch instead of skipping cleanup. No
SKIP path. **The 20 s window, the ordinal-1 breach assertion and the case
id are unchanged**; the OK wording is a bounded-window claim, not a
mathematical "forever".
Executed (HISTORY — r1 code face; not current-binary evidence since review-fix
r2 changed the tree; the r2 all-gates run is PENDING): the 2026-12-01 all-gates
review-closeout r1 run (06:55:35 -> 07:19:58, rc=0,
`/tmp/all-gates-review-closeout-r1.log`, gate dir `/tmp/init-pro-all-gates.uBfFFd/`,
`07-golden-conformance.log`, gate 7 wall 245 s) printed **97 OK / 0 FAIL** incl.
the strict-read line `OK G61
orderedready: ordinal 1 withheld across the 20s never-ready window + the
final pre-delete read (g61-sts-0 Running Ready=False, no g61-sts-1) (T3.1b,
real stack)` — printed only when every read in the window succeeded, the
latch held with no breach and the final pre-delete read passed — plus the
same single best-effort `SKIP g24 sandbox smoke (registry unreachable)`.
Host clean during that window: the separate env monitor logged
`external_heavy_io=none` in all 49 windows (its only process entries are
the run's own gate 2/3 `cargo`/`rustc`, cwd `/root/k3as`); host `cni0`
(10.244.0.1/24) and the route table are byte-identical before/after and
the iptables-save snapshots differ only in their `Generated/Completed ...
on` timestamp comment lines. Still correctness evidence, not a
timing/performance proof. **Soak companion of that r1 code face (HISTORY —
old-code-face evidence; the review-fix r2 binary needs its OWN soak, PENDING)**:
the standalone clean 10800 s soak launched on this run's binary
(`ec9cd211…`, byte-identical before AND after the soak) PASSED 7/7 --
log `/tmp/soak-review-closeout-clean-10800-r1.log`, `.rc` = 0, `SOAK
start 2026-12-01T07:56:46+08:00` -> `SOAK end rc=0 2026-12-01T10:56:46+08:00`,
`PASS soak-e2e (7 checks, 10800s)` (`SOAK_SECONDS=10800`,
`SOAK_ITER_SLEEP=1`, `SOAK_WATCH=1`, 30 s samples, default allocator,
`MALLOC_ARENA_MAX` unset, `script=da0da2a`); SK3 RSS 49M first / 136M peak /
115M last under the 209M bound over 359 samples, SK2 8516 iterations ERRS=0
(568 bumps, 10 Build children, last = observed b8506), SK6 exit 0 in 0 s,
359 monitor windows all `external_heavy_io=none`, host `cni0` / routes
identical and iptables timestamp-only. It closed ONLY the
r1-code-face SK3/RSS acceptance -- no heap root cause, and no real
R7 / F7-F8 / acceptance-2node / GPU / INF6 claim. Fingerprint caution:
the soak's source fingerprint is the post-docs-lockstep `1351559784…`
(identical before/after the soak), NOT this run's `c20877203d…` -- the two
differ only by the lock-step doc edits made between the runs (the
fingerprint hashes docs too), and the byte-identical binary is the
same-code proof; cite each fingerprint for its own window. Full
registration: the soak section of `e2e/README.md`.
History: the 2026-11-30 22:52 -> 23:16 run
(rc=0, gate dir `/tmp/init-pro-all-gates.SYUHyp/`) printed the same
**97 OK / 0 FAIL** with the same strict-read G61 line — the first run of
these semantics, superseded as current evidence by the 2026-12-01 run; its
host was NOT clean (external sqlite entries in all 47 monitor windows plus
one external `cargo`/`rustc` window). The 2026-11-29 19:18 -> 19:42 run
(rc=0, gate dir `/tmp/init-pro-all-gates.tIwMiG/`) printed **97 OK / 0
FAIL** with the OLD
line `OK G61 orderedready: ordinal 1 withheld while ordinal 0 never went
Ready (T3.1b, real stack)` under the first-observation latch only (before
the READ-FAIL accounting and the final pre-delete read gate existed) —
cite it as latch evidence, not strict-read evidence; its host was not
clean either (external `/root/opencoder` cargo/rustc in 37 of 49 monitor
windows). The v4/v6 97/0 paragraphs above predate the latch entirely and
are history only.

| ID  | Suite | Asserts | Kept green by |
|-----|-------|---------|---------------|
| G01 | discovery | `GET /api` → APIVersions lists core `v1` | T0.6, T1.1 |
| G02 | discovery | `GET /apis` → APIGroupList includes init-pro.io | T0.6, T1.1 |
| G03 | discovery | `GET /api/v1` → core/v1 resource list (9 kinds, incl. PVCs) | T0.6, T1.1 |
| G04 | discovery | `GET /apis/init-pro.io/v1` → resource list (agents ag, builds bld, luarouters, servicepipelines sp, trafficsplits ts) | T0.6, T1.1 |
| G05 | discovery | unknown group/version → 404 | T0.6 |
| G06 | storage | empty pods collection list → 200 | T1.2b |
| G07 | storage | POST ConfigMap → 201 | T1.2b |
| G08 | storage | GET ConfigMap → 200 | T1.2b |
| G09 | storage | LIST ConfigMaps (1 item) → 200 | T1.2b |
| G10 | storage | DELETE ConfigMap → 200 | T1.2b |
| G11 | storage | deleted ConfigMap → 404 | T1.2b |
| G12 | storage | `?watch=1` stream opens → 200 | T1.2b |
| G13 | storage | SSA `apply-patch+yaml` creates → 201 | T1.2c |
| G14 | storage | SSA re-apply updates → 200 | T1.2c |
| G15 | storage | `?watch=1&resourceVersion=0` replays retained ADDED history | T2.2 |
| G16 | controllers | `GET /apis/apps/v1` byte-stable (deployments/rs/sts/ds + controllerrevisions) | T3.1a/T3.1b |
| G17 | controllers | Deployment scale 3→1 converges; Endpoints membership follows | T3.1a |
| G18 | controllers | rolling update converge + `kubectl rollout status` exit codes | T3.1b |
| G19 | controllers | StatefulSet ordinal identity scale 3→1 + per-ordinal PVCs retained | T3.1b |
| G20 | controllers | DaemonSet one-pod-per-matching-node across node lifecycle | T3.1b |
| G21 | controllers | GC cascade deployment→rs→pods + namespace drain/finalize | T3.1b |
| G22 | scheduler | nodeSelector placement + PodScheduled=True + Unschedulable | T3.2 |
| G23 | scheduler | HTTP extender filter steers placement via scheduler config | T3.2 |
| G24 | nodes | agent supervises containerd; `crictl version/ps` over CRI. SKIP: no vendor bundle; the registry pull smoke SKIPs best-effort | T4.1 |
| G25 | nodes | Deployment pod Running+Ready on the agent node over real containerd; container kill → kubelet restart; delete → zero sandboxes (legs a/b/c). SKIP: no vendor bundle, no cc (Q27 pause image), or a foreign host cni0 (coexistence, S40c) | T4.2 |
| G26 | nodes | readiness gates Ready, liveness restarts after /fail, emptyDir bootcount, configMap projection + hostname==pod (legs a-d). SKIP: no vendor bundle, no cc, or a foreign host cni0 (S40c) | T4.2 |
| G30 | nodes | kubectl logs relays container lines, `logs -f` follows appended lines, exec runs `/bin/wfstep` (rc0 + merged output) and propagates remote exit 1 (legs a-d). SKIP: no vendor bundle, no cc, or a foreign host cni0 (S40c) | T4.2 Scope C, Q31 |
| G31 | networking | `GET /apis/networking.k8s.io/v1` byte-stable (ingresses `ing`, ingressclasses) | Q32 router swap |
| G27 | argoproj | `GET /apis/argoproj.io/v1alpha1` byte-stable (wf/cwf/cronwf shortNames) | T7.3 Scope A |
| G28 | argoproj | Workflow + CronWorkflow CRUD/SSA lifecycle + generateName minting | T7.3 Scope A |
| G29 | argoproj | two-step Workflow runs to Succeeded over the agent/containerd stack; status reports Steps root + Succeeded Pod nodes (wfstep one-shot image, Q27). SKIP: no vendor bundle, no cc, or a foreign host cni0 (S40c) | T7.3 Scope B |
| G60 | workloads | StatefulSet ordinals run as REAL containerd sandboxes on the agent node; per-ordinal PVCs exist and stay Pending (Q22: never Bound). SKIP: no vendor bundle, no cc, or a foreign host cni0 (S40c) — the SKIP line names G60-G66 | T3.1b, Q22 |
| G61 | workloads | OrderedReady: ordinal 1 withheld across the 20 s never-ready window (40 strict reads, `g61-sts-0 Running Ready=False` latched, no breach, no READ-FAIL) + a final pre-delete read gate. No SKIP path | T3.1b |
| G62 | workloads | DaemonSet: exactly one real pod, pinned to the single ready Node | T3.1b |
| G63 | workloads | Node deletion (LAST on the pair): the DS pod bound to the gone Node is deleted, the Node does not resurrect, no orphan DS pod stays | T3.1b |
| G64 | cronworkflows | CronWorkflow (`* * * * *`, Forbid) tick fires a child Workflow `<cwf>-<unix>` with the upstream child label + CronWorkflow ownerReference + lastScheduledTime (same workloads pair; SKIPs with G60) | T7.3 Scope C |
| G65 | cronworkflows | the child Workflow runs to Succeeded on the agent/containerd pair (airgap wfstep) | T7.3 Scope C |
| G66 | cronworkflows | no stampede: 1 child per due tick over the window + anchored lastScheduledTime | T7.3 Scope C |
| G90 | phase3 | invalid explicit imagePullPolicy (Pod and apps/v1 templates) rejected 422 on create; template PUT replace + SSA apply also rejected (uniform admission seam) | T4.15, Q60 |
| G91 | phase3 | whole-GPU quantities must be non-negative integers: `0.5` and `"250m"` (nvidia.com/gpu) rejected 422 | T7.2, Q61 |
| G92 | phase3 | GPU request > limit per container rejected 422 with both values in the message | T7.2, Q61 |
| G93 | phase3 | GPU-requesting template without the literal `init-pro.io/rootfs: "/"` annotation rejected (incl. non-literal `"host"`), 422 Required value | T7.2/Q60 |
| G94 | phase3 | host-direct template (`init-pro.io/rootfs: /`) + RollingUpdate (default and explicit) rejected 422 — Recreate required | T4.15, Q60 |
| G95 | phase3 | positive: `/` + Recreate + `nvidia.com/gpu: 1` Deployment created 201; RS-materialized pod carries the template annotations verbatim (S47 annotation-propagation fix) | T4.15/T3.1 |
| G96 | phase3 | bad imagePullPolicy through Deployment template POST, pod PUT replace, and pod SSA apply -> 422 all three (uniform admission seam) | T4.15, Q60 |
| G97 | phase3 | GPU container with an explicit `CUDA_VISIBLE_DEVICES` env -> 422 Forbidden naming `env[0]` + the variable (platform-injected from the GPU allocation ledger, Q61; S47 review F1) | T7.2, Q61 |
| G98 | phase3 | ReplicaSet (not only Deployment) GPU template without the literal `init-pro.io/rootfs: "/"` annotation -> 422 `GPU requests (amd.com/gpu) require host-direct` — the rule covers every apps/v1 template + bare pods (S47 review F2) | T7.2, Q61 |

The families NOT tabulated above (still part of the 84): `resources.sh`
G32-G39/G46 (per-kind CRUD sweep incl. the stale-RV PUT -> 409 CAS leg),
G40/G41/G45 (watch ADDED/DELETED sweeps over 9 kinds, every stream opens
200), G42 (rv=0 replay), G43 (generateName), G44 (SSA create + re-apply);
`negative.sh` G50-G55 (eviction 404, deletecollection 405, labelSelector
silently-ignored pin, https reject, `sqlite://` Unsupported, duplicate
binding 409); `realtraffic.sh` G70-G72 (served nodePort listeners, 503 on
empty Endpoints, host-split); `nscascade.sh` G80-G82 (namespace terminal
delete cascade); `sandbox.sh` G99-G106 (hardened Agent admission) and
`auth.sh` G107-G113 (authn/RBAC) — see `e2e/cases.d/*.toml` and the shard
headers for their one-line asserts.

## Growing the suite

This baseline started as the empty-cluster discovery-only contract (G01-G06)
and now spans CRUD/watch/SSA over the embedded store (T1.2b/T1.2c), watch
history replay (T2.2), the in-process controller manager (T3.1a/T3.1b), the
scheduler (T3.2), the node layer (T4.1 containerd supervision, T4.2 kubelet
end-to-end incl. probes/volumes/hostname/exec/logs), the networking.k8s.io
group (Q32 Ingress discovery), the argoproj.io group (T7.3
Scope A discovery/CRUD, Scope B a two-step Workflow reaching Succeeded on real
step pods, Scope C the real CronWorkflow tick G64-G66), the real-workload
shards on the agent/containerd pair (G60-G63 StatefulSet/DaemonSet, G80-G82
namespace cascade, G70-G72 served router plane), the per-kind resources
sweep (G32-G46) and the locked edge semantics (G50-G55), authn/RBAC
(T1.3, G107-G113), the phase3 admission plane (S47: pull-policy/GPU-quantity/
host-direct-strategy validation + template-annotation propagation, G90-G98)
and the hardened-Agent admission shapes (T7.7/Q63, G99-G106). When a layer
adds a wire-visible behavior, append its golden case here and to the
matching suite file, then commit the new fixture. Flaky cases are
quarantined, never deleted.

## Supported-subset differences (Q59)

The baseline is a *supported-subset* contract, not full upstream
conformance: the server deliberately narrows or differs from upstream in a
few places, and Q59 only promises that the supported APIs stay
wire-compatible. Where those semantics are wire-visible on a path the
shards already exercise, the baseline pins them; the rest are pinned by the
apiserver integration tests (`crates/apiserver/tests/*.rs`, in-process axum
transport, Q10 JSON) and are **NOT golden cases** — they do not change the
89-id inventory:

- **RV CAS / deletionTimestamp — pinned in this baseline where present**:
  `resources.sh` G32-G39/G46 run, per kind, a PUT with a stale
  `metadata.resourceVersion` -> `409 Conflict` and a PUT with the fresh rv
  -> `200` (the CAS leg of the sweep). `nscascade.sh` (G80-G82) drives a
  namespace DELETE and observes the soft-delete `deletionTimestamp` stamp
  (a best-effort diagnostics line — G80-G82 assert the drain, not the stamp
  itself); `controllers.sh` G21 pins namespace drain + finalize. The stamp's
  server-owned rules are integration-test pinned (below).
- **dryRun — integration-test pinned** (`dry_run_writes.rs`,
  `dry_run_subresources.rs`): only DELETE offers a REAL dry-run projection
  (`?dryRun=All` answers the body a delete would answer — soft-delete stamp /
  Orphan marker, fresh RV — with ZERO writes and no tunnel-state change).
  Every NON-DELETE write route (POST create, PUT replace, the three PATCH
  flavours incl. server-side apply, the `status` subresources,
  `pods/binding`, the node tunnel surface and `pods/exec`) answers
  `?dryRun=All` with `400 Unsupported` BEFORE any read, write or relay side
  effect; a malformed value (`Bogus`, empty) is `400 Invalid` and a repeated
  `?dryRun=` key is rejected by the query extractor — never a silent real
  write.
- **`v1.DeleteOptions` body — integration-test pinned**
  (`delete_options_body.rs`, `delete_rv_precondition.rs`,
  `delete_cas_retries.rs`, `delete_marker_persistence.rs`): DELETE options
  travel in two transports (query `?resourceVersion=` / `?propagationPolicy=`
  / `?dryRun=` and the JSON body client-go and `kubectl delete
  --cascade=orphan` send). `preconditions.uid` / `preconditions.resourceVersion`
  / `propagationPolicy` / `dryRun` are merged; a `uid` or RV that does not
  match the object just read -> `409 Conflict` with ZERO writes (hard- and
  soft-delete paths, uid checked after the RV); the SAME option in both
  transports with DIFFERENT values -> `400` (never a silent pick); a
  malformed body (wrong `kind`, non-object `preconditions`, wrong types,
  non-JSON) or a malformed RV (`"abc"`, negative, float, bool, ...) ->
  `400 Invalid` BEFORE any read or write (previously a malformed RV degraded
  to an UNCONDITIONAL delete). An omitted/empty RV keeps the unconditional
  delete, which is still a read-then-CAS (never `delete(key, None)`);
  `?resourceVersion=0` is a well-formed precondition no live object matches
  -> `409` (a recorded, deliberately unencoded divergence from the upstream
  rv=0-as-unconditional reading).
- **Server-owned `deletionTimestamp` / `finalizers` — integration-test
  pinned** (`deletion_timestamp_create.rs`, `deletion_timestamp_guard.rs`,
  `deletion_timestamp_apply.rs`, `finalizers.rs`, `finalizer_completion.rs`,
  `orphan_marker_preserve.rs`): a client write (POST / PUT / PATCH / apply)
  may not ADD a stamp to a live object (`400`), CLEAR or ALTER the stamp of
  a terminating object (`409`; an omitted or `null` stamp means "no opinion"
  and the stored stamp is restored into the persisted body), add a
  finalizer to a terminating object (`409`) or persist a malformed finalizer
  list (`400`); `deletionTimestamp: null` is the zero value, never a stamp.
  Recorded divergences: a POST carrying a stamp answers `400` here (upstream
  `BeforeCreate` silently clears it) and a finalizer added to a terminating
  object answers `409` (upstream `422`). The Orphan propagation marker
  (`init-pro.io/deletion-propagation=Orphan`, Q20) is server-owned the same
  way (restored into every persisted body; a client INTRODUCING it -> `400`).
- **UID fence / RV-less PUT CAS — integration-test pinned** (`uid_fence.rs`,
  `put_rv_precondition.rs`, `put_cas_interleave.rs`, `patch_rv_precondition.rs`,
  `patch_conflict_retry.rs`): `metadata.uid` is immutable and server-assigned
  — a PUT (or `status` PUT) naming a DIFFERENT uid than the stored object ->
  `409 Conflict` with zero writes; an absent / empty uid is "no opinion" and
  the stored uid is carried into the persisted body. A PUT with a malformed
  `metadata.resourceVersion` -> `400 Invalid` before any read, `"0"` -> `409`;
  a PUT WITHOUT an RV CASes on the revision of its own read (never a blind
  overwrite — a lost race is the storage `409` with zero writes). A PATCH
  without an RV precondition is re-read and replayed on the newest object
  after a CAS conflict (bounded retries, then the original `409`); an
  explicit RV precondition (merge/strategic patch, json-patch `test`, apply)
  keeps the immediate `409` and is evaluated against the GET-projected live
  revision. The RV is wire-only: strictly typed, stripped before the raw
  write (Q10).
