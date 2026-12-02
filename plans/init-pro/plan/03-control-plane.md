# Layer 3 — Control Plane

Mirrors `index.md` TODO IDs **T3.1–T3.4**. The controllers, scheduler,
bootstrap/HA machinery that turn "API + storage" into a working cluster.

---

## T3.1 — kube-controller-manager 等价核心循环

- **目标 / Goal**
  The core control loops upstream ships in `kube-controller-manager`:
  `replicaset`, `deployment`, `statefulset`, `daemonset`, `endpoint`,
  `service`, `garbagecollector`, `namespace` lifecycle (k3s-relevant subset).

- **核心实现 / Core implementation**
  - `init-pro-controllers` crate; generic informer + workqueue pattern
    (kube-rs `Api::watch` + `Controller`).
  - Per-controller reconcile with upstream-identical status fields.
  - Leader election via `coordination.k8s.io` Lease + resourceVersion
    CAS (Q18) so only one server runs them — no etcd-lease dependency.
  - **As-built (T3.1a):** the client is a small `Client` trait with an
    in-process `StorageClient` over the `Arc<dyn StorageBackend>` shared
    with the apiserver (**Q19**); the HTTP-backed impl arrives with
    T3.4/T1.3. Informer = LIST → cache → watch-from-max_revision with
    re-list on lag/close; workqueue has client-go dirty/processing dedup
    + rate-limited requeue (the done/next hand-off is atomic — a
    concurrent `add` during `done()` can no longer strand a key).
    Placeholder deterministic 10.42.x.y pod IPs from UID hash and
    ready-by-default-without-conditions are the documented v1 defaults
    until kubelet/CNI (T4.2/T4.3). Lease election tests use an injected
    `NowFn` clock for deterministic expiry.
  - **As-built (T3.1b):** Deployment rolling update (`maxSurge`/
    `maxUnavailable` off raw JSON specs, upstream 25%/25% defaults;
    NewReplicaSetAvailable / ProgressDeadlineExceeded transitions;
    `controllers/rollout.rs` + `conditions.rs`); `kubectl rollout
    status` (**Q21**: pure `evaluate` + 250 ms poll loop, exit 0 rolled
    out / 1 NotFound-or-deadline); StatefulSet (**Q22**: `<sts>-<ordinal>`
    pods in order, OrderedReady gated on prior-ordinal readiness,
    Parallel; one PVC object per claim template per ordinal, never
    deleted on scale-down; every distinct template recorded as an
    `apps/v1` ControllerRevision `<sts>-<hash10>`; RollingUpdate +
    OnDelete); DaemonSet (Node list as source of truth; nodeSelector +
    first nodeAffinity matchExpressions term; terminating nodes never
    match; desired/current/ready/updated numbers); GC + namespace
    lifecycle (**Q20**: managed-owner absence sweep on DELETE events +
    2 s backstop, annotation-marked Orphan, namespace drain then
    terminal delete); apiserver PUT now defaults/validates
    `metadata.namespace` and the informer normalizes event namespaces
    from the storage path (namespace-less watch events had desynced
    caches into silent no-op reconciles).

- **验收手段 / Acceptance**
  - Golden (T0.6): G17 scale 1→3→1 + endpoints; G18 rolling update +
    `kubectl rollout status` exit codes; G19 StatefulSet ordinal
    identity + PVC retention; G20 DaemonSet per-node placement + node
    lifecycle; G21 GC cascade + namespace drain/finalize; G60/G61 real-stack STS
    ordinals + OrderedReady gating (Sprint 29 strict `pod_gate_ready`);
    G80-G82 namespace drain full-footprint live proof (DRAIN_KINDS 18);
    G62 DaemonSet one real pod pinned to the single ready Node; G63 Node
    deletion removes the DS pod bound to the gone Node (real stack,
    `golden:workloads`; pointer added review-closeout 2026-12-01b, the cases
    themselves predate it).

- **Forward Phase 3 note (Q62/T7.6; not as-built, T3.1 stays done):** current
  Recreate is insufficient for single-GPU replacement. Scale the old RS to zero,
  then hold the new RS at zero until actual runtime teardown of every old
  container/sandbox and GPU allocation release are explicitly complete/acknowledged.
  RS spec/status zero, deletionTimestamp, terminating state, or API Pod absence is
  not proof. The implementation-owned acknowledgement must represent node/runtime
  and allocation-ledger completion and correlate to old Pods/attempts so a stale
  ack cannot unblock. A stall leaves the replacement at zero with actionable status
  and resumes only after completion; acceptance includes stalled teardown/release.
  Reject an invalid Deployment `strategy.type` with Kubernetes-style validation,
  never treat it as RollingUpdate.

- **状态 / Status** — done (T3.1a Sprint 13, T3.1b Sprint 14)
- **证据 / Evidence** — Sprint 13 (T3.1a): `crates/controllers` —
  ReplicaSet/Deployment/Endpoints reconcilers over the informer/
  workqueue framework; 399 workspace tests green (+39). Sprint 14
  (T3.1b): rollout/conditions, StatefulSet (`statefulset.rs`,
  `ordinal.rs`), DaemonSet, GC (`gc.rs`), namespace (`namespace.rs`),
  `kubectl rollout status` (`crates/kubectl/src/rollout.rs`); 489
  workspace tests green (+90 across S1-S5, incl. a workqueue
  concurrent-done regression test); `scripts/golden-conformance.sh`
  21/21 — G18 (rolling update + rollout status exit codes), G19
  (ordinal identity + PVC retention), G20 (per-node placement + node
  lifecycle), G21 (GC cascade + namespace drain/finalize) on the real
  binary. clippy `-D warnings` + fmt clean. Sprint 29 (regression round):
  DRAIN_KINDS 12→18 (`namespace.rs` — events/argoproj workflows+cronworkflows/
  init-pro agents+luarouters/networking ingresses leaked past terminal delete;
  tests/gc.rs red-checked), and STS OrderedReady actually gates now — the fresh
  create no longer flips prev_ready=true; the gate reads the new strict
  `pod_gate_ready` (Ready condition present and True) while `pod_is_ready`
  stays the ready-by-default counter semantic (tests/statefulset.rs, split
  out of controllers.rs at the size caps); golden G61 caught the breach live
  on the real containerd stack.
- **卡点 / Blockers** — none for v1 scope; PV binding for StatefulSet
  PVCs arrives with T6.2 (**Q22**, Pending until then).
- **As-built (长稳清扫 2026-11-26, A2/A3/B4/B5)** — A2 GC cache-sync 门
  (commit 13e26a2): `informer::ObjectStore` 记录各 cache 的 LIST 同步态,
  `gc::sweep` 在所有 owner cache 同步前拒绝执行, runner 的 GC 兜底首个
  tick 前等同步 (冷启动把全量对象误判孤儿的 mass-delete 回归钉)。A3
  reconcile 跑在受监督 task 内: panic 收敛 + 记日志 + key 重新入队
  (`runner_worker_tests.rs`)。B4 Endpoints 带 `controller: true` 的 Service
  ownerRef (存量对象下次 update 收养, 外来 ref 保留——删 Service 即级联
  GC)。B5 `DRAIN_KINDS` (25 项) 与 registry served namespaced kinds 交叉
  核对 (`drain_table_covers_every_served_namespaced_kind`), 漏登记直接红测。
- **As-built (长稳清扫 2026-11-26, P-D A2–A6)** — A2 `node_cidr` `/0`:
  `u32::MAX << 32` debug panic 与独占 `end` 回绕 (walk 永不返回) 修正, 掩码
  按主机位、walk 按地址数有界。A3 GC 不再把 PVC 当 dependent 删除
  (`DEPENDENT_KINDS` 9 项; 上游 Retain)。A4 GC owner 身份比 uid (uid 为空
  回退 kind+name)。A5 leadership 丢失 abort worker set 时
  `WorkQueue::reset_processing` 把 in-flight key 放回 dirty, 不再永久
  `processing`。A6 informer re-LIST 由固定 50 ms 改为 50 ms 倍增封顶 5 s
  (`relist_delay`, 收到事件即重置)。
- **As-built (follow-up 2026-11-28, informer 锚点 + per-owner-kind GC 权威)** —
  (1) **re-WATCH 起点**: `informer::watch_start(max_rev, cluster_rev)` 取
  `max(max_rev, cluster_rev+1)`, `cluster_rev` 在每次 LIST **之前**读
  (`Client::current_revision`, `StorageBackend::current_revision` 直通)。此前
  静默前缀永远从自己的旧 max RV 重 WATCH, 一旦 compaction 水位越过它, 每次
  watch 都答 `StorageError::Compacted` (etcd `ErrCompacted` / 410 Gone), re-LIST
  又算出同一起点 → 无界自旋 (A6 退避只是减速); 现在每次 re-LIST 重锚到
  "now"。`+1` 无损 (since(n) 在 n ≤ 水位时即 compacted); `max_rev` 在"读修订
  与 LIST 之间"有写入时仍胜出 (多回放一次, handler 幂等)。回归
  `tests/informer_compaction.rs` (真实 `EmbeddedStorage` + `compact()` 推进水位)。
  (2) **GC 权威按 owner kind 判定**: dependent 只在**其 owner kind 的 cache**
  权威 (`Caches::is_authoritative` = 已挂载 reflector 且完成首次 LIST) 时才被
  回收; "cache 里没有"在未同步时只表示"未知", 绝不表示"不存在"。`ObjectStore`
  新增 `mounted` + `detached()` (无 reflector 的平面, 如 `--disable-pipeline`
  下的 `servicepipelines`: 永不同步、永不权威), `is_synced` 跳过 detached
  store, 所以关闭的平面既不会挡住 set 级 GC 就绪门, 也不会误删仍存活的
  Build / canary Deployment / canary Service; 因为判定是 per-kind, 其他 owner
  kind 在同一趟里照常回收自己的孤儿。wiring 在 spawn informer **之前**同步把
  所有 reflector-backed store 标记 unsynced, 关掉 `Caches::new()` (手工 store
  默认 synced) 到首个 LIST 之间的冷启动/leader 切换窗口。回归
  `tests/gc_pipeline_authority.rs` (Embedded + **真实 `RdbStorage` 重开**两种
  flavor, 关闭 pipeline 平面后 Build/canary 存活 + 非 pipeline owner 的悬空
  dependent 仍被回收的正向对照) + `gc_authority_tests.rs`。
- **As-built (golden G61 never-ready latch 2026-11-29 R1/G61 轮; 实现落盘, 终版 golden
  复跑 OK)** — G61 (OrderedReady: ordinal 0 不 Ready 时不得出现 ordinal 1) 的 PASS
  原条件 `POST 201 && ord0 存在 && 无 g61-sts-1` 可被 **Pending 的 `g61-sts-0`
  (无沙箱) 空通过** —— 对象存在不是活性证据, Pending 同样压住 ordinal 1; 这是
  既存空通过条件, 本次才闭环。`scripts/golden/suites/workloads.sh` 新增
  `WL61_NEVER_READY` latch: 20 s 窗口 (40 × 0.5 s) 内至少一次观测到 wl_pods 行
  `g61-sts-0 Running False ` (真沙箱 + never-ready readinessProbe 门) 才 PASS,
  否则进 `inconclusive` FAIL 分支 (打印 server/agent 日志路径 + hint); POST /
  status GET / DELETE 均 `--max-time 10`, POST `|| true` 让超时进入诊断而不是跳过
  清理。**20 s 窗口、ordinal-1 breach 断言与控制器 `pod_gate_ready` 语义均未
  放宽**, case id 不变。`bash -n` 通过; 终版 all-gates
  (`/tmp/all-gates-r1-g61-final-20261129.log`, gate 目录 `/tmp/init-pro-all-gates.tIwMiG`,
  19:18:53 → 19:42:58 rc=0, RESULT PASS, gates=11 rows=33 fails=0 skips=0; workspace
  1878/0/0, clippy -D warnings PASS; 源码指纹 `6aa838f7…` 前后一致, 仅描述测试窗口
  内的树): golden **97/0, G61 OK —— latch 条件已满足** (`never_ready=1` 是 PASS 的
  必要条件; 此前同日首轮全门禁仅 clippy FAIL, 不计 PASS)。宿主外部 cargo/rustc 在
  窗口大部分时间存在 → 正确性证据, 非清洁长稳证据; v6 的 97/0 仍是修改前证据。
  **2026-11-30 再评审轮补全读纪律** (latch 本身不变): `wl_pods` 读取失败 (curl /
  HTTP ≥ 400 / 非 JSON) 打印 `READ-FAIL` 行而非空列表 (空输出 = 合法空列表, 不再把
  API 故障误读为「无 pods」); 窗口内 latch 前或后的任一读失败 → inconclusive FAIL;
  删除前再做一次终检 (`WL61_FINAL_OK`: 无 READ-FAIL ∧ `g61-sts-0 Running False ` ∧ 无
  `g61-sts-1`), 循环末次读取之后才出现的 ordinal 1 不再漏掉; PASS = POST 201 ∧ ord0
  ∧ latch ∧ 无 breach ∧ 无 read-fail ∧ 终检全成立, 否则按 breach / read-fail / final /
  latch 分别 FAIL inconclusive; 门 / 预算 / case id 不变。终版 all-gates
  (`/tmp/all-gates-review-fixes-final-20261130.log`, 指纹 `57a3462e…` 前后一致) golden
  **97/0**, `OK G61 orderedready: ordinal 1 withheld across the 20s never-ready window +
  the final pre-delete read` (宿主非清洁: 外部 sqlite 条目 + 1 个外部编译器窗口,
  仅正确性证据)。
- **As-built (再评审 2026-11-30, GC LIST-RV compare-and-delete + informer pre-apply
  Orphan 意图; Q20 as-built 注记同步)** — (1) **sweep 删除不再盲删**: sweep 判断的是
  LIST 快照, 删除发生在之后 —— 期间 Orphan patch 可能已剥掉 dependent 的
  ownerReference (已不再悬空) 或 reconciler 改写了它, 盲删会按 stale 判定销毁活的
  dependent。现在 `gc::sweep` 对**本趟 LIST 到的 `metadata.resourceVersion`** 调
  `Client::delete_if_revision` (`store.delete(key, Some(rv))`): Conflict 与 NotFound
  为良性跳过留给下一趟, **listed 对象无 RV 则保留 (fail closed)**, 单个 dependent
  的 CAS 冲突/存储错误互相隔离 (只有至少一个 dependent 未被收集才算该趟失败并阻止
  prune), sweep **永不回退盲删**; 盲删 `delete` 仍留给已拥有决定的调用方 (namespace
  drain、history retention、reconciler)。(2) **Orphan 意图登记前移到 informer 的同步
  pre-apply hook**: 旧顺序「owner 离开缓存**之后**才在 DELETE handler 登记」留有
  窗口, 2 s backstop sweep 可在该窗口内把本应 Orphan 的 dependent 级联删掉。
  `informer::run_with_pre_apply` / `PreApplyHook`: `pre_apply(&ev)` →
  `store.apply_event(&ev)` → `handler(&ev)`, 中间无 await (hook 副作用对缓存读者与
  handler 立即可见; 只有 handler 入队, workqueue 顺序不变); 意图两阶段
  (`gc_orphan::IntentPhase`): pre-apply `register_orphan_delete` 登记为 `Pending`
  (owner 仍在缓存, 豁免 `prune_stale`, 该窗口内 sweep 不得丢它) → post-apply
  `handle_owner_deleted` 激活为 `Applied` 并交接/spawn; sweep 跳过匹配 pending 意图
  的 dependent; `owner_ref_matches` uid-strict (双方都有 uid 时必须相等 —— 重建的
  owner 不会让前任的子对象被永久保护); 意图表是 `Caches` 的显式字段 (无进程级单例),
  `gc_orphan_identity.rs` 为按文件预算拆出的纯匹配半边。**显式 OPEN 边界 (v1 不建模)**:
  意图表**进程内内存, 无崩溃安全** (owner DELETE 与最后一个 dependent patch 之间
  崩溃会丢意图, 重启后 backstop 可能级联删掉); re-LIST 才发现的删除 (synthetic
  DELETE, `prev: None`) 没有 owner 对象, **永远无法登记意图** (v1 无 uid tombstone,
  Q20) —— 合成事件在 cache swap 之后发出、不经 pre-apply hook。回归 (真实
  `EmbeddedStorage`, 无 informer/计时器): `gc_sweep_tests.rs` 3 (stale LIST 不删已
  被 orphan pass 改写的 dependent、同快照中未变的悬空 dependent 仍被收集; 无 RV
  保留; Conflict/NotFound 良性、其它错误隔离且阻止 prune; 永不盲删) +
  `gc_orphan_tests.rs` 6 + `gc_orphan_intent_tests.rs` 8 (前任意图不覆盖重建 owner
  的子对象、仅权威 owner cache 可 retire、两阶段生命周期、注册幂等/单飞/退避) +
  `gc_authority_tests.rs` 6 + `tests/informer.rs` 6 (pre-apply 先于 apply_event、
  初始合成事件不经 hook 等) + `tests/informer_compaction.rs` 4 +
  `tests/gc_pipeline_authority.rs` 2。证据: 再评审终版 all-gates
  (`/tmp/all-gates-review-fixes-final-20261130.log`, 22:52:55 → 23:16:20 rc=0,
  RESULT PASS, gates=11 rows=33 fails=0 skips=0): workspace **1984/0/0** (controllers
  lib 258/0), clippy -D warnings PASS; 源码指纹 `57a3462e…` 前后一致 (仅描述测试窗口
  内的被测代码)。宿主监控 47 窗口中 1 个 (22:58:26) 记到外部 cargo/rustc
  (`/tmp/oc-acc-wt`), 外部 sqlite 条目全程存在 → **正确性证据, 非清洁性能/长稳
  证据**; 代码未提交。上一条 G61/v6 与 R1/G61 轮终版 (1878/0) 均为本轮
  修改前代码面。
- **As-built (review-closeout 2026-12-01b; GC claim 表 + 两阶段意图 + leadership 持有任务
  注册表; Q20 as-built 注记同步; 实现落盘, 无状态变化)** — 对上一条 sweep compare-and-delete
  与 pre-apply 意图登记的收口, 不改 Q20 语义。(1) **claim 表** (`gc_claims.rs`):
  `OrphanIntents::authorize_deletion` 在意图锁下**原子**完成「意图复查 → owner 缺席复查 →
  授权」(封住 Orphan 登记落在意图测试与 CAS 删除之间的窗); 被授权的删除登记为 claim,
  覆盖其 owner 的登记即撤销匹配 claim (`revoke_matching_claims`); sweep 的 post-CAS
  `finish_claim` 答 `Revoked` 则本趟**失败、不 prune**。claim 带 `seq` 代 (陈旧 finisher
  永不摘掉同键更新的 claim) 与 uid-strict owner 身份 (同名后继不能继承 / 退休前任的
  claim); claim 随 owner intent 终止 (`complete` 丢已完成意图的 claim), 两条 prune 都经
  `prune_intents` (无 worker 持有的意图在 live claim 仍可被 finish 时不退休), 新
  leadership term `reset_for_new_term` 清表。(2) **两阶段意图** (`gc_intents.rs`):
  pre-apply 登记为 `Pending` (owner 仍在缓存, `prune_stale` 不退休), post-apply handler
  激活为 `Applied` 后才按直接登记判定; 代 `PassToken` 限定 prune 范围 + uid-strict。
  (3) **leadership 持有任务注册表** (`gc_tasks.rs` + `gc_orphan.rs` `run_task_supervisor`):
  `spawn_gc_on_delete` / `poke_due` 不再 `tokio::spawn` detached 任务, 改交注册表
  channel; controller set 只 spawn 一个 supervisor (持 `JoinSet`, 自身是 `set` 成员),
  `abort_set` 中止 supervisor 即连带中止全部在途 cascade sweep / orphan retry;
  `SubmitOutcome::Closed` (注册表曾挂载但接收端已关) **丢弃任务**, 不回退 detached
  spawn (detached 回退仅留给无 supervisor 的手搭缓存单测)。**边界 (显式 OPEN)**: 意图 /
  claim / 任务表均为**进程内内存, 无崩溃安全** (重启忘掉排队任务与 pending 意图, 由 2 s
  backstop sweep 与 owner DELETE 事件从存储重建); synthetic DELETE (`prev: None`) 仍无法
  登记意图 (v1 无 uid tombstone, Q20); `OwnerDeleted` 任务**逐 owner DELETE 事件入队、
  无合并**, 每个任务跑一次全集群 `sweep` (大规模级联的规模行为未实测, 低优先级)。
  回归 (真实 `EmbeddedStorage`, 无 informer/计时器): `gc_claims_tests.rs` 11 (授权后
  再被登记覆盖 → finish 答 Revoked; seq 代; uid-strict 身份; 新 term 清表 / 退休死
  term 的 claim 而保留意图) + `gc_claim_leak_tests.rs` 3 + `gc_coordination_tests.rs` 4
  + `gc_tasks_tests.rs` 3 (abort_set 连带中止 / Closed 丢弃 / 无注册表回退);
  `gc_orphan_tests.rs` 现 7、`gc_orphan_intent_tests.rs` 现 9 (上条 6 / 8)。证据 (本卡对
  本轮 all-gates 的唯一一次引用): review-closeout all-gates r1
  (`/tmp/all-gates-review-closeout-r1.log`, 2026-12-01 06:55:35 → 07:19:58 +08, rc=0,
  `RESULT: PASS`, gates=11 rows=33 fails=0 skips=0): workspace **2198/0/0** (controllers
  lib 315/0), clippy -D warnings PASS, golden **97/0** (`OK G62` / `OK G63` 实栈, 见验收
  列表); 源码指纹前后 `c2087720…e7fa7` 一致 (仅描述测试窗口内被测代码); 宿主监控 49
  窗口 `external_heavy_io=none` → **正确性 + 该窗口清洁证据, 非 10800 s 长稳证据**
  (11-30 的 1984 all-gates 与 2026-12-01 清洁 r4 soak PASS 均为本轮修改前代码面; 本代码面
  清洁 10800 s soak **PASS 7/7** — review-closeout r1 (`/tmp/soak-review-closeout-clean-10800-r1.log`,
  2026-12-01 07:56:46 → 10:56:46 +08, rc=0; 与 all-gates r1 同一二进制 `ec9cd21…`; 本卡相关:
  SK2 8516 轮 ERRS=0 / 568 bumps → 10 Build, SK3 RSS 49/136/115M 界 209M, SK6 SIGTERM exit 0,
  SK7 keeper/tags 保留; 非 heap 根因结论; 全文见 00 卡 T0.6)); 代码未提交。全文: decisions Q20 注记 / phase-4-closure §19。

- **依赖 / Depends on** — T1.2, T2.2

---

## T3.2 — 调度器 (kube-scheduler 等价 + extender seam)

- **目标 / Goal**
  A scheduler assigning pods to nodes with the standard
  filter/score plugin model, **and a documented extender seam** so Layer 7
  (Q3) can plug in AI-agent policies later.

- **核心实现 / Core implementation**
  - `init-pro-scheduler`; plugin framework mirroring upstream scheduling
    framework (Filter/Score/Bind phases).
  - Default plugins: `NodeName`, `TaintToleration`, `NodeAffinity`,
    `PodAntiAffinity`, `ResourceFit`, `VolumeBinding`.
  - Extender seam: out-of-process HTTP scheduler extender
    (upstream-compatible) — Layer 7 hooks here.
  - Bind via API (T1.2); leader-elected single active scheduler.
  - **As-built (Sprint 15, Q23):** `crates/scheduler` — pure-function
    plugin layer (`Filter`/`Score` traits over an immutable `Snapshot`),
    7 default filters (NodeName, NodeUnschedulable, TaintToleration,
    NodeAffinity incl. `spec.nodeSelector`, PodAntiAffinity, ResourceFit,
    VolumeBinding passthrough honoring PVC `spec.nodeAffinity`), 3 default
    scores (LeastRequested, NodeAffinityPreferred,
    PodAntiAffinityPreferred); quantity math (decimal + binary SI,
    milli/micro/nano). Runner reuses the controllers crate (**Q23**):
    pods/nodes/PVCs informers + one pending-pod workqueue + Lease+CAS
    election `init-pro-scheduler` (Q18) over the in-process client (Q19).
    **Logical nodes** (no `status.allocatable`) are unbounded, logged
    once. Unschedulable is write-if-changed; requeue only on pod/node
    events or a 30 s backstop (anti-oscillation, revision-quiesce test).
    **Extenders are HTTP-only** (`https://` rejected in v1), upstream
    field names (`urlPrefix`, `filterVerb`, `prioritizeVerb`, `weight`,
    `ignorable`, `nodeCacheCapable`), ignorable-degrade vs
    fail-the-attempt semantics; wired via the real k3s flag
    `--kube-scheduler-arg config=<KubeSchedulerConfiguration.json>`.
    The apiserver serves `pods/{name}/binding` (201/404/409/422); the
    scheduler binds in-process (write-if-changed `spec.nodeName` +
    `PodScheduled=True`). Inter-pod affinity, Permit/PreBind, profile
    config: documented out of v1.

- **验收手段 / Acceptance**
  - Golden: a pod with `nodeSelector` lands only on matching nodes (G22:
    placement + PodScheduled=True + Unschedulable settle — 23/23).
  - Extender test: a stub extender rejects/accepts a pod deterministically
    (G23: python3 stub via a second server + `--kube-scheduler-arg`;
    in-process axum-stub integration tests cover filter-reject-all and
    prioritize-steer).

- **状态 / Status** — done
- **证据 / Evidence** — `crates/scheduler` (26 unit + 5 integration
  tests), `crates/apiserver/src/binding.rs` + tests (4),
  `scripts/golden-conformance.sh` G22/G23, `--kube-scheduler-arg` wired
  (snapshot + parity 16/16); 526 workspace tests green.
- **卡点 / Blockers** — none
- **依赖 / Depends on** — T1.2, T4.1 (runtime dependency waived by the
  Q24 spike: scheduling operates on Node objects, not on containerd)

---

## T3.3 — bootstrap / 证书 / token 轮转

- **目标 / Goal**
  Cluster bootstrap: CA generation, serving/client cert issuance, node
  bootstrap tokens, and cert rotation (k3s `--cluster-init` / join flow).

- **核心实现 / Core implementation**
  - Self-signed CA on `--cluster-init`; join tokens (k3s
    `clientaccess.Token` parity).
  - `cfssl`/`rcgen` cert signing; kubelet client cert rotation via CSR
    auto-approval (a controller in T3.1).
  - Service-account token secrets + bound-token (v1) support.

- **验收手段 / Acceptance**
  - Golden: bring up server, join an agent via token, observe kubelet cert
    issued + rotated.
  - `openssl s_client` against API shows expected SANs/chain.

- **状态 / Status** — not-started
- **证据 / Evidence** — —
- **卡点 / Blockers** — none
- **依赖 / Depends on** — T1.3, T2.2

---

## T3.4 — HA 多 server (etcd 集群 + 选举)

- **目标 / Goal**
  Multi-server HA: embedded etcd clusters across server nodes, elected
  active controllers/scheduler, k3s `--cluster-init`/`--server` join flow.

- **核心实现 / Core implementation**
  - etcd cluster bootstrap + membership (T2.1) across N servers.
  - Per-component leader election via Lease objects + CAS (Q18; etcd
    TTL leases are an implementation detail of the real-etcd backend,
    not the election contract): only one apiserver-etcd-
    primary set of controllers runs.
  - Proxy/load-balancing of agent→server traffic (k3s agent LB,
    `link_repos/k3s/pkg/agent/loadbalancer/`).

- **验收手段 / Acceptance**
  - Golden: 3-server cluster survives killing the leader; controllers
    continue; no split-brain.

- **状态 / Status** — not-started
- **证据 / Evidence** — —
- **卡点 / Blockers** — none
- **依赖 / Depends on** — T2.2, T3.3
