# Feature changelog (init-pro)

Feature-centric deltas, reverse chronological. NOT a duplicate of
`CHANGELOG.md` (which is sprint-centric with auditable test counts); this
ties changes to feature cards. Detailed per-sprint history: `CHANGELOG.md`.

- e2e-gates / golden (trial-closure face evidence, 2026-12-03): all-gates on the committed
  trial-closure face 1b4b5f6 (B1-6 = test/script-only; binary bit-identical to the 691b904
  B1-hardening face; docs-only commits after; binary SHA256 56600e12…0154 (full sha in CHANGELOG),
  `init-pro 0.2.0`): RESULT PASS, gates=11 rows=33 fails=0, skips=0 (row-level pass-with-skip x3:
  g24/R7/F7-F8); tests 2308/0/0 (log /tmp/all-gates-closure-r4.log, rc 0,
  gate dir /tmp/init-pro-all-gates.PT2kGD); fmt/build/clippy/unsafe-audit/engine-singlethread PASS;
  golden 97 OK / 0 FAIL; domain battery 22/22 rows PASS (soak row = 45 s smoke 7/7, NOT a
  10800 s acceptance); coverage 46 suites / 321 cases / 0 uncovered (DL1-DL13 + the canary
  flipback/transition dynamic groups registered 2026-12-02); flag parity 32/32. Face batch =
  B1-1..B1-6 (canary DL12/DL13 e2e 6/6, release-verify, Dockerfile CMD, LICENSE+URL, TLC-8
  truth-alignment, Q67/Q68 posture, face-determinism hardening; details in CHANGELOG.md). The
  face runs inside a fresh `unshare --net --mount --pid --fork --mount-proc` netns (one host one
  agent, Q64; e2e/README.md). Count trail: 1984 -> 2198 (r1) -> 2305 (r2, no log) -> 2308 (this face).
- soak (long-run; 2026-12-01; review-closeout r1 code face — old-code-face history since
  the 2026-12-01c review-fix r2; the trial-face soak is the 2026-12-02 top bullet): **clean 10800 s soak r1
  PASS 7/7**; log `/tmp/soak-review-closeout-clean-10800-r1.log`, rc 0; 07:56:46+08:00
  -> 10:56:46+08:00; binary `ec9cd211…` == the all-gates r1 gate binary, before = after;
  SK2 8516 iterations ERRS=0; SK3 RSS 49/136/115M < 209M bound; 359 monitor windows zero
  external hits. Closes ONLY the r1 code face's SK3/RSS acceptance — no heap root-cause
  analysis; hardware / multi-node gaps unchanged; uncommitted. Soak section: `e2e/README.md`.
- controllers (T3.1b, Q20): review-closeout (2026-12-01; as-built only) —
  **one atomic destructive-GC decision**. `gc_claims.rs` + `gc_intents.rs`
  + `gc_tasks.rs`: claim/intent/task UID, RV, generation and claim
  authorization are judged under the same lock (`authorize_deletion` /
  `begin_apply` / `finish_claim`); in-flight intents are protected; an
  orphan update with no RV fails closed (kept, never a blind write); the
  task registry is leadership-owned — `abort_set` aborts the supervisor and
  every in-flight GC task, a new term clears stale claims and retires
  unreferenced claims. Boundaries unchanged: the registry is process-local
  with no crash safety, a synthetic relist DELETE (`prev: None`) still
  cannot register an intent, and the OwnerDeleted full-sweep amplification
  is only reduced by the owner-kind gate (low-priority scale boundary where
  applicable).
- delivery-plane (T8.3/T8.5, Q56/Q58): review-closeout (2026-12-01; as-built only) — commit-point / repair / retention / canary: a pending promotion marker a tag flip-back
  leaves behind is SUPERSEDED, never applied; pending-promotion/spec interleavings and promote/abort are CAS; retention re-GETs fresh and deletes by UID/RV; auxiliary GC never
  blocks the main flow. Release names are pinned in `status.rollout` and the marker, so deletion/rename cannot strand an old split or children; a legacy identityless multi-child
  rollout fails closed with `ReleaseIdentityAmbiguous`. Evidence: unit/deterministic interleaving for the flip-back paths; dynamic canary flip-back/transition e2e landed 2026-12-02 (DL12/DL13 + `canary/{flipback,transition}.rs`).
  **review-fix r2 addendum (2026-12-01c; as-built; r2 face committed 24a79ee, commit-claim 2305/0, no preserved log; trial-face evidence = 2026-12-02 top bullet)**: `roll` adds finalizer `init-pro.io/canary-cleanup`
  (`pipeline/finalizer.rs`) before the first canary child; its DELETE turns `Terminating` and `canary::cleanup_on_delete` (`canary/teardown.rs`) settles it: resume `status.pending`
  → CAS `Aborted` + rollback marker unless the owned child/split is stable → apply → clear → `finalize` drops only its own finalizer (external finalizers kept) → RV-CAS
  `delete_if_revision` (Conflict requeue / NotFound idempotent / crash-resumable); plane disabled → stays Terminating, nobody resets TrafficSplit. A tag transition on an in-flight
  release (`transition_needed` / `rollback_transition`) rolls back through the abort commit point first (`RolledBack` condition; spec tag not observed). Same batch registers the
  `splitReset` marker (`commit::PENDING_SPLIT_RESET`), previously absent from the SSOT but already in the tree. Regressions `repair/tests` delete 7 / finalize 4 / transition 4 +
  `zero_tests` finalizer 1 + splitReset 2 + `finalizer.rs` 2; flip-back/transition dynamic e2e landed 2026-12-02 (DL12/DL13 + `canary/{flipback,transition}.rs`); deletion e2e still none (inventory DL1-DL13). Full text: `plans/init-pro/index.md` 2026-12-01c entry.
- apiserver (T1.2, Q10): review-closeout (2026-12-01; as-built only) — all DELETE paths are CAS (RV-less = bounded
  fresh-read retry); a soft/orphan/finalizer failure never clears the tunnel; finalizer re-add is protected;
  `deletionTimestamp` is server-owned across PUT/PATCH/POST/SSA (no add/clear/mutate/null resurrection); UID
  fences and RV CAS on PUT/PATCH/SSA/status incl. RV-less PUT; v1 `DeleteOptions` body UID/RV preconditions and
  malformed/conflicting query-body fail closed; the server-owned Orphan marker is preserved (client forgery 400);
  non-DELETE `dryRun=All` is 400 Unsupported with zero writes, DELETE dry-run projection retained; malformed
  metadata/patch/RV fail closed. Recorded subset divergences: DELETE `rv=0` 409; POST/SSA create with deletionTimestamp
  400; terminating finalizer add 409; query/body same-name different value 400; RV-less PUT conflict 409; SSA create RV
  must be empty. **review-fix r2 addendum (2026-12-01c) — SSA subresource identity**: `ManagedFieldEntry.subresource`
  (optional wire field, absent = main resource), keyed on `(manager, operation, subresource)`, so one manager's
  main-resource and `status` entries no longer replace/prune each other; only the `nodes/status` PATCH apply
  route passes `subresource = Some("status")` (main-resource apply is `None`; `pods/status` has a PUT route
  only, no apply). Regressions `api/tests/apply.rs` +3 -> 11 / `apiserver/tests/node_status_apply_ownership.rs`
  2. r2 all-gates + clean soak PENDING; the r1 evidence above is old-code-face history.
- kubelet (T4.2 + T7.7/Q63): review-closeout (2026-12-01; as-built only) —
  probe declarations are tri-state: malformed/unsupported/named-port fail
  closed (`Invalid`, never runs, stays NotReady);
  `terminationGracePeriodSeconds` is a valid knob (`0` rejected) and
  `tcpSocket.host` is rejected; probe/sandbox/status caches are isolated by
  UID incarnation; status uses the real UID and dedupes
  ready/hostIP/podIPs; the hardened workspace runs bounded isolated I/O
  (mount-root quarantine, Workspace / Stage pools, transient I/O ->
  Pending); no identity reuse while a detached worker lives and `Drop`
  requires the same lease; the probe pass is bounded, fair and due-age
  ordered; a same-UID reset marker is cleared only by the exact
  `Pending`/`Restarted` echo. Boundary: the legacy non-hardened runner's
  spawn/chdir and the inline `/proc/self/mounts` remain outside the new
  I/O isolation.
- golden registration (T0.6/T3.1b): review-closeout (2026-12-01) —
  `G60-G63` registered as workloads and `G64-G66` as cronworkflows
  (`e2e/cases.d/l3-control-plane.toml`); coverage 46 suites / 319 cases.
  Golden id accounting: 84 shard ids + the `G01-G05` harness = 89 golden
  ids; the registry-wide 96 `G`-prefixed ids hold ONLY when the 7
  agent-exec `G1-G7` ids (a separate namespace) are also counted (96 = 89 +
  7).
- soak (HISTORY — old code face, 2026-12-01 r4): clean 10800 s normal-speed
  r4 PASS 7/7 (`/tmp/soak-review-fixes-clean-10800-r4.log`, rc 0; start
  2026-11-30T23:53:40+08:00 -> end 2026-12-01T02:53:55+08:00, 10801 s;
  binary `48cbc523…`; source fingerprint `1d07225b…` before = after).
  SK2 8606 iterations ERRS=0; SK3 RSS 50/136/102M < 210M; 360 monitor windows
  zero external hits; host cni0/routes/iptables unchanged (timestamps only).
  Historical PRE-closeout code face only (r4 `1d07225b…` != `c2087720…`).
- controllers / kubelet (T7.7, Q63 + T7.1, Q37): review-fix follow-up
  (2026-11-30; as-built only) — **Agent attempts no longer overlap**.
  `agents_slot.rs` (new, split out of `agents.rs`): the `killers` slot is
  keyed `namespace/name` but names the instance (`uid`) AND the exact
  attempt (`AttemptToken`); every attempt-scoped removal is token-fenced,
  and the key stays leased from `SlotGuard::acquire` (which refuses an
  occupied key) until the guard drops after the attempt's teardown.
  `cancel_slot` only SIGNALS the active attempt (never removes its slot).
  Pre-spawn cancel gates (`agent_exec::attempt_alive`): an attempt
  cancelled before spawn writes no Running, spawns nothing, returns no
  verdict. `engine/agent_stream.rs`: with every `watch` sender gone the
  verdict wait parks on the stream + deadline instead of busy-polling
  `changed()`. Broker (`agent_broker_server.rs`, split out of
  `agent_broker.rs`): bounded service (`MAX_CONCURRENT_CONNECTIONS = 8`,
  queue 8, explicit `broker busy`, 5 s queue wait); `revoke`/`Drop` abort
  the accept task and every in-flight/queued connection and confirm
  termination within a bounded wait. Tests: `agents_slot_tests` 9,
  `agent_no_overlap_tests` 5, `agent_broker_lifecycle_tests` 4,
  `agent_broker_boundary_tests` 13, `engine/agent_stream_tests` 3.
- delivery-plane (T8.3, Q56): review-fix follow-up (2026-11-30) — three
  closes: (1) **fresh deletion basis** — the worker hands `reconcile` a
  CACHED pipeline while the children are listed FRESH; before any non-empty
  retention plan the pass re-GETs the pipeline and requires
  `retention::same_deletion_basis` (same uid, delete marker, spec/status
  via `semantic_eq`; volatile metadata ignored). Difference -> delete
  nothing; equality -> recompute from the fresh object. Converged/no-plan
  pays no GET. (2) **unknown phase fails closed**: a NON-converged
  pipeline owning a Build outside the phase machine (`plan::is_known_phase`)
  reports ONE terminal, stable `Failed`/`InvalidBuildPhase`
  (`hold_invalid_child`, `lastBuild` = the child, idempotent on resync)
  instead of mirroring `Building` forever; it never promotes, mints,
  rewrites or counts the child as terminal history; converged (DL11) is
  unchanged. (3) **`BuildFailed` fully gated**: `plan::failure_reported`
  requires phase `Failed` AND `lastBuild.name` AND a
  `Ready=False`/`BuildFailed` condition (phase + name alone used to
  swallow the first report after `hold_invalid_child`). Tests:
  `retention/tests/stale_tests.rs` 5, `reconcile_tests.rs` 5,
  `unknown_phase_tests.rs` 5, `plan/tests.rs` +1 (retention dir now 27:
  plan 10 / flip 2 / reconcile 5 / stale 5 / unknown_phase 5).
  Unit/EmbeddedStorage level only — delivery-e2e carried DL12/DL13 since 2026-12-02.
- controllers (T3.1b, Q20): review-fix follow-up (2026-11-30) — **GC
  delete is a CAS against the revision THIS pass listed**
  (`Client::delete_if_revision` -> `store.delete(key, Some(rv))`):
  Conflict/NotFound are benign skips; a listed object without RV is KEPT
  (fail closed), never a blind delete. **Orphan intents register BEFORE the
  cache changes**: synchronous `informer::PreApplyHook`
  (`run_with_pre_apply`; synthesized re-LIST events bypass it) registers
  the intent PENDING while the owner is still cached (exempt from
  `prune_stale`); the post-apply DELETE handler ACTIVATES it.
  `gc_orphan.rs` holds the registry + retrying orphan pass: the sweep skips
  dependents of a pending intent (uid-strict), 6 in-task retries (50 ms
  doubling to 2 s) then the 2 s backstop `poke_due`; per-dependent error
  isolation; intents unreferenced in a COMPLETE pass are pruned.
  `gc_orphan_identity.rs` is the pure identity/matching half
  (`owner_ref_matches`, `owned_by_identity`, `identity_of`), re-exported
  from `gc_orphan`; the registry is an explicit `Caches` field.
  **Boundary (not claimed)**: process-local memory, NO crash safety, and a
  synthetic relist DELETE (`prev: None`) can never register an intent.
  Tests: `gc_orphan_tests` 6, `gc_orphan_intent_tests` 8,
  `gc_sweep_tests` 3, `gc_authority_tests` 6, `tests/informer.rs` 6,
  `tests/informer_compaction.rs` 4, `tests/gc_pipeline_authority.rs` 2.
- apiserver (T1.2, Q10): review-fix follow-up (2026-11-30) — the Node
  status subresource PATCH (`PATCH /api/v1/nodes/{name}/status`) rides the
  SAME bounded replay state machine as the generic item PATCH
  (`patch_conflict::replay_patch`): no caller RV -> a CAS conflict replays
  on a freshly read object (bounded `MAX_PATCH_CONFLICT_RETRIES = 5`,
  exhausted -> 409); an explicit RV -> one attempt (stale -> immediate
  409, zero writes) and the caller RV is the storage CAS revision;
  JSON-Patch `test /metadata/resourceVersion` is checked against the
  GET-projected `mod_revision`; a malformed RV -> `400 Invalid` before any
  read/write; node gone mid-replay -> 404; only `.status` is written and
  the wire-only RV is stripped before the raw write. The generic item
  DELETE `?resourceVersion=` is parsed STRICTLY (`delete_cas_revision`):
  a malformed value is `400 Invalid` before any read or write (also on a
  missing object: 400, not 404); omitted or `""` stays unconditional.
  Real `/status`-route tests: `tests/node_status_patch_conflict.rs` 10,
  `tests/delete_rv_precondition.rs` 6, `tests/node_status.rs` +1.
- e2e-gates / golden (T0.6, T3.1b): review-fix follow-up (2026-11-30) —
  G61 beyond the 2026-11-29 latch: every `wl_pods` read in the 20 s window
  is strict (`READ-FAIL` or a non-numeric `readyReplicas` sets
  `WL61_READFAIL`, never read as "no pods"); any observed `g61-sts-1` is a
  breach; a final pre-delete read is a PASS gate (`WL61_FINAL_OK`: no
  READ-FAIL AND `g61-sts-0 Running False` AND no `g61-sts-1`). PASS needs
  POST 201 && ord0 && latch && no breach && no read-fail && final;
  otherwise FAIL `inconclusive` by cause. Window/budget/case id unchanged;
  the 2026-11-30 run printed `OK G61 orderedready: ...`.
- e2e-gates (HISTORY — pre-closeout code face, 2026-11-30): all-gates
  (`/tmp/all-gates-review-fixes-final-20261130.log`, rc 0, gate dir
  `/tmp/init-pro-all-gates.SYUHyp/`, 22:52:55 -> 23:16:20) PASS, gates=11 rows=33
  fails=0 skips=0, tests 1984/0, golden 97/0 (G61 OK; `SKIP g24`), battery 22/22
  (soak-e2e 45 s smoke 7/7), coverage 46 suites / 319 cases / 0 uncovered, flag
  parity 32/32; fingerprint `57a3462e…` before = after (tested code window only).
  NOT clean (external sqlite in the host monitor); correctness evidence only.
  Case-level SKIPs g24 / R7 / F7/F8. The then-open items are historical: the clean
  10800 s soak was later the review-closeout r1 PASS (top; itself old-code-face
  history since the 2026-12-01c review-fix r2 — r2 clean soak PENDING then; superseded by the 2026-12-02 trial-closure face (top bullet)); real
  R7 / F7/F8 / two-node / GPU / INF6 / canary flip-back evidence remain absent.
- delivery-plane (T8.3, Q56): review blocker **R1** (2026-11-29; landed,
  verified in the R1/G61-round all-gates run — 1878/0, retention tests
  11 -> 17) —
  the newest-N retention added on 2026-11-28 had
  a flip-back hole: the reconcile sweeps a fresh LIST and then picks the
  current tag's Build (`latest_build_for_tag`) from the PRE-sweep list, so
  flipping back to a tag whose Build had fallen out of the newest 10
  (`dev` -> 10+ `prod` -> `dev`) let the sweep delete the very Build the
  pass was about to promote (`Succeeded`: dangling `status.lastBuild`) or
  hold (`Failed`: re-minted on the next pass). Fix in `pipeline/mod.rs`: a
  NON-converged pass passes that same `latest_build_for_tag` result to
  `retention::sweep` as `protected`; `retention_plan` spares it inside the
  oldest-first stale prefix. Inside the newest 10 the plan is unchanged;
  older, the newest 10 + exactly this one survive — bound `retain + 1 =
  11`, never unbounded. Active Builds / owner filtering / the 64-per-pass
  cap / DELETE error semantics and the `history_key` 4-tuple order are
  unchanged. A `Failed` Build stays protected for as long as the spec
  stays on its tag (observedTag never advances; no auto-rebuild) and is
  released on a tag change; a `Succeeded` promote converges the pipeline
  and the NEXT pass resumes the plain newest-10, so the historical
  `lastBuild` is reclaimable later (not permanent). The canary path shares
  the protection computation (no new canary reconcile run evidence; the
  R1/G61 run adds no canary-specific flip-back dynamic evidence either,
  nor does the 2026-11-30 run). New
  test code, executed green in that run (controllers 227/0): `retention/tests/plan_tests.rs` (protected
  inside/outside/middle of newest-N, identity, persistent Failed
  protection; a 15/16 count error found in static review is fixed) and
  `retention/tests/flip_tests.rs` (214 lines, real `EmbeddedStorage` +
  `reconcile`: Succeeded/Failed flip-back, no superfluous mint, next-pass /
  tag-change release). Pre-existing residue registered, NOT fixed at the
  time (FIXED 2026-11-30, see the delivery-plane entry above): a
  non-converged pipeline that owns a Build in an unknown phase is still
  blocked by the in-flight mirror (DL11 only fixed the converged branch).
- e2e-gates / golden (T0.6, T3.1b): review blocker **G61** (2026-11-29;
  landed, verified in the R1/G61-round all-gates run — golden 97/0, G61 OK
  under the latch) — `workloads.sh` G61 could pass vacuously:
  the PASS condition `POST 201 && ordinal-0 pod exists && no g61-sts-1` is
  also met by a Pending `g61-sts-0` with no sandbox (object existence is
  not liveness evidence). New `WL61_NEVER_READY` latch: PASS additionally
  requires an observed wl_pods line `g61-sts-0 Running False ` within the
  unchanged 20 s window; otherwise FAIL `inconclusive` with the
  server/agent log paths. POST / status GET / DELETE use `--max-time 10`,
  the POST is `|| true` so a timeout reaches diagnostics instead of
  skipping cleanup. The 20 s window and the ordinal-1 breach assertion were
  NOT loosened; case id unchanged. The R1/G61 all-gates run (`e2e-gates`
  2026-11-29 entry below) re-ran golden: 97 OK / 0 FAIL with `OK G61 ...
  (T3.1b, real stack)` printed only after the latch fired; the v6 97/0
  further below predates the latch. (apiserver residue registered in
  `plan/01-api.md`, not fixed at the time (FIXED 2026-11-30, see the
  apiserver entry above): the generic `item::do_patch`
  conflict replay does not cover the single-CAS `node_status.rs` route.)
  Verification posture for both blockers: **verified** — the R1/G61-round
  isolated all-gates run is RESULT PASS (gates=11 rows=33 fails=0 skips=0, tests
  1878/0, golden 97/0 incl. G61 OK). The host was NOT quiet (external
  `/root/opencoder` cargo/rustc in 37 of 49 monitor windows), so this is
  correctness evidence only — not clean/perf/long-run evidence, the 45 s
  soak is gate smoke, and the 10800 s RSS defect stayed OPEN at that time
  (no final long-run GO then; true before the 2026-12-01 clean-r4 PASS, HISTORY
  bullet above; the review-closeout r1 soak PASS top bullet is itself old-code-face history since the 2026-12-01c review-fix r2 -- r2 clean soak PENDING then; superseded by the 2026-12-02 trial-closure face (top bullet); acceptance blocker only). An earlier attempt the same day
  (`/tmp/all-gates-r1-g61-20261129.log`, 18:23:33 -> 19:00:45, rc=1) had
  tests/golden/battery green but FAILED only clippy on one unused `sp` in a
  controllers lib test — a FAIL diagnostic, fixed, then re-run.
- agent-sandbox (T7.7, Q63): non-sprint post-review follow-up (2026-11-29;
  as-built only, no Decision/lock change) — **hardened readiness is routed
  per record**: the run loop's gate no longer depends on the legacy
  `cfg.runner_bin` alone (`runner_available` = legacy runner OR
  `hardened_stack_ready`), and the `RunnerMissing` shortcut is skipped for
  records the hardened branch owns (`agents.rs::hardened_branch_owns`:
  non-null `spec.sandbox`, malformed included, or a mandating node). A
  `spec.sandbox` Agent on a node with NO runner is `Pending/
  SandboxUnavailable` (never a bogus `RunnerMissing`), a sandbox-less
  legacy Agent on a mandating node stays `Pending/SandboxRequired`, a
  malformed sandbox surfaces `SandboxSpecInvalid`, and plain legacy Agents
  are unchanged. `session_id_from_stderr` (shared by the legacy and the
  hardened path) accepts only `[A-Za-z0-9_.-]{1,64}` — anything else
  yields NO session id instead of entering the condition message. A
  partially set `INIT_PRO_AGENT_BROKER_*` triple is still ignored
  (fail-closed) but now warns once, naming only the missing variable names
  (never values). sandbox-e2e harness: every agent is spawned with the
  whole reserved `INIT_PRO_AGENT_*` family `env -u`-stripped; new node a7
  (no legacy runner, no hardened runner, no sandbox config) carries the SA6
  premise assertion; SA5/SA9e credential canaries now also sweep the Agent
  status objects and `server.log`. sandbox-e2e 38/0 (v6).
- agent (T7.1, Q35/Q37): same post-review batch — the session-id validator
  above also governs the legacy opencoder path's `Completed` message
  (`agent_objects.rs::valid_session_id`).
- delivery (T8.3, Q56): post-review as-built — `plan::history_key` is now a
  4-tuple `creationTimestamp -> numeric resourceVersion -> name -> raw RV
  string`: a non-numeric RV used to collapse to `unwrap_or(0)` and tie;
  the raw string is the deterministic last resort. Promote
  (`latest_build_for_tag`) and retention share the one key.
- e2e-gates (HISTORY — R1/G61-round evidence, 2026-11-29): all-gates
  (`/tmp/all-gates-r1-g61-final-20261129.log`, rc 0, gate dir
  `/tmp/init-pro-all-gates.tIwMiG/`, 19:18:53 -> 19:42:58) PASS,
  gates=11 rows=33 fails=0 skips=0, tests 1878/0, golden 97/0 with G61 OK
  under the `WL61_NEVER_READY` latch, sandbox 38/0, delivery DL1-DL11,
  battery 22/22 (flannel 10/0 SKIP F7/F8; registry 7/0 + SKIP R7),
  coverage 46 suites / 319 cases, flag parity 32/32; fingerprint
  `6aa838f7…` before = after. NOT clean (external cargo/rustc in 37 of 49
  monitor windows); correctness evidence only. The soak row is the 45 s
  gate smoke; no clean 10800 s soak then (the historical r4 and the
  review-closeout r1 PASS are above -- itself old-code-face history since the 2026-12-01c review-fix r2, r2 clean soak PENDING then; superseded by the 2026-12-02 trial-closure face (top bullet)), r3 stays a contaminated diagnostic FAIL; no
  real R7 / F7/F8 / acceptance-2node / real GPU / INF6.
- e2e-gates (HISTORY — post-review v6 evidence, 2026-11-29): all-gates on
  the post-review tree (`/tmp/all-gates-post-review-final-v6.log`, gate dir
  `/tmp/init-pro-all-gates.wIEcQ4/`) PASS, gates=11 rows=33 fails=0
  skips=0, tests 1872/0, golden 97/0, sandbox 38/0, coverage 46 suites /
  319 cases; fingerprint `eeb5636e…` before = after. One monitor window saw
  an external `cargo check` — a green gate, not a clean long-run proof.
  Case-level SKIPs unchanged (g24 / R7 / F7/F8). An independent R7
  (`/tmp/registry-e2e-r7-final.log`) passed 8/0/0 with a real `crictl pull`
  over the system containerd socket (R7 is still SKIP inside the v6
  battery). Test-fixture hardening only: `nfs_mount.rs` test dirs claimed
  atomically; golden G23/G30 teardowns use bounded `SIGKILL` + `wait` — no
  assertion or timeout loosened. All entries below describe earlier code
  faces.
- soak (long-run; `e2e/README.md` soak section): 10800 s normal-speed
  **r3** (`/tmp/soak-post-review-10800-r3.log`, 10:05:43 -> 13:06:45,
  rc=1, 10861 s) ran to completion but CONTAMINATED (external host
  cargo/rustc in 139 of 327 monitor windows, end load 84/118/167) and
  FAILED overall — a diagnostic, not an acceptance: SK2 FAIL 6369
  iterations / ERRS=208 (000s and cascading 404s, not attributed under
  contamination), SK6 FAIL exit=-1 after 21 s (first instance SIGTERM at
  13:06:04, no drain line), SK3 PASS 49M/113M/88M over 360 samples with
  two sawtooth drops (96->80 @2529 s, 113->54 @5342 s) — does NOT close
  the RSS defect (the clean 2026-11-28 10800 s run is still 6/7 with SK3
  FAIL 53/217/200M). r1/r2 were aborted on sight of external compilers.
  The clean 10800 s acceptance was still blocked / not obtained at that
  time and code face (true before the 2026-12-01 clean-r4 PASS 7/7, HISTORY
  bullet above; the review-closeout r1 soak PASS top bullet -- itself old-code-face history since the 2026-12-01c review-fix r2, r2 clean soak PENDING then; superseded by the 2026-12-02 trial-closure face (top bullet) -- closed ONLY this acceptance blocker -- no heap root-cause
  fix); the R1/G61 all-gates and the 2026-11-30 all-gates each ran only
  the 45 s gate smoke and did not change this).

- agent-sandbox (T7.7, Q63): non-sprint follow-up (2026-11-28) — **D8
  provider bridge landed**: the hardened `agent-runner` runs a real LLM
  session only through the per-attempt Unix-socket broker (`crates/agent`
  `broker_client.rs`/`broker_decode.rs`; `{"op","payload"}` frame per
  operation, chat.completion JSON or SSE decoded into the direct client's
  `LlmEvent` stream); a missing `INIT_PRO_AGENT_BROKER` is exit 7 BEFORE
  the workspace config is read, with no direct `ChatClient`/`api_key`
  fallback. Node side (`agent_broker.rs` + `agent_broker_http.rs`): the
  broker performs the loopback HTTP upstream call and injects the
  credential upstream only; the upstream authority must be a loopback IP
  literal or exact `localhost`; the broker that performs the network call
  serves only operator allowlist ∩ Agent `providerOperations`
  (`narrow_to_policy`); socket names keep the uid tail under the
  `sun_path` budget. Staging: the runner's ELF interpreter/`DT_NEEDED`
  closure (`agent_sandbox_elf.rs`) and the executed policy bytes (0444) go
  into the attempt-private rootfs; the workspace `.init-pro` is treated as
  attacker-controlled (`agent_sandbox_workspace.rs`: `O_NOFOLLOW`/
  `create_new`/fd `fchmod`, sticky workspace root). sandbox-e2e SA9a-SA9h
  (37/0 isolated). Boundary unchanged: loopback-only upstream (a remote
  provider needs a node-side egress proxy, not built).
- agent (T7.1, Q35/Q37): non-sprint follow-up (2026-11-28) — status
  write-back returns `PatchOutcome {Applied, Deduped, Failed}`: the dedupe
  cache is confirmed only by a 2xx PATCH (a rejected/failed PATCH is
  resent next pass instead of being silenced forever); `RunnerMissing` is
  marked reported only after a confirmed write. The legacy runner command
  (`legacy_command`) strips every `INIT_PRO_*` node operator/broker env var
  (user provider env and PATH/HOME still inherited). agent-exec-e2e moves
  to a four-agent topology: a bounded 120 s happy-path executor and a
  dedicated 3 s G4 timeout executor (9/0). Remaining F4 candidates
  (`killers` name-key race, unbounded write-back cache) are NOT fixed.
- apiserver (T1.2): non-sprint follow-up (2026-11-28) — PATCH optimistic
  conflict replay (`patch_conflict.rs`): a patch with no explicit
  `metadata.resourceVersion` precondition and replayable semantics is
  re-read and replayed after a CAS Conflict, at most 5 times (then 409);
  explicit RV / SSA return 409 directly on a CAS Conflict and never replay
  (a matching precondition still writes); JSON-Patch `test` on the RV compares the
  GET-projected `current.mod_revision`; wire-only RV is stripped before the
  raw write; an invalid RV is 400 Invalid before any read/write.
- controllers (T3.1): non-sprint follow-up (2026-11-28) — informer re-WATCH
  start is `max(own max RV, cluster revision + 1)` read before every LIST
  (a silent prefix no longer spins on `Compacted` after the watermark
  passes it); GC authority is per owner kind (`Caches::is_authoritative`,
  `ObjectStore::detached()`): a plane without a reflector
  (`--disable-pipeline`) is never authoritative, so its Build/canary
  dependents are not reaped while every other owner kind keeps collecting.
- delivery-plane (T8.3): non-sprint follow-up (2026-11-28) — bounded
  terminal-`Build` history per ServicePipeline (`pipeline/retention.rs`:
  newest 10, active Builds never reclaimed, chronological
  creationTimestamp → numeric RV → name -- the apiserver stamps no
  creationTimestamp today, so the effective key is the terminal write's
  numeric RV, then name; paused / deleting / abort pipelines skip the
  sweep, <= 64 deletes per pass, riding the
  ordinary reconcile); the converged short-circuit now precedes the
  in-flight mirror (a stray Holding Build no longer flips `Promoted` back
  to `Building`). delivery-e2e DL11.
- e2e-gates / golden (T0.6): non-sprint follow-up (2026-11-28) — registry
  grows to 46 suites / **319** case ids (SA9a-SA9h, DL11); golden G61's
  OrderedReady probe is deterministic (pause container + explicit
  never-ready readinessProbe), G26/G30 wait for bounded CRI convergence
  before drain; pod-env/probe e2e tolerate a clean host / netns without
  `cni0`;
  `KEEP_LOGS=1` also keeps the agent-exec / builtin-image temp dirs;
  `scripts/lib/fake-openai.py` gains `--require-auth`/`--log`/`--delay`.
  Isolated all-gates v4 (fresh net/mount/pid namespace, NOT host network):
  RESULT PASS, gates=11 rows=33 fails=0 skips=0, tests 1859/0, golden 97 OK
  assertion lines / 0 FAIL over 89 distinct G ids, battery 8.1-8.22 all
  PASS (R7 `crictl not on PATH` and F7/F8 two-node are registered
  case-level SKIPs). The 10800 s RSS defect stayed OPEN at that time (true
  before the 2026-12-01 clean-r4 PASS, HISTORY bullet above; the review-closeout r1 soak PASS top bullet -- itself old-code-face history since the 2026-12-01c review-fix r2, r2 clean soak PENDING then; superseded by the 2026-12-02 trial-closure face (top bullet) -- closed this acceptance blocker only); a
  passing 45 s soak row is a gate smoke test only. A separate 1200 s high-rate run
  on the final working tree (`SOAK_ITER_SLEEP=0.02 SOAK_WATCH=1`, same isolation,
  `/tmp/soak-final-code-1200.log`) PASSed SK1-SK7 (3761 iterations, ERRS=0, RSS
  67M -> 140M peak, restart survival observedTag=b3751) -- a diagnostic profile,
  NOT 10800 s normal-speed evidence; the 10800 s re-run was still required at that
  time and has since been satisfied by the 2026-12-01 clean-r4 PASS (HISTORY bullet above; the review-closeout r1 soak PASS top bullet is itself old-code-face history since the 2026-12-01c review-fix r2, r2 clean soak PENDING then; superseded by the 2026-12-02 trial-closure face (top bullet)); a
  heap profile remains untaken / root cause unclaimed (CHANGELOG same-day entry).
- builtin-engine (T4.13 I6): non-sprint follow-up (2026-11-28) — I6 gets
  diagnostics ONLY (max observed restartCount, both Pod statuses, first
  HTTP body, `KEEP_LOGS`); the 30 s bound and `restartCount >= 2` verdict
  are unchanged and the intermittent root cause is NOT proven fixed.
- e2e-gates (registry + coverage gate + battery; `e2e/README.md` "Case
  registry"): long-run sweep P-E (2026-11-26; T0.6/T8.4) — `e2e/cases.toml`
  + `e2e/cases.d/*.toml` register every verification script (46 suites /
  310 case ids at the time — 319 since the 2026-11-28 follow-up: 22 battery,
  15 golden shards, ci/manual/gate/tool kinds)
  with TODO coverage and exemptions; `scripts/e2e-coverage.sh` (all-gates
  gate 9) checks registry <-> BATTERY parity, done-TODO coverage (35
  covered / 2 weak-only / 6 exempt / 0 uncovered) and, with `--logs`, that
  every declared case id appears in the gate log. BATTERY grows to 22
  (+delivery-e2e, probe-e2e, pod-env-e2e, inference-fake-e2e, soak-e2e at
  `SOAK_SECONDS=45`); failed scripts are handed to gate 9 via
  `E2E_FAILED_SCRIPTS`; CI runs the structural check.
- apiserver: long-run sweep P-D/P-E/P-F (2026-11-26; T1.2/T4.5) — A1 LIST
  sorts by storage key before slicing a key cursor; A7 the whole router
  is wrapped in a 1800 s request timeout (504) and a 1024 in-flight cap
  with load-shed (503), errors as `metav1.Status`; A8 the tunnel registry
  no longer inserts a node entry before the token check and forgets a
  Node's tunnel state on Node delete; E/F fix: watch `timeoutSeconds` is
  honoured server-side (capped at `MAX_WATCH_SECONDS` 3600).
- controllers: long-run sweep P-D (2026-11-26; T3.1) — A2 node_cidr `/0`
  no longer panics (`u32::MAX << 32`) nor wraps the exclusive end bound;
  A3 PVCs leave the GC sweep universe (`DEPENDENT_KINDS` 9, upstream
  Retain); A4 owner identity compares the uid; A5 an aborted worker set
  releases its in-flight keys (`WorkQueue::reset_processing`,
  `release_inflight`); A6 informer re-LIST backs off 50 ms doubling to 5 s.
- registry: long-run sweep P-D (2026-11-26; T6.3) — B1 index children
  referenced by digest only are cascaded on manifest DELETE and by tag
  retention (`delete_with_children`, `prune_index_children`, depth 3); B2
  a referenced blob answers DELETE with 409 `BLOB_REFERENCED`.
- delivery-plane: long-run sweep P-D/P-E/P-F (2026-11-26; T8.3/T8.5) — B3
  executor output is streamed and capped (last 256 KiB per stream); B4
  `pipeline/scratch.rs` sweeps leaked scratch dirs (24 h TTL, 10 min
  cadence). Found by the new e2e/soak runs and fixed: `latest_build_for_tag`
  picks the newest Build of the SAME tag (name-order `b9` > `b10` stormed
  ~34 Builds/s); `hold_failure` requires `phase == Failed` (a Build stamped
  at creation stuck the pipeline in Building); canary failure status follows
  the same rule. `scripts/delivery-e2e.sh` (DL1-DL10, real server + fake
  docker shim) and `scripts/soak-e2e.sh` (SK1-SK7) join the battery.
- router-data-plane: long-run sweep P-D (2026-11-26; T5.4) — G1 connection
  hygiene (`JoinSet`, cap 4096, header read timeout 30 s, rate-limited
  at-cap warn, 2 s drain grace); G2 nodePort/ClusterIP bind failures are
  logged with their cause and retried every 5 s.
- storage-layer: long-run sweep P-D (2026-11-26; T2.3) — G3 LIST / watch
  replay / compaction range scans run under `spawn_blocking`
  (`rdb_backend/scan.rs`).
- kubelet: long-run sweep P-D (2026-11-26; T4.2/T4.8) — K1 `.tmp-<hex>-<pid>`
  unpack staging dirs are invisible to GC/pressure sweeps; K2 GC + usage
  walks off the async workers; K3 manifest pull cap 4 MiB; K4 in-flight
  pull lock table is `Weak`-bounded; K7 body read byte cap + hex
  chunk-size; K9 probe knobs clamped >= 1; K10 re-LIST backoff
  (`watch_backoff.rs`, 500 ms to 5 min); C6 agent-exit kubelet drain 20 s.
- builtin-engine: long-run sweep P-D (2026-11-26; T4.11/T4.12/T4.13/T7.2) —
  C1 boot probe reaps on the blocking pool with bounded waits; C5 every
  `engine serve` exit path removes the socket and pause rootfs; K5 an
  engine that never binds is killed + reaped (5 s); K6 vendor GPU CLI
  probes run under a 3 s budget with `kill_on_drop`.
- containerd-runtime: long-run sweep P-D (2026-11-26; T4.1) — C2 the temp
  containerd config is created `O_EXCL` 0600 with a nonce retry.
- anyhome-pod-mounts: long-run sweep P-D (2026-11-26; T7.4) — C3 FSMap
  relist skips a child that raced away; C4 keeper beat I/O on the blocking
  pool; K8 NFS helper execs bounded at 30 s with `kill_on_drop`.
- registry: long-run sweep P-A/P-B (2026-11-26, non-sprint; T6.3/T8.1) —
  A1 (commit 13e26a2) streamed `docker save` import: `tarstream.rs` stages
  each layer to disk with hash-while-copy (256 KiB window, gzip/zstd
  sniff) so peak RSS no longer scales with image size; `ImportLimits`
  (default 8 GiB image / 4 MiB metadata, `INIT_PRO_PIPELINE_MAX_IMAGE_BYTES`
  wired through `PipelineConfig`); `BlobBody::File` streams push PATCH
  bodies from disk and re-verifies the staged digest. B7 push-client
  deadlines: whole-push `PUSH_TIMEOUT` 120 s, `CONNECT_TIMEOUT` 5 s,
  `MAX_RESPONSE_BYTES` 32 MiB. B9 upload hygiene: a failed PATCH unlinks
  its partial staging file; `sweep_stale_uploads` (3600 s, <=1024 entries
  per pass) runs at boot and on every retention pass.
- controllers: long-run sweep P-A/P-B (2026-11-26; T3.1) — A2 GC
  cache-sync gate (`ObjectStore` records informer sync; `gc::sweep` refuses
  to run until every owner cache has LISTed; the runner GC backstop waits
  for sync before its first tick — cold-start mass-delete regression
  test). A3 supervised reconcile (a panic is contained, logged and the key
  requeued). B4 Endpoints objects carry a `controller: true` Service
  ownerReference (existing objects adopted on update, foreign refs
  preserved). B5 `DRAIN_KINDS` (25 entries) cross-validated against the
  registry's served namespaced kinds (`drain_table_covers_every_served_
  namespaced_kind`).
- delivery-plane: long-run sweep P-B (2026-11-26; T8.3/T8.5) — B8 host
  image retention: `prune_before_build` keeps the newest
  `BUILD_IMAGE_RETENTION` (3) `init-pro.pipeline`-labelled images,
  `prune_after_push` drops the just-built image unless it is the promoted
  one. B10 push transport failures are retryable (`PushError::Io`,
  `MAX_PUSH_RETRIES` 5 via `status.pushRetries`, Failed only at the cap);
  canary writes a given failure to status once (`failure_recorded`);
  server drain stops the controller-manager first and joins it last.
- storage-layer: long-run sweep P-B (2026-11-26; T2.3) — B3 production
  compaction: `rdb_backend/compaction.rs` (`compaction_plan`,
  `compact_retaining`, `DEFAULT_RETAIN` 1000); the server runs it every
  `COMPACTION_INTERVAL` 300 s for `rdb://` only (`storage_dsn.rs`
  `spawn_compaction`, joined by the server-plane drain). Before, the
  mechanism (`watch::compact` + `StorageBackend::compact`) had no
  production caller, so `log/<rev>` grew forever; the pre-existing
  `StorageError::Compacted` (etcd `ErrCompacted` / 410) answer for a watch
  starting below the watermark is unchanged and now documented.
- router-data-plane: long-run sweep P-B (2026-11-26; T5.4) — B6 change
  detection: the compiled gateway config is fingerprinted and an
  `ApplyLedger` records the serving generation; `FoldOutcome::
  {Unchanged,Applied,Failed}` — unchanged folds skip compile + hot reload,
  a failed apply keeps the last good generation and retries next fold.
- kubelet: long-run sweep P-B/P-C (2026-11-26; T4.2) — B2 node-status
  write amplification: `node_status.rs` `StatusGate` PUTs only on a
  semantic change, clock-only changes at most every
  `STATUS_REFRESH_FLOOR` 300 s, transition timestamps carried over. C2
  bounded waits: `drain.rs` `join_bounded` (10 s, `DrainOutcome`), `http/`
  body reads under a 30 s per-read deadline, image pulls under a 10 min
  `PULL_DEADLINE`. C3 disk-pressure image GC (`image_gc.rs`,
  `engine/image/disk.rs`, `engine/backend/pressure.rs`: Pressure <10% or
  <2 GiB, Critical <5% or <1 GiB, 10 min grace, at most 4 oldest unused
  refs per Critical pass; `CriBackend::image_gc` default no-op). C4 pod
  delete now removes `<log-root>/<uid>` too (`cleanup_volumes`) and
  `log_retention.rs` sweeps 7-day-old log date dirs. `http.rs` split into
  `http/{mod,body,client}.rs` at the size cap.
- agent / kubelet: long-run sweep P-C (2026-11-26; T7.7) — C5/C14 + H1-H6
  attempt lifecycle: `TeardownBudget` (drain 5 s / bye 1 s / reap 5 s) and
  an `Attempt` Drop guard that kills + reaps; per-attempt dirs
  (`attempt_dir`, boot `sweep_stale_attempt_dirs`); `retry_delay` 500 ms
  doubling to a 5 min cap; `agents.rs` `SlotGuard`/`PendingBackoff` (a
  pending Agent is no longer re-spun every loop); engine log capped at
  1 MiB; engine stdin is piped and `--exit-on-stdin-eof` makes the engine
  exit when its kubelet dies (no orphans). C6 exec children run in their
  own process group (`kill_group`), output tails capped at 64 KiB. C7
  broker: fatal accept errors classified, 50 ms accept retry, 10 s read /
  5 s write / 3 s upstream-connect timeouts.
- containerd-runtime: long-run sweep P-C (2026-11-26; T4.1) — C12
  `supervisor.rs` `spawn_error_is_fatal` (NotFound / PermissionDenied /
  InvalidInput -> `SuperviseExit::FatalSpawn`, no infinite retry on a
  broken bundle); C13 `cri.rs` `bounded_output` (`kill_on_drop`) bounds
  every `ctr` call.
- builtin-engine: long-run sweep P-C (2026-11-26; T4.11) — C1 `unpack.rs`
  `guard_ancestors` symlink-traversal guard; C11 `PartGuard` removes
  half-written `part-` files on every exit path (incl. panic) plus a boot
  `sweep_part_files`; C9 `engine/session.rs` `LogSink` degrades instead of
  killing the session when a log write fails; `engine serve
  --exit-on-stdin-eof` (`StdinTie`); C10 `nsrun/child.rs` re-arms
  PR_SET_PDEATHSIG as the last pre-exec step and `parent_gate` exits 124
  without exec'ing when the parent is already gone.
- multicall-cli / anyhome / apiserver: long-run sweep P-B/P-C
  (2026-11-26; T4.3/T7.4/T0.3) — C8 flannel is a supervised restart loop
  (250 ms doubling to 5 s, streak reset after a 30 s stable run); the
  condition keeper sets `NetworkUnavailable=True (FlannelExited)` while
  down and clears it on recovery (5 s period, 30 s after 3 failures);
  `stage.rs` prunes stale flannel bundles; flannel and anyhome drains are
  bounded at 10 s. B11 an apiserver serve error triggers the server's
  drain and a non-zero exit. B12 `infra/signal.rs`: a second SIGTERM/SIGINT
  during drain exits 130 immediately.
- router-data-plane / cli: S41 slice (2026-11-25, non-sprint; T5.5) —
  `server --ingress-listen <addr:port>` (env `INIT_PRO_INGRESS_LISTEN`)
  wires `ServerCmd.ingress_listen` → `ServerBind` →
  `NodePortConfig.ingress_listen`, so `init-pro server` starts the
  openrusty Ingress gateway (host exact-match x path routes compiled from
  networking.k8s.io/v1 Ingress + live Endpoints) instead of always running
  with `NodePortConfig::default()` (`ingress_listen: None`). Default OFF;
  init-pro extension flag (not in the k3s noop table —
  `--disable-proxy-tunnel` precedent; parity `live_help t55-ingress`);
  Table B fatal with `--disable-kube-proxy` (gateway rides the
  nodeport-plane thread); malformed addr fatal; bind failure only WARNs
  and disables the gateway. Clears the Sprint 25 "ingress_listen CLI flag
  unwired" debt. Tests 1511 → 1514. Deployed (release build) on the
  2-node cluster: node02 `--ingress-listen 0.0.0.0:80`, Ingress
  `default/code-grapher` routed by Host — details in the CHANGELOG Slice
  entry. Follow-up: golden G70–G72 with-flag variant + verdict ledger.
- builtin-hostroot: Sprint 44 (2026-11-19) — T4.14 host-rootfs default
  (**Q55**): `--builtin-rootfs host|image` (default **host**; env
  `INIT_PRO_BUILTIN_ROOTFS`) — host mode runs containers on the host
  rootfs (NEWNS mount table is the only visibility boundary); root
  resolution = absolute dir -> staged `<data>/engine/images/<name>` ->
  legacy `<data>/images/<name>` -> actionable error. Annotations:
  `init-pro.io/host-mounts` (`container-path=host-path[:ro|:rw]`,
  Q43-shaped; collision with volumeMounts blocks the pod's creates) and
  `init-pro.io/rootfs: image` (one-shot pull under a host engine). Image
  chain (Q53/Q54) demoted to explicit opt-in. Known limit: rootfs=`/`
  literal unsupported (nsrun pre-pivot sysfs EBUSY — read-only host tree
  via fabricated rootfs + `/host=/:ro`). New `kubelet/src/
  {engine/rootfs.rs,host_mounts.rs}`; nsrun zero-code (ns set locked).
  e2e `scripts/builtin-hostroot-e2e.sh` H1-H8 (battery 8.14; H8 reruns
  I1-I8 under `--builtin-rootfs image`). Net-machine hardening: dynamic
  `HTTPD_PORT` (Q52 host-netns binds are global) + dynamic
  `--kubelet-port` in `scripts/lib/builtin-image-lib.sh` (concurrent
  batteries no longer collide on 10250; apiserver pod_io follows the
  node annotation) + I6 conflict assertion via restartCount growth
  (Always keeps phase flickering Running/Pending — phase stability is
  not evidence). Tests 1211 -> 1220; all-gates PASS (0 fail, 2 SKIP).
- delivery-plane: Sprint 45 (2026-11-19) — T8.1-T8.4 (**Q56/Q57** locked,
  Q58 draft): (a) T8.1 containerd certs.d `hosts.toml` plain-HTTP trust
  + registry V2 push client (`registry/src/client.rs`, `tests/
  push_client.rs`) + `docker save` importer (`tarimg.rs`); (b) T8.2
  **TrafficSplit** (`ts`, Q57) folded into the router NodePort plane —
  per-endpoint weights x100 + deterministic remainder, zero-weight
  backends dropped, hot reload; (c) T8.3 **ServicePipeline/Build**
  embedded CI/CD (Q56, default-on `--disable-pipeline`): one immutable
  Build per tag transition, host docker executor pushes through the
  embedded registry, full-object CAS status; (d) T8.4 in-process
  pipeline e2e (real registry v2 + fake docker shim). Cards: registry,
  router-data-plane; spec `plans/init-pro/plan/08-delivery.md`.
  Tests 1140 -> 1220 (+80); clippy 0.
- builtin-image: Sprints 42-43 (2026-11-18) — T4.13 image storage chain
  complete: Q52 Pod networking = host-netns share (`--host-netns`/
  `--netns` mutual exclusion); Q53 shared content-addressed layers +
  per-container overlayfs views (`views/<id>/{upper,work,merged}`,
  fused-copy fallback) with both whiteout semantics; Q54 tar+flate2+
  zstd deps. Launch truth = image config (entrypoint/cmd/env/user/
  workingdir merge under the CRI request, `spec.rs merge_launch`);
  single-flight pulls with per-blob digest verify; quota soft-cap
  `--builtin-image-quota`; startup GC + ref-counted remove_image.
  e2e `scripts/builtin-image-e2e.sh` I1-I8 (registry-v2 push via
  python3-fabricated images).
- builtin-selection: Sprints 38-41 (2026-11-17/18) — T4.12 P2/P3:
  `--container-engine builtin|containerd` real selection (Q51 probe:
  boot-probe fallback with warn), `kubelet::EngineBackend` (CriBackend
  P2), exec relay two-level + pause-sandbox mode (Q49/Q50), CRI log
  files to date dirs. e2e E9-E11/B6-B13 + N1-N5; engine-selftest 26/0.
- anyhome-pod-mounts: Sprint 35 + 36b (2026-11-09/10) — T7.5 Pod-level
  anyhome annotation mounts (**Q43**): `init-pro.io/anyhome` (rw/ro) +
  `init-pro.io/anyhome-mounts` (multi-path) on any Pod default to NFS
  volumes+mounts via `apiserver/src/pod_workspace.rs::prepare` —
  injected uniformly at create/apply/replace (36b: a stale-manifest PUT
  replace no longer strips injected volumes); invalid values 422;
  `--disable-anyhome` stays fully lazy (byte-identical, no validation).
  36b hardening: `resolve_volume_name` disambiguates sanitize-collision
  paths (`/A_B` + `/a-b` once silently shared the first volume's server
  path) — same-nfs-path alias (one volume, several mounts), A4-owned
  base binds without rename, else deterministic -2/-3 in annotation
  order; mount dedup per-mountPath only; identity guard fires only when
  an anyhome annotation is present. Keeper (`cli/src/anyhome_keeper.rs`)
  pre-creates `/pod/<ns>/<name>` dirs; kubelet unchanged (generic nfs
  volume + client-enforced readOnly). Tests 984 -> 991 (+5 unit +2
  wire); `scripts/anyhome-e2e.sh` 7/0 (A1/P2/K1 + P3/P4/P5); golden
  73/0.
- workflow-engine-extraction: Sprint 36 (2026-11-10) — Q42
  reference-style embedding for the last duplicated component: the
  argoproj.io typed model + workflow engine moved OUT to the pinned
  `link_repos/arust-workflow` (`workflow-model` + `workflow-engine`,
  8th link_repos pin @ 687ed325; 79 upstream tests, clippy clean).
  In-tree residue is thin adapters only: `api/src/argoproj.rs` (39-line
  re-export shim; Q10 JSON wire + fidelity fixtures byte-identical),
  `controllers/src/controllers/workflow_bridge.rs` (151-line `Kube`
  seam over the in-process Client with lossless
  Conflict/AlreadyExists/NotFound mapping) + 31/23-line
  workflow/cronworkflow adapters. Same sprint: router hot-reload REAL
  bug fix (`plugins_noop()` pointed at a missing dir — openrusty reload
  `discover` hard-fails, so every Ingress recompile on a fresh host
  404ed forever; dir now created on demand) + Q41 breakage wiring
  (`parse_service` ingress_ip, `disable_servicelb` -> ManagerConfig);
  any-home pin bump a1e2d9c -> 42b8d8e. Gates: 984/0, clippy zero,
  golden 73/0.
- servicelb: Sprint 35 (2026-11-09) — T4.3 Scope B / T5.6 embedded
  ServiceLB L4 (**Q41**), klipper-lb equivalent with zero external
  provider: `controllers/src/controllers/service_lb.rs` announces the
  VIP (explicit `spec.loadBalancerIP` else first Node InternalIP; a
  Service with non-empty `status.loadBalancer.ingress` is never
  rewritten — external MetalLB/cloud stays possible; CAS status write,
  lost CAS requeues; `--disable servicelb` removes it) +
  `router/src/servicelb.rs` raw-TCP L4 plane (one listener per
  vip:servicePort round-robin over ready Endpoints on a dedicated host
  thread; bind failure = announce-only with ONE warn per key;
  empty-backend accept = immediate FIN). NodePort plane admits
  LoadBalancer-type Services (an LB builds on NodePort). +13 tests (9
  announce reconciler, 3 L4 plane, 1 endpoints fold).

- registry: Sprint 34 (2026-11-06) — T6.3 hardening (**Q40**), no wire
  contract change: `api/` module split + test split (`v2_http.rs` /
  `v2_manifest.rs` / `support/`), manifest digest grammar gate (400
  `MANIFEST_INVALID` before any filesystem probe), streamed blob GET
  with explicit `Content-Length`, 10 s bounded drain (listener aborted
  on timeout), backtracking `*` matcher (`x*aa*a` matches `xaaa` —
  pinned tags can no longer be mis-pruned), delete-unknown -> 404
  `MANIFEST_UNKNOWN` (202 only when removed). 18 crate tests; e2e
  7/0/1 default with R7 real `crictl pull` proven separately (8/0/0,
  image `a19229a77077b`); parity 20/0.
- registry: Sprint 33 (2026-11-06) — T6.3 (**Q40**) embedded Docker
  Registry v2 image plane, default-on in `init-pro server`
  (`--registry-addr` default `127.0.0.1:15000`, `--disable-registry`):
  global sha256 blob CAS + per-repo manifests/tags under
  `<data-dir>/registry/`, full V2 push/pull surface (ping, catalog,
  tags/list, manifests with `Docker-Content-Digest`, blob
  GET/HEAD/DELETE, monolithic + resumable + mount uploads,
  referential validation), and per-repository newest-N tag retention
  (default 10) with `--registry-keep-tag` / hot-reloaded `keep.json`
  keep-forever patterns excluded from the count; delete-by-tag refused,
  delete-by-digest drops tags + GCs blobs. 15 crate tests +
  `scripts/registry-e2e.sh` (7/0/1 skip) + parity 20/0.
- build-bundling: Sprint 31 (2026-09-05) — T0.2b release closure,
  pin-clone (**Q38**): `link_repos.lock` TOML pin manifest
  (name/url/sha + path/patch/marker) for the 7 build path-dep repos —
  openrusty `4180ad3`, rdb `8de5dcc`, flannel-rust `76397b5`, opencoder
  `c1a1b2e`, any-home `a1e2d9c` (+ nested nfsserve `c00c361` carrying the
  AUTH_SYS identity patch via marker file), libsql `6f451a1` (the 7th pin
  was DISCOVERED: anyhome pulls libsql transitively). New
  `scripts/bootstrap-link-repos.sh`: clone + `checkout --detach <sha>` when
  missing, verify-only for dev checkouts, idempotent re-runs; CI and the
  Dockerfile run bootstrap right after checkout (fmt moved before it —
  cargo-fmt would walk foreign path-dep trees). Release posture: intranet
  h2c on openrusty `4180ad3`; TLS later = pin bump + forward adaptation in
  `gateway_config.rs` (P2-1). Cold-clone gate proven: fresh clone ->
  bootstrap -> build/test/clippy green, 973 passed / 0 failed.
- agent / kubelet: native Agent execution — Sprint 26 (2026-08-29, T7.1
  Phase A, **Q35**) + Sprint 30 (2026-08-31, Phase B, **Q37**): `Agent` is
  an init-pro.io/v1 first-class resource (`crates/api/src/agent.rs`; short
  names `agents`/`ag`) bound natively by the same scheduler
  filter/score/CAS loop as Pods; Workflow `template.agent` creates Agents
  directly (no Pod materialization). `crates/agent` is the pure
  `AgentSpec` -> opencoder `Config` seam (opencoder embedded as link_repos
  path deps; credentials env-resolved only, never in specs). `kubelet::agents`
  watch+execute loop runs a bound Agent as ONE opencoder CLI subprocess on
  its node (client-side `spec.nodeName` filtering, workspace via the
  anyhome plane, DELETE kills the child via `/proc/<pid>`) and merge-patches
  the status back (Pending -> Running -> Succeeded/Failed state machine);
  `scripts/agent-exec-e2e.sh` S1/S2+G1-G7 real-NFS e2e on a three-agent
  topology (executor / runnerless / loop-off; four agents since the
  2026-11-28 follow-up, which added a dedicated 3 s G4 timeout executor).
- anyhome: Sprint 27 (2026-08-30) — embedded first-class NFS memory
  service, T7.4 (**Q36**): default-on in `server` (`--disable-anyhome`,
  `--anyhome-addr` default 127.0.0.1:11111). `crates/cli/src/anyhome.rs`:
  nfsserve single-port NFSv3 + MOUNT + portmap over an in-memory tree,
  libsql-persisted at `<data-dir>/anyhome` (`/search` exact-match while
  the embedder is `DummyEmbedder`); `anyhome_keeper.rs` 15s keeper ensures
  `/workflow/<name>` per Workflow + `/agent/{id}` per workspace-annotated
  Agent (deletions ignored — GC needs an owner model);
  `crates/common/src/workspace.rs` is the path SSOT
  (`MOUNT_TARGET=/workspace`); workflow step pods get `/workspace`
  auto-mounted from `/workflow/<name>`. D1: the binary path must not link
  `agent` (duplicate libsql symbols). anyhome e2e 4/4.
- router-data-plane / storage-layer / multicall-cli / controllers /
  apiserver: Sprint 25 (2026-08-28) — link_repos wave, three substrates
  swapped to upstream Rust adopted as path deps (Q32/Q33/Q34). Router
  re-platformed onto the openrusty h2c gateway embedded in-process — the
  mlua/Lua plane (phase pipeline, `resty.*`, cosocket) and
  `scripts/router-coroutine-selftest.sh` are deleted; `networking.k8s.io/v1`
  Ingress + IngressClass are the first-class ingress resource (api models +
  discovery, golden **G31**, inventory G01-G31); the NodePort ServiceLB
  plane (Q28) and its 503-on-empty-Endpoints gate carry over to the
  openrusty plane (ST1-ST6 6/6). Datastore durable option is now
  `RdbStorage` on rdb/RocksDB via `--datastore-endpoint rdb://<path>`
  (kine-style append-only `log/` keys, fsync-ed WriteBatch;
  `crates/storage/src/sqlite/` + `tests/sqlite_storage.rs` deleted, libsql
  and mlua dropped from the manifests; **`sqlite://` answers `Unsupported`**
  — breaking DSN change; `tests/rdb_storage.rs` 26 contract + 4 durability +
  double-open; durability D1-D4 4/4). CNI is flannel-rust embedded in the
  agent (vxlan default): `flannel` multicall alias as CNI meta-plugin via
  the `<runtime>/aux/flannel` symlink, `10-flannel.conflist` + aux staging,
  node-cidr podCIDR reconciler from `--cluster-cidr` (default
  10.42.0.0/16), apiserver node `/status` subresource, 5s
  `NetworkUnavailable=False` keeper (debt: no status/conditions merge key),
  flags `--flannel-backend`/`--cluster-cidr`, `scripts/flannel-e2e.sh`
  F1-F5 5/5. Upstream wave 0: openrusty lib targets + `state::from_config`
  + `reload::apply_config` + `RouteConfig.host`; rdb `store` feature;
  flanneld `install_signal_handlers` (init-pro sets false, SIGTERM via
  infra::Shutdown). Workspace 852 passed / 0 failed; golden 39/39; clippy
  -D warnings 0. Debts: `NodePortConfig.ingress_listen` CLI flag unwired;
  flannel_keeper polling (status/conditions merge key).
- argo-workflows / controllers / api: T7.3 Argo adaptation, Scopes A-C
  (Sprint 21-23, 2026-08-25/26, **Q30**) — typed 1:1 port of upstream Argo
  Workflows v4 `v1alpha1` (`crates/api/src/argoproj/`, ~313 Go json tags,
  SSOT = `link_repos/argo-workflows`): `Workflow`/`CronWorkflow` are
  first-class built-ins (zero install) on the generic apiserver surface +
  built-in kubectl verbs. Scope B: in-process Workflow controller
  reconciles Workflow specs into real pods on the scheduler/kubelet path
  (+ terminal pod-phase ladder, `kubectl api-resources`/`api-versions`
  acceptance leg). Scope C: in-process Vixie-cron CronWorkflow controller
  (`cron_expr.rs` — 5-field, dom/dow either-semantics, `@every`,
  UTC-naive) submits child Workflows with ownerReference + GC cascade.
  T7.3 closed done; golden G27-G29.
- kubelet: T4.2 Scope B landed (Sprint 20, 2026-08-23) — HTTP probe
  engine (startup/readiness/liveness, liveness→restart), volumes
  (emptyDir + configMap/secret projection with FNV-1a fingerprint
  refresh), imagePullPolicy defaulting (Always/IfNotPresent/Never),
  PodSandboxConfig.hostname = pod name. Golden G26a–d (31/31);
  workspace 746.
- storage-layer / multicall-cli: Sprint 19 (2026-08-17) — durable storage, T2.3 → done, Layer 2 closed (**Q29**): `crates/storage/src/sqlite/` adds `SqliteStorage` on libsql 0.9 core-only (local-file; NO remote/replication/sync/tls compiled in; libsql is a hard requirement — rusqlite+spawn_blocking fallback explicitly rejected). Kine-style append-only `kv` event table (row `id` = global revision, key, value JSON TEXT, create_revision, prev_revision, deleted, explicit `version` — a COUNT-derived `version` shrank after compaction, fixed mid-sprint) + `meta` table (schema_version/revision/compact_revision); PRAGMAs WAL + synchronous=FULL + busy_timeout=5000ms; revision restored at open from max(meta.revision, MAX(kv.id)). CRUD+CAS in `BEGIN IMMEDIATE` tx; broadcast (cap 1024, WATCH_CAP parity) strictly post-COMMIT under one connection mutex; watch replay = `SELECT id >= start ORDER BY id` (survives restart); compact keeps latest-row-per-key, watermark persisted, watch at/below → `Compacted` (410 Gone). Contract parity: 26 embedded tests extracted to `tests/contract/` — 26 portable cases run against BOTH backends via `storage_contract!` (1 embedded-only history-eviction case stays; the 26th shared case is the post-review unrepresentable-start-revision pin); +5 file-backed durability tests +8 unit (incl. tx self-heal + failed-COMMIT pins). Post-review hardening: write/compact entry self-heals a leftover open transaction (`is_autocommit` + ROLLBACK) so an aborted write or failed COMMIT cannot poison the single connection until restart; replay clamps `Revision > i64::MAX` instead of wrapping negative (whole-log replay). cli: `--datastore-endpoint` wired — empty/None keeps `EmbeddedStorage` default (Q17 opt-in), `sqlite://<path>` → SqliteStorage, foreign schemes fatal (pure `classify_dsn`, +3 unit); `--kine-tls`/`datastore-*` stay noops (§C.6). Scripts: `local-up.sh` boots `sqlite://$DD/server/state.db`; NEW `durability-e2e.sh` D1–D4 (boot+seed / SIGTERM drain / restart with identical resourceVersions / revision continuity + watch replay + controller resync) in CI. +43 tests (674 → 717); Cargo.lock +31 packages (libsql core), caret-only. Default backend unchanged (sqlite-by-default NOT taken); etcd-gRPC client re-scoped to T3.4 (Q17 supersede note).
- router-data-plane / apiserver / controllers / kubelet: Sprint 18 (2026-08-17) — Service traffic end-to-end via the NodePort-only plane (**Q28**, T5.6 → in-progress): Router LIST→WATCH reflectors over services+endpoints on the shared storage `Arc` (`endpoints.rs`/`endpoints_watch.rs`) feed T5.4's `UpstreamResolver`; `nodeport.rs` runs one reverse-proxy listener per allocated nodePort (empty Endpoints → 503; listener retired on Service delete; re-target without restart); ON by default in the server, `--disable-kube-proxy` (pre-parsed noop until now, k3s parity) opts out. apiserver: Service `spec.type=ClusterIP` defaulting + lowest-free nodePort allocation in [30000,32767] per (protocol,port), explicit nodePort validation (422), collision heal via bounded CAS retry (`service.rs`). controllers: Endpoints emit the resolved targetPort (identity/numeric/named→containerPort/unresolvable→omit) and prefer real podIPs over the placeholder (tests split into `tests/endpoints.rs`). kubelet: podIP/podIPs + hostIP=127.0.0.1 from `crictl inspectp` (`runtime::cri_json::PodSandboxInspect`), node object gains InternalIP. Scripts: `local-up.sh` (one-command single-node cluster with node-Ready gate + clean teardown), `build-echo-image.sh` (deterministic offline echo OCI image; LOCAL=accepted-socket local addr=podIP is the per-replica discriminator since pod hostname is not plumbed through CRI yet), `service-traffic-e2e.sh` ST1–ST6 + `e2e/manifests/*.json` + `e2e/README.md` + CI step (SKIP-exit-0 without vendor bundle/cc, G24/G25 parity). Decision D: no ClusterIP dataplane (`--service-cidr` stays noop; LB VIPs/sessionAffinity/UDP/externalTrafficPolicy deferred). +43 tests (631 → 674): S1 +6 (runtime cri_json +3, kubelet status +3), S2 +8 (controllers lib +6, endpoints integration +2), S3 +16 (apiserver lib +9, service_nodeport +7), S4 +13 (router unit +9, nodeport_plane +4); S5/S6 scripts-only.
- kubelet: CREATED (T4.2 Scope A, Sprint 17, 2026-08-16) — new `crates/kubelet` (15th crate, dependency-light): `spawn(KubeletConfig, Arc<dyn CriBackend>, Shutdown) -> Vec<JoinHandle<()>>` running 3 tasks — (1) watch: own minimal HTTP/1.1 client + chunked framing, LIST+watch `/api/v1/pods`, desired map filtered by `spec.nodeName`; (2) sync: level-driven diff vs CRI snapshot → sandbox/container create/start/stop/remove, then status pass PUTting `pods/status` only on semantic change; (3) node: Node registration + kube-node-lease Lease heartbeat. Status model: phase Running/Pending, PodScheduled+Ready conditions, containerStatuses `cri://<id>`, restartCount = crictl attempt. CRI via runtime `CriCtl` backend (Q26 route B). Agent CLI spawns kubelet only for `http://` `--server` (https rejected, Q21), `--node-name` added, drain order kubelet → containerd → apiserver → controllers → scheduler; new apiserver subresource `PUT pods/status` (read-first, merges `.status` only, CAS on mod_revision). Airgap workload image (Q27): `scripts/build-pause-image.sh` (static pause + hand-assembled OCI layout → `init-pro.local/pause:0.1`, imported via staged `ctr`); runtime conflist now bridge+host-local 10.42.0.0/24 (CRI needs an eth0 IP, not loopback). +53 tests (incl. fake-CRI e2e over a real HTTP fake apiserver) → 631 workspace green; golden G25 (Running+Ready / restart w/ new id / delete → zero sandboxes; SKIPs without vendor bundle + cc).
- apiserver: FIXED (alongside T4.2) — pods/status + pods/binding CAS used the stale embedded `metadata.resourceVersion` instead of `mod_revision` (infinite 409 → pods never Ready); drain was unbounded (open watch streams hung SIGTERM >10 min, now 2 s DRAIN_GRACE in serve.rs).
- containerd-runtime: CREATED (T4.1 → done, Sprint 16, 2026-08-15) — `crates/runtime` (TOML v2 config templating w/ `INIT_PRO_SANDBOX_IMAGE`, idempotent SHA-256 staging + CNI loopback conflist, supervisor w/ socket-health gate, `base << restarts` backoff cap 5 s, STABLE_AFTER 30 s reset, SIGKILL+10 s drain, no SIGTERM per Q25); sticky `infra::Shutdown` (lost-wakeup fix, all consumers); agent CLI runtime-first drain; `init-pro crictl`/`ctr` pre-clap passthrough w/ endpoint injection; crictl v1.31.1 vendored. CRI client = crictl subprocess now, native gRPC behind explicit T4.2 trigger (Q26). +17 unit +2 integration (runtime), +5 multicall, +1 infra → 551 workspace green; golden G24 → 24/24 (sandbox-pull smoke SKIPs, registry-gated).
- scheduler: CREATED (T3.2 → done) — filter/score plugin framework on the controllers informer/workqueue + Lease election (Q23); 7 default filters (NodeName, cordon, TaintToleration, NodeAffinity incl. nodeSelector, PodAntiAffinity, ResourceFit with SI quantity math, VolumeBinding) + 3 scores; HTTP extender seam (upstream extenders wire shape, ignorable semantics); binding subresource in apiserver (201/404/409/422 parity); `--kube-scheduler-arg config=` wired + `--disable-scheduler`/`--disable-controller-manager` honored. Logical-node unbounded + log-once; Unschedulable write-if-changed with event/30 s requeue only. +26 unit +5 integration +4 binding tests → 526 workspace green; golden G22/G23 → 23/23.
- controllers: UPDATED (T3.1b, T3.1 → done) — Deployment rolling update (maxSurge/maxUnavailable + NewReplicaSetAvailable transitions), `kubectl rollout status` (Q21: pure evaluate + 250 ms poll, exit-code parity), StatefulSet (Q22: ordinal identity, per-ordinal PVC objects + ControllerRevisions), DaemonSet (Node-driven placement + status numbers), GC + namespace drain/finalize (Q20). Two bugs fixed: workqueue done/next hand-off race (keys could strand permanently) and apiserver PUT dropping `metadata.namespace` (desynced informer caches into no-op reconciles). +90 tests → 489; golden G18-G21 → 21/21.
- controllers: CREATED (T3.1a) — informer/workqueue framework + Lease+CAS leader election (Q18) + ReplicaSet/Deployment/Endpoints reconcilers, in-process `Client` transport over the shared storage `Arc` (Q19). 14 integration tests (incl. scale 1→3→1 convergence + quiesce gate); golden G16/G17 → 17/17. T3.1 → in-progress (T3.1a done); StatefulSet/DaemonSet/GC/rollout-status remain T3.1b.
- server-side-apply: CREATED (T1.2c) — SSA field-manager over the REST face. `crates/api/src/apply/` (field extraction by merge-key + merge/conflict/prune algorithm + managedFields round-trip) + `crates/apiserver/src/apply.rs` (PUT/PATCH dispatch on `application/apply-patch+yaml`, 201 create / 200 update / 409 conflict / `force` ownership steal). +15 tests (8 api + 7 apiserver); golden G13/G14 → 14/14. T1.2c deferred → done; T1.2 → done.
- storage-layer: CREATED. T2.1/T2.2 - `StorageBackend` trait +
  `EmbeddedStorage` (etcd-faithful revisions + CAS + broadcast watch) + 15
  integration tests. SSOT status table not yet updated to "done".
- router-data-plane: reached the M1 data plane (T5.4) - Ingress->route
  compiler, round-robin balancer, Rust reverse proxy, TLS termination /
  SNI, hot-reload seam. Completes Phase 1 (M0 + M1). `resty::*` + shared
  dicts (T5.3) and the phase pipeline + cosocket (T5.1/T5.2) preceded it.
- discovery-api: byte-correct over HTTP (T1.2a) on top of the T1.1
  resource model; golden conformance gate (T0.6) is 6/6 green.
- build-bundling: landed (T0.2) - pinned-artifact acquire + SHA-256 gate +
  zstd embed codegen + SPDX-2.3 SBOM + runtime `stage()`.
- multicall-cli: done (T0.1 + T0.4) - argv[0] dispatch + reexec peer
  stubs + k3s flag parity (wired / no-op / conflict rules).
ct rules).
