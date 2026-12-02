# controllers

The kube-controller-manager-equivalent control loops (TODO **T3.1**, done
in T3.1a + T3.1b). Lives in `crates/controllers/`; spawned leader-gated
by `crates/cli/src/runtime.rs` in the apiserver branch.

## What it is

The client-go machinery every upstream controller is built on — informer,
workqueue, Lease+CAS leader election (**Q18**) — plus the reconcilers that
turn "API + storage" into a self-converging cluster: ReplicaSet,
Deployment (incl. rolling update), StatefulSet, DaemonSet, Endpoints,
garbage collector, and namespace lifecycle. Post-T3.1 the same framework
also runs the Workflow/CronWorkflow controllers (T7.3, Q30), the node
podCIDR allocator (T4.3 Scope A, Q34), and schedules `init-pro.io/v1`
Agents (T7.1, Q35). The manager shares the
apiserver's storage `Arc` in process (**Q19**).

## As-built map (crates/controllers/src/)

| Module | Role |
|--------|------|
| `client.rs` | `Client` trait + `StorageClient` (in-process transport over `Arc<dyn StorageBackend>`, Q19); wire-identical `resourceVersion` projection. |
| `informer.rs` | LIST → cache → watch-from-max_revision; re-list on lag/close; synthetic initial events; event namespace normalized from the storage path; `ObjectStore` for sync-handler reads. P-D (A6): a failed re-LIST backs off 50 ms doubling to 5 s (`relist_delay`), reset by a delivered event. 2026-11-30 (Q20 GC orphan intents): `run_with_pre_apply` / `PreApplyHook` — a synchronous PRE-apply hook for WATCH events (`hook(&ev)` → `store.apply_event(&ev)` → the POST-apply `EventHandler`), so the Orphan intent of an owner DELETE is registered while the owner is still cached; synthesized re-LIST events (initial Puts and the `prev: None` Deletes) bypass it. |
| `workqueue.rs` | client-go semantics: dirty/processing dedup, rate-limited requeue (pure `backoff_for`), forget; **atomic done/next hand-off** (a concurrent `add` during `done()` can't strand a key). P-D (A5): `reset_processing` moves every in-flight key back to `dirty` when a worker set is aborted (leadership loss), so no key stays `processing` forever. |
| `leaderelection.rs` | Q18: coordination.k8s.io Lease — acquire=create, renew=CAS, expired=CAS takeover; injected `NowFn` clock. |
| `object.rs` / `id.rs` / `time.rs` | JSON object semantics (selectors, ownership, `semantic_eq`, readiness); FNV template hash, label+suffix ids; RFC3339 without chrono. |
| `controllers/replicaset.rs` | Count owned pods; 5-char suffix names; delete surplus preferring unscheduled. |
| `controllers/deployment.rs` + `rollout.rs` + `conditions.rs` | Template-hash RS; `maxSurge`/`maxUnavailable` rolling pacing (raw JSON specs, upstream 25%/25% defaults); NewReplicaSetAvailable / ProgressDeadlineExceeded transitions. |
| `controllers/statefulset.rs` + `ordinal.rs` | Q22: `<sts>-<ordinal>` identity, OrderedReady/Parallel; PVC object per claim template per ordinal (never deleted on scale-down); ControllerRevision `<sts>-<hash10>`; RollingUpdate/OnDelete. |
| `controllers/daemonset.rs` | Node list as source of truth; nodeSelector + first nodeAffinity term; one pinned pod per matching node; status numbers track node lifecycle. |
| `controllers/endpoints.rs` | Service selector matching; ready = Ready True or no conditions; `resolve_target_port` (absent→identity, numeric→verbatim, named→containerPort lookup, unresolvable→port omitted) + real kubelet podIPs preferred over the 10.42.x.y placeholder (Sprint 18, feeds the Q28 NodePort plane). Since the long-run sweep (B4) every Endpoints object carries a `controller: true` ownerReference to its Service (existing objects adopted on update, foreign refs preserved), so deleting the Service cascades. |
| `controllers/gc.rs` | Q20: managed-owner absence sweep (DELETE-driven + 2s backstop); annotation-marked Orphan. A2 (long-run sweep): the sweep refuses to run until every owner cache has completed its LIST (cold-start mass-delete guard). P-D (A3/A4, same sweep): PVCs are never dependents (upstream Retains them; `DEPENDENT_KINDS` = 9 kinds) and owner identity compares the uid (kind+name only when the uid is empty). 2026-11-30: the sweep deletes through `Client::delete_if_revision` — a compare-and-delete against the revision THIS pass listed (Conflict / NotFound are benign skips for the next pass; a listed object without a `resourceVersion` is kept — fail closed; never a blind delete). Orphan intents are registered by the informer's pre-apply hook (`register_orphan_delete`, PENDING) and activated by the post-apply DELETE handler (`handle_owner_deleted`, APPLIED); the sweep skips the dependents of a pending intent until the orphan pass completes (`gc_orphan`). 2026-12-01: every destructive GC path goes through the ONE atomic claim/intent decision (`gc_intents::OrphanIntents::authorize_deletion`, `gc_claims::begin_apply`/`finish_claim`) — UID/RV/generation/claim authorization under one lock, in-flight intent protection, no-RV orphan update fail-closed. |
| `controllers/gc_orphan.rs` | 2026-11-30 (T3.1b, Q20): the retrying orphan pass + the two-phase intent lifecycle (`Pending` while the owner is still cached → `Applied` once the post-apply handler ran), up to 6 in-task attempts (50 ms doubling to 2 s) before handing the retry to the 2 s backstop (`poke_due`), per-dependent error isolation (one dependent's CAS conflict / storage error never stops the others; the intent is kept only while some dependent is still unpatched). The `OrphanIntents` REGISTRY itself lives in `gc_intents.rs` (2026-12-01 split) and is re-exported from here, so consumers keep the `gc_orphan::` path. Boundary, not claimed: the registry is process-local memory with no crash safety, and a deletion a relist only discovers (synthetic DELETE, `prev: None`) can never register an intent. |
| `controllers/gc_intents.rs` | 2026-12-01 (T3.1b, Q20): the `OrphanIntents` registry + epoch-scoped pruning — `IntentPhase` (Pending/Applied), `CoordState`, `prune_stale` generation fence, `authorize_deletion`. An explicit `Caches` field (no process-global singleton); re-exported from `gc_orphan` for path stability. |
| `controllers/gc_claims.rs` | 2026-12-01 (T3.1b, Q20): the destructive-claim half of the shared coordination — epoch-stamped `PassToken`, the per-dependent claim table, `begin_apply` / `finish_claim` / `revoke_matching_claims`. Claims are `seq`-stamped (a stale finisher cannot remove a newer claim) and carry the full uid-strict owner identity (a same-named successor never inherits/retires a predecessor's claim); a new leadership term clears the table and unreferenced claims are retired. |
| `controllers/gc_tasks.rs` | 2026-12-01 (T3.1b, Q20): leadership-owned GC task registry — synchronous handlers hand `GcTask`s to a registry-backed channel; the controller set runs ONE supervisor (`gc_orphan::run_task_supervisor`) owning a `JoinSet`, and `abort_set` aborts it and every in-flight cascade/orphan retry. `SubmitOutcome::Closed` drops the task (no detached fallback once a registry was attached). Boundary: process-local memory, no crash safety. |
| `controllers/gc_orphan_identity.rs` | 2026-11-30: the pure identity/matching half split out of `gc_orphan` for the file-size budget — `OwnerIdentity`, `owner_ref_matches` (uid-strict: kind + namespace + name equal, and uids equal whenever both sides carry one — stricter than `controllers::owned_by`), `owned_by_identity`, `identity_of`; re-exported from `gc_orphan`, so consumers keep the `gc_orphan::` path. |
| `controllers/namespace.rs` | Q20: drain every namespaced kind, then terminal delete. |
| `controllers/node_cidr.rs` | T4.3 Scope A (Q34): per-Node `spec.podCIDR` /24 allocation from `--cluster-cidr` (default 10.42.0.0/16). P-D (A2): a `/0` cluster neither panics (`u32::MAX << 32`) nor wraps the exclusive end bound — the walk is bounded by the address count. |
| `controllers/workflow*.rs` | T7.3 (Q30): Argo Workflow controller split into pure stages — `workflow_plan.rs` (steps entrypoint -> parallel groups), `workflow_dag.rs` (Kahn layering), `workflow_pod.rs` / `workflow_agent.rs` (step Pod vs `init-pro.io/v1` Agent child assembly, T7.1/Q35), `workflow_phase.rs` (naming + phase math), `workflow_status.rs` (node-tree status) — driven by `workflow.rs`. |
| `controllers/cronworkflow.rs` + `cron_expr.rs` | T7.3 Scope C (Q30): CronWorkflow fires child Workflows per `concurrencyPolicy`; `cron_expr.rs` is the pure cron parse + next-fire engine (robfig `@every` family). |
| `runner.rs` | `ControllerManager::spawn` — the leadership supervisor; informer fan-out wiring and the worker loop were extracted (per the runner.rs header) into the two modules below. P-D (A5): `release_inflight` sits beside `abort_set` — the aborted worker set's in-flight keys are requeued before the next set starts. |
| `runner_wiring.rs` / `runner_worker.rs` | A5 split out of `runner.rs` (code motion): per-resource informer -> workqueue -> worker wiring; worker drain + `reconcile_key` dispatch per kind. |
| `error.rs` / `stop.rs` | Controller error surface (CAS races -> `Conflict` = benign requeue); self-contained LATCHED stop token (deliberately not `infra::Shutdown`, Q19 decoupling). |

## Companion: `kubectl rollout status` (Q21)

`crates/kubectl/src/rollout.rs`: pure `evaluate` fn (observedGeneration,
deadline, complete, waiting messages — total, odd fields default) + a
250 ms poll loop. Exit 0 = rolled out, 1 = NotFound / deadline.

## Evidence

Historical baseline (T3.1 done, Sprint 24 era): ~937 workspace
`#[test]`/`#[tokio::test]` annotations and a then-current golden inventory
of G01-G31 / 39 PASS sites — a dated snapshot, superseded, kept only as
history. Current golden inventory SSOT: `golden/README.md` — **89 distinct
G ids** (the 5 harness-level checks G01-G05 asserted by
`scripts/golden-conformance.sh` itself + 84 case ids across the 15
`scripts/golden/suites/` shards; the authoritative id list is
`e2e/cases.d/*.toml`), **97 OK assertion lines** per full run when the
best-effort g24 registry pull SKIPs — 98 when it passes (same G24 id, not
a new case; multi-leg cases such as G25/G26/G30 emit one line per leg —
lines are NOT ids). The
controller-owned cases in that inventory: G17 (scale 1→3→1 + endpoints),
G18 (rolling update + rollout exit codes), G19 (ordinal identity + PVC
retention), G20 (per-node placement + node lifecycle), G21 (GC cascade +
namespace drain/finalize), G60-G63 (`golden:workloads`: StatefulSet
ordinals, the G61 OrderedReady latch, DaemonSet pin, Node deletion) and
G64-G66 (`golden:cronworkflows`, T7.3 Scope C). Latest recorded workspace
tally (review-closeout **r1 code face** — old-code-face history since the
2026-12-01c review-fix r2; superseded by the 2026-12-02 trial-closure face — see the
`plans/init-pro/index.md` 2026-12-01c entry and the 2026-12-02 entry): **2198 passed / 0 failed /
0 ignored** (2026-12-01 review-closeout all-gates r1, detailed below). Trial-closure face
(2026-12-02): workspace **2308 passed / 0 failed / 0 ignored** — adds the
`canary/{flipback,transition}.rs` dynamic groups (+3) on the committed trial face
(all-gates r4 PASS on face 1b4b5f6, 2026-12-03: /tmp/all-gates-closure-r4.log, gate dir /tmp/init-pro-all-gates.PT2kGD).
SSOT: `plans/init-pro/index.md` (T3.1 done).

2026-11-30 follow-up gate (isolated all-gates, RESULT PASS 11/33/0; log
`/tmp/all-gates-review-fixes-final-20261130.log`): controllers lib 258/0
(incl. `gc_orphan`/`gc_orphan_intent`/`gc_sweep`/`gc_authority` unit
suites and the retention `stale`/`reconcile`/`unknown_phase` cases),
`tests/informer.rs` 6 + `tests/informer_compaction.rs` 4 +
`tests/gc_pipeline_authority.rs` 2; golden 97/0 with G21 (GC cascade)
and G61 (OrderedReady, full-window never-ready latch + final pre-delete
read) OK. Correctness evidence only (host not clean); the process-local
orphan-intent boundary above is unchanged.

2026-12-01 review-closeout gate (isolated all-gates, RESULT PASS 11/33/0;
log `/tmp/all-gates-review-closeout-r1.log`, rc 0, gate dir
`/tmp/init-pro-all-gates.uBfFFd`, 06:55:35 -> 07:19:58; **r1 code face —
old-code-face history since the 2026-12-01c review-fix r2** (pipeline
finalizer / tag-transition rollback / SSA subresource identity landed
committed as 24a79ee (commit-claim 2305/0, no preserved log); the 2026-12-02
trial-closure face carries the fresh evidence; `plans/init-pro/index.md` 2026-12-01c entry)): workspace
2198/0/0, controllers lib 315/0, golden 97/0 with G21 (GC cascade) OK
(`SKIP g24` best-effort), coverage 46 suites / 319 cases / 0 uncovered
(gate 9 `--logs` log-checks only the battery / golden rows — 15 golden
shards union-checked against the one gate-7 log, battery suites against
their own `e2e-<script>.sh.log`; 35 = 15 + 22 − 2);
source fingerprint `c2087720…` before = after; host 49 monitor windows
`external_heavy_io=none`, `cni0`/routes identical, iptables identical
except generated timestamps. Correctness evidence only; the process-local
intent/claim/task boundary above is unchanged. Same r1 code face: clean
10800 s soak r1 PASS 7/7 (2026-12-01 07:56:46 -> 10:56:46 +08:00, log
`/tmp/soak-review-closeout-clean-10800-r1.log`, rc 0; same `ec9cd211…`
binary as the all-gates r1 gate; SK2 8516 iterations ERRS=0, 568 bumps ->
10 Build children; SK3 RSS 49/136/115M < 209M; 359 monitor windows zero
external hits) — closes only that r1 code face's SK3/RSS acceptance,
not a heap root-cause analysis; full facts in `CHANGELOG.md`. The
2026-12-01 r4 PASS remains old-code-face history.
