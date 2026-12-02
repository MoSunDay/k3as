# Layer 8 — Delivery plane (CI/CD + traffic shaping)

Mirrors `index.md` TODO IDs **T8.1–T8.5**. Layer 8 is the *delivery* plane: how a
service's code becomes a running image and how traffic is shifted onto the new
revision. It builds on the embedded registry (T6.3/Q40), the Router data plane
(T5.x/Q32) and the controller framework (T3.1).

Milestones:
- **M1** = T8.1 (image delivery trust + push plane) + T8.2 (TrafficSplit) plus
  their API CRDs — done (Sprint 45).
- **M2** = T8.3 core (ServicePipeline/Build controller + executor) + T8.4 wiring
  (CLI flags, default-on posture, in-process e2e) — done (Sprint 45).
- **M3** = T8.5 canary release (**Q58** LOCKED; controller + in-process e2e) —
  done (Sprint 46).

Decisions: **Q56** (ServicePipeline/Build), **Q57** (TrafficSplit), **Q58**
(canary, LOCKED). The plain-HTTP image posture is inherited from **Q38**
(intranet h2c) + **Q40** (embedded registry), not a separate decision.

---

## T8.1 — 镜像交付信任 + registry push 面 (M1)

- **目标 / Goal**
  Make the embedded registry (T6.3/Q40) usable end to end by both runtimes:
  containerd learns the *pull* face through a rendered `certs.d/<host>/hosts.toml`
  (plain HTTP, no TLS/auth in v1), and the build plane learns the *push* face
  through a dependency-free Docker Registry V2 push client plus a `docker save`
  tarball importer. Groundwork for T8.3; no new API surface.

- **核心实现 / Core implementation**
  - containerd registry face: `crates/runtime/src/config.rs` —
    `registry_host_key()` (scheme/slash-free host key, containerd `certs.d`
    form) + `render_hosts_toml()` (`server = "http://<host>"`, `[host."…"]`,
    pull+resolve+push capabilities) and the `registry` stanza templating
    (`ContainerdConfigVars::registry_config_path` → `config_path = <certs.d>`);
    `crates/runtime/src/lib.rs` `start_agent_runtime_with()` renders
    `<data-dir>/agent/containerd/certs.d/<host>/hosts.toml` and points the CRI
    plugin at the `certs.d` root — no `/etc/docker/daemon.json` edits.
  - push client: `crates/registry/src/client.rs` (canonical blob dance
    `POST /v2/<name>/blobs/uploads/` → `PATCH` → `PUT ?digest=` → `PUT
    /v2/<name>/manifests/<tag>`, config+layer media types, `https://`
    rejected outright), `crates/registry/src/http.rs` (one `Connection: close`
    HTTP/1.1 exchange per request, Content-Length framing, relative `Location`
    resolution), `crates/registry/src/tarimg.rs` (`docker save` archive
    importer: `manifest.json` → config + layer members, gzip/zstd detected by
    magic bytes on the flate2/zstd stack of **Q54**, 8 GiB bomb guards).
  - kubectl/discovery untouched: T8.1 adds no Kind, so the golden discovery
    fixtures and the kubectl verb table are unchanged.

- **验收 / Acceptance**
  - `crates/registry/tests/push_client.rs` — real in-process registry + synthetic
    `docker save` tarball + pure-Rust `push_image` end to end over plain HTTP
    (digest shape, tag visibility, byte-exact stored manifest, second push is
    the "201 both times" assertion).
  - `crates/runtime/src/config.rs` unit tests
    (`hosts_toml_is_plain_http_and_push_capable`,
    `hosts_toml_keeps_an_explicit_scheme`) + containerd config render tests.

- **状态 / Status** — done (Sprint 45, M1).
- **证据 / Evidence** — `cargo test -p registry -p runtime --locked`.
- **卡点 / Blockers** — none. TLS/auth for the push face is deliberately out
  (intranet h2c posture, Q38); a real `X-Registry-Auth`/bearer flow would be a
  separate item.
- **依赖 / Depends on** — T6.3 (registry server), T4.1 (containerd bundling).

---

## T8.2 — TrafficSplit: 加权一键切流 (M1, Q57)

- **目标 / Goal**
  A first-class `init-pro.io/v1` `TrafficSplit` (short name `ts`): `spec.service`
  names a NodePort entry Service (the listener owner), `spec.backends[]` name
  backend Services with relative weights. The built-in Router folds splits into
  its resolver state and rewrites the openrusty upstream weights with a hot
  reload — no service mesh, no external CRD.

- **核心实现 / Core implementation**
  - API: `crates/api/src/traffic.rs` — `TrafficSplit`/`TrafficSplitSpec`/
    `TrafficSplitBackend`/`TrafficSplitStatus`, schema registration (plural
    `trafficsplits`, shortName `ts`, namespaced), JSON-only (Q10).
  - Router planner: `crates/router/src/split.rs` — `SplitView::from_api`,
    `find_split` (ns-qualified first, then bare-name match), `plan_for`
    (drop `weight <= 0` backends, resolve each backend's ready peers, divide the
    weight across endpoints scaled by 100 with a `basis % n` remainder to the
    first endpoints and a floor of 1, sorted/deduped peer list so identical
    edits do not reload), `endpoint_weights`, `uniform` (no-split fallback).
  - Reflector: `crates/router/src/traffic_watch.rs` — LIST → WATCH → re-LIST on
    close, folding `init-pro.io/trafficsplits` into `ResolverState::splits`;
    idempotent folds make replayed events harmless.
  - NodePort fold: `crates/router/src/nodeport.rs` re-plans peers per listener on
    each fold (gate `gate.rs`: a split listener stays healthy while any backend
    still has peers; `gateway_config.rs` emits the weighted upstream).
  - kubectl: short-name/verb resolution (`get`/`apply`/`delete`) for
    `trafficsplit|trafficsplits|ts`.

- **验收 / Acceptance**
  - `crates/router/tests/nodeport_plane.rs` — a TrafficSplit on the entry
    Service switches traffic by weight through the live NodePort plane.
  - `crates/router/src/split.rs` unit tests (weight scaling, remainder,
    zero-weight drop, deterministic order) + `traffic_watch` fold tests.
  - kubectl short-name tests (`crates/kubectl/src/verbs_tests.rs`) and wire tests
    (`verbs_wire_tests.rs`): `/apis/init-pro.io/v1/namespaces/<ns>/trafficsplits`.
  - golden discovery: `golden/discovery-initpro-v1.json` carries
    `trafficsplits` (`ts`); `scripts/apiserver-discovery-parity-test.sh` asserts
    it.

- **状态 / Status** — done (Sprint 45, M1, Q57).
- **证据 / Evidence** — `cargo test -p router -p kubectl --locked`;
  `scripts/golden-conformance.sh`.
- **卡点 / Blockers** — header/cookie pinning needs openrusty header match
  (future item); zero-weight backends are dropped, not drained gracefully.
- **依赖 / Depends on** — T5.4 (Router + hot reload, Q32), T1.1 (API schema).

---

## T8.3 — ServicePipeline/Build 内嵌 CI/CD 控制器 + 执行器 (M2 core, Q56)

- **目标 / Goal**
  One `ServicePipeline` per service: image repository+tag, source (docker build
  context or prebuilt `docker save` archive), optional target
  Deployment/container, build knobs. A tag transition creates exactly ONE
  immutable `Build` child; the child runs build → push → (best-effort) Deployment
  image patch. Embedded plane: no external CI daemon.

- **核心实现 / Core implementation**
  - API: `crates/api/src/pipeline.rs` (`ServicePipeline`, `sp`;
    `PipelineImage`/`PipelineSource`/`PipelineTarget`/`PipelineRelease`,
    phase constants, `RolloutStatus` types for M3) and
    `crates/api/src/build.rs` (`Build`, `bld`: immutable spec, `status.phase`/
    `digest`/`logTail`).
  - Controller: `crates/controllers/src/controllers/pipeline/` —
    `mod.rs` (pipeline reconcile: `spec.image.tag` vs `status.observedTag`, one
    child named `<pipeline>-<tag>-<random>`, `Failed` for the same tag held,
    promotion patches the target Deployment and sets `Promoted`),
    `build.rs` (phase machine `Pending`/`Building` → `Publishing` →
    `Succeeded`|`Failed`; context mode = `docker build` + `docker save`,
    archive mode = docker-free; push via `registry::push_image`),
    `plan.rs` (+ `plan/tests.rs`: pure naming/owner/phase/image-patch/timeout
    decisions), `status.rs` (full-object CAS, no `/status` subresource, Q10;
    `logTail` bounded to 4096 chars), `executor.rs` (`tokio::process::Command`
    seam, `tokio::time::timeout` + `kill_on_drop`; failures are values, not
    `Err`), `publish.rs` (`registry_and_repo`: host-full vs host-less
    repository resolution against `--registry-addr`), `tests.rs` (unit + fake
    client integration).
  - Runner wiring: `ManagerConfig.pipeline` (`Some`/`None`),
    `Caches.servicepipelines`, queues `servicepipelines` + `builds` (one worker
    each), 2 s pipeline resync (promotion waits on a Deployment rollout), build
    events enqueue their owner ServicePipeline, build children get no resync so
    a docker build is never double-started.
  - Housekeeping: `gc.rs` (Build is a dependent kind of ServicePipeline;
    cascade-delete on owner removal) and `namespace.rs` `DRAIN_KINDS`
    (`init-pro.io/builds`, `init-pro.io/servicepipelines`).
  - kubectl verbs + golden discovery for `servicepipelines`/`builds` (short
    names `sp`/`bld`).

- **验收 / Acceptance**
  - `cargo test -p controllers -p api --locked`: pipeline unit tests
    (naming, held-failure, phase machine, `registry_and_repo`, bounded log,
    status CAS) + fake-client integration tests.
  - kubectl verb/wire tests for `sp`/`bld`; golden discovery carries
    `servicepipelines` + `builds`.
  - `scripts/apiserver-discovery-parity-test.sh` green.

- **状态 / Status** — done (Sprint 45, M2 core, Q56).
- **证据 / Evidence** — the test targets above; T8.4 adds the in-process e2e.
- **卡点 / Blockers** — context mode shells out to the host `docker` CLI (single
  node posture; multi-node build distribution explicitly out of scope); no
  multi-arch or build-cache knobs in v1; a failed tag is held, so a retry means
  a new tag.
- **As-built (长稳清扫 2026-11-26, B8/B10)** — B8 宿主镜像保留:
  `prune_before_build` 保留最新 `BUILD_IMAGE_RETENTION` (3) 张
  `init-pro.pipeline` 标签镜像, `prune_after_push` 推送后卸下非 promoted
  的刚构建镜像。B10 push 传输失败 (`PushError::Io`) 改可重试
  (`MAX_PUSH_RETRIES` 5, `status.pushRetries`, 超限才 Failed); canary
  同一失败 status 只写一次 (`failure_recorded`); server drain 顺序
  controller-manager 先停后 join (不再与新 Build 竞争退出)。
- **As-built (长稳清扫 2026-11-26, P-D B3/B4 + P-E/F 修复 + P-F soak)** —
  B3 executor 子进程输出边读边丢 (`READ_CHUNK` 8 KiB), 每流只留末尾
  `OUTPUT_CAP` 256 KiB。B4 `pipeline/scratch.rs` 清扫 panic/SIGKILL 遗留的
  scratch 目录 (`SCRATCH_TTL` 24 h, `SWEEP_INTERVAL` 10 min, 随 reconcile)。
  P-E/F 实跑发现并修复: (1) `latest_build` 按名字序取"最新" Build, `b9-*`
  压过 `b10-*` 导致同 tag 反复触发新 Build (soak 观察 ~34 Build/s 风暴) →
  `latest_build_for_tag` 先按 `/spec/image/tag` 过滤; (2) `hold_failure`
  "已上报"只比 `lastBuild.name`, 而 create_build 在 Building 阶段就打
  lastBuild → SP 卡在 Building 永不 Failed, 现在要求 `phase == Failed`
  且同名。P-F `scripts/soak-e2e.sh` SK1–SK7 (rdb + registry + pipeline 持续
  churn, RSS/fd/线程采样, SIGTERM 20 s, 重启存活; battery 档 45 s)。
- **As-built (长稳评审 2026-11-28)** — **Build 无 GC (T8.3 长期增长项)**:
  每次 tag transition 生成一个 immutable `Build`, 当前无 TTL/上限回收;
  10800 s soak 累积 574 个 (`logTail` 4 KiB 封顶 ≈2.3 MB) — 数量级排除为
  RSS 驱动, 但对象数随 tag 数无界增长。是否补 GC/TTL 待裁决 (登记即本条)。
- **As-built (follow-up 2026-11-28, 终态 Build 有界保留 + DL11)** — 上一条
  「Build 无 GC」已落地为 newest-N 保留 (不引入 TTL 旋钮):
  `pipeline/retention.rs` 每 owning `ServicePipeline` 保留最新
  `BUILD_HISTORY_RETENTION = 10` 个**终态** Build, 更旧的按
  `history_key` (creationTimestamp → 数值 `resourceVersion` → name, 确定性
  时间序; Build 名带随机尾缀**不是**时间序, 按名字排会永远留下字典序最大者
  并可能每趟淘汰当前 tag 的 child 触发重建风暴) 排序后删除 —— apiserver
  当前不打 creationTimestamp (T1.2 defers stamping), 实际回退到终态写入的
  数值 RV (单调存储修订, 终态 Build 即其完成序), 再按 name 打破平局;
  `spec.paused` / `deletionTimestamp` / `spec.release.abort` 的 pipeline 在
  到达 sweep 之前即返回, 跳过该 sweep;
  `Pending/Building/Publishing` 的 active Build 永不是候选; 只有**本 pipeline
  的 controller-owned child** 进入规划 (无 ownerRef / 非 controller /
  另一个 pipeline 的 child 不碰); `sweep` 搭普通 reconcile 的便车 (无新任务、
  无新循环、无额外 LIST, 同 2 s resync + 失败 requeue), 每趟最多
  `MAX_DELETIONS_PER_PASS = 64` 个 (积压分摊到多次 resync, 不独占单
  worker), 单个 DELETE 失败不阻塞其余删除。同批修复 **DL11**: converged
  短路 (`observedTag == tag` 即返回) 提到 in-flight mirror **之前** ——
  一个已 Promoted 的 pipeline 仍可能拥有非终态 child (另一 tag, 或 Build
  worker 忽略的未知 phase), 旧序会在每次 resync 把 `Promoted` 回写成
  `Building` (stray Holding Build 场景)。证据: `retention/tests/` 单测 +
  `scripts/delivery-e2e.sh` 新增 **DL11** (12 终态 + 1 active child →
  reconcile 后保留最新 10 终态 + active, 更旧的回收, pipeline 保持
  converged, owner-scoped 且幂等; v4 隔离跑 DL1–DL11 全 PASS)。10800 s
  soak 的 RSS 缺陷与本条无关 (Build 数量级早已排除为 RSS 驱动), 当时仍 OPEN;
  该历史验收阻塞已由下方 2026-12-01 清洁 r4 PASS 关闭 (仅验收, 非 heap 根因修复)。
- **As-built (post-review 2026-11-29; 无状态变化, 不改 Q56/Q58 语义)** — 上一条
  `history_key` 的兜底补全: 三元组 `(creationTimestamp, 数值 RV, name)` 中
  数值 RV 来自 `resource_version(..).unwrap_or(0)` —— 非数值/缺失修订的
  Build 全部退化为同一个 `0` 键, 又回到按带随机尾缀的 name 排序 (正是上一条
  要消除的缺陷; fake client / 合成对象 / 非数值修订会命中)。现在
  `pipeline/plan.rs::history_key` 是 **4 元组**
  `(creationTimestamp, 数值 resourceVersion, name, 原始 resourceVersion 串)`
  —— 终态 Build 的数值 RV 仍是真正的完成序; name 只打破 RV 平局 (fake
  client/合成对象), 末位原始 RV 串是非数值修订的确定性兜底。它由 promote
  路径 (`latest_build` / `latest_build_for_tag`: 先按 tag 过滤再排序) 与终态
  保留规划 (`retention.rs::retention_plan`) **共用**, 无第二套序 —— GC
  保留的"最新"与 reconcile 会选中的"最新"是同一个。证据: `plan/tests.rs`
  `latest_build_for_tag_picks_the_numeric_revision_not_the_random_name`
  (name 与原始 RV 串都与真实序相反, 只有数值 RV 选对) +
  `retention/tests/plan_tests.rs` (RV 9 < 10、同 RV 按 name、非数值 RV
  按原始串、翻回 tag 不淘汰当前 child 的 storm guard); all-gates v6 内
  `cargo test` 1872/0 + `delivery-e2e` DL1–DL11 11/11 PASS
  (`delivery-e2e.sh` 的未提交改动仅为新增 DL11, 无断言放宽) —— **R1 修改前**代码面。
- **As-built (review blocker R1 2026-11-29; 实现落盘, 终版 all-gates 复跑 PASS)** — 本批评审
  在上一条 newest-N 保留中**新发现**的 retention 缺陷: reconcile 先 fresh LIST 并 sweep,
  之后 promote/hold/canary 仍从 sweep **之前**的 `owned` 列表经
  `latest_build_for_tag` 选当前 tag 的 Build。tag 翻回已跌出 newest-10 的旧 tag
  (`dev` → ≥10 个更新的 `prod` → `dev`) 时, 普通计划把该旧 Build 列为最旧 stale:
  `Succeeded` 先删再提升为悬空 `lastBuild`; `Failed` 被删后**下一趟误重建**。
  修复 (`pipeline/mod.rs`): 非 converged (`observedTag != tag`) 时把同一个
  `latest_build_for_tag(&owned, tag)` 结果作为 `protected` 传给
  `retention::sweep`; `retention_plan` 在 oldest-first stale 前缀中豁免该对象
  (`is_protected`: namespace + name, 双方都有 uid 时再比 uid)。protected 本在
  newest-10 内 → 计划不变; 更旧 → 保留最新 10 + **仅这一个**, 界 **retain+1 = 11**
  (有界)。active 不删 / owner 过滤 / 64 上限 / DELETE 错误语义不变;
  `history_key` 四元组顺序不变 (protected 走同一选择函数, 无第二套序)。
  `Failed` 同 tag 下因 observedTag 不推进而持续受保护 (避免自动重建), 换 tag
  释放; `Succeeded` promote 后 converged, **下一趟恢复普通 newest-10** —— 历史
  `lastBuild` 以后仍可被正常回收, 不是永久存在。canary 路径共用这份保护计算
  (sweep 在 `canary::roll` 之前), 但无新增 canary reconcile 实跑证据。
  测试 (新代码): `retention/tests/plan_tests.rs` (protected 在
  newest-N 内/外/中部、身份、Failed 持续保护; 静态复核修正 15/16 计数) + 新
  `retention/tests/flip_tests.rs` (214 行, 真实 `EmbeddedStorage` + `reconcile`:
  Succeeded/Failed 翻回、无多余 mint、下一趟/换 tag 释放)。执行证据: 定向日志
  `/tmp/r1-retention-tests-20261129.log` 17/17, 但早于一行 unused 变量的 clippy
  修复 → **R1 轮代码面验证 = 其终版 all-gates** (2026-11-30 再评审轮代码面见下条)
  (`/tmp/all-gates-r1-g61-final-20261129.log`, gate 目录 `/tmp/init-pro-all-gates.tIwMiG`,
  19:18:53 → 19:42:58 rc=0, `RESULT: PASS`, gates=11 rows=33 fails=0 skips=0; 此前
  同日首轮全门禁仅 clippy FAIL, 不计 PASS): workspace **1878/0/0**, controllers
  **227/0** 含全部 17 个 retention 测试 (plan_tests 10 + reconcile_tests 5 +
  flip_tests 2), clippy -D warnings PASS, delivery-e2e DL1–DL11 PASS, battery 22/22,
  parity 32/0, coverage 46 suites / 319 cases (done 35 covered / 2 weak / 6 exempt /
  0 failed); 源码指纹前后
  `6aa838f734211b76daf5671d9246aa1d15c0284c10a7c56bbf48246eb54349cd` 一致 (仅描述
  测试窗口内的树; 其后的文档锁步编辑不在指纹声明内)。宿主外部 cargo/rustc 在窗口
  大部分时间存在 → **正确性证据, 非清洁性能/长稳证据** (soak 仅 45 s 门禁烟测,
  7 项 PASS, RSS 58/62/62M, 32 轮 ERRS=0; RSS OPEN / 清洁 10800 s 未取得为**当时
  口径**, 其验收阻塞已由下方 2026-12-01 清洁 r4 条目关闭——仅验收, 非 heap 根因修复)。
  case-level SKIP 仍在: g24 sandbox smoke (registry 不可达)、battery R7 (containerd
  pull 关闭; registry 7/0/1)、F7/F8 (无远端节点; flannel 10/0); 该代码面无真实 R7
  (独立 R7 8/0/0 为修改前历史)、无真两节点/acceptance-2node/真 GPU/INF6。代码未提交。
  canary 路径仍只有「共用保护计算」的静态证据, 无 canary 专属翻回动态证据 (终版亦然)。
  **既存残留 (本轮未修; 已于 2026-11-30 再评审轮闭环, 见下条)**: 非 converged 的
  pipeline 遇未知 Build phase 仍会被 in-flight mirror 阻塞 —— DL11 只修了 converged
  分支; R1 轮终版 all-gates 不改变此项。
- **As-built (再评审 2026-11-30; fresh 删除基线 + 未知 phase fail-closed +
  `BuildFailed` 全门控; 实现落盘, 终版 all-gates PASS)** — 对上一条 newest-N 保留的
  再评审, 三项均不改 Q56 语义。(a) **fresh 删除基线** (`pipeline/mod.rs` +
  `retention::same_deletion_basis`): worker 交给 reconcile 的是**缓存**的
  ServicePipeline 而子对象是 fresh LIST; 一个已提交的 tag 翻转可让缓存快照
  (converged, `protected = None`) 把新 tag 正要 promote / hold 的 Build 列为可回收
  (R1 的 `protected` 只在非 converged 趟生效, 缓存快照恰好是 converged)。现在每个
  mutating pass (**非空**删除计划, 或非 converged 要对 pending tag 动作的趟) 先 re-GET
  并要求同 uid、同删除标记、spec / status `semantic_eq` (RV /
  creationTimestamp / managedFields 等易变字段忽略) —— 不同则**零删除**返回, 交给
  watch / resync 用新对象重算; 相等则从 fresh 对象重算计划 (删除线性化在该 GET);
  converged 且计划为空的常见路径不付 GET。(b) **未知 Build phase fail-closed**
  (`hold_invalid_child`): 非 converged pipeline 持有 phase 不在 Build 状态机内
  (`is_known_phase`: 空 / Pending / Building / Publishing / Succeeded / Failed 之外)
  的子对象时, 不再镜像 `Building` 直到永远 (Build worker 刻意忽略该子对象, 它永不
  终态), 改为报告**一次**终态稳定的 `Failed` / `InvalidBuildPhase` (`lastBuild`
  指向该子对象, message 含子对象名 + phase; resync 不重写; 不 promote / mint /
  改写子对象; 它非终态, retention 不计入), 操作员移除/修复后下一趟照常; converged
  分支 (DL11) 不变 —— 上一条「既存残留」闭环。(c) **`BuildFailed` 报告全门控且幂等**
  (`plan::failure_reported`): 重复判定从「phase + lastBuild.name」收紧为 phase
  `Failed` **且** `lastBuild.name` 相同 **且** `Ready=False` / `BuildFailed` 条件
  —— 否则 (b) 留下的同子对象 `InvalidBuildPhase` 报告会被误判为已报告 (操作员把子
  对象修成合法 `Failed` 后不再更新), 而 `create_build` 在 Building 期就盖
  `lastBuild`, 失败后仍必须报告一次; 真正的重复仍零写。新测试:
  `retention/tests/stale_tests.rs` 5 (重建 uid 否决、pause/delete/abort/source 编辑
  下否决、翻回 Succeeded/Failed 不被 stale 快照回收、零删除稳态不付 GET) +
  `unknown_phase_tests.rs` 5 + `plan/tests.rs`
  `failure_reported_requires_the_build_failed_condition_not_just_phase_and_name`
  (retention 目录 17 → 27)。执行证据: 再评审终版 all-gates
  (`/tmp/all-gates-review-fixes-final-20261130.log`, gate 目录
  `/tmp/init-pro-all-gates.SYUHyp`, 22:52:55 → 23:16:20 rc=0, `RESULT: PASS`,
  gates=11 rows=33 fails=0 skips=0): workspace **1984/0/0** (controllers lib 258/0),
  clippy -D warnings PASS, delivery-e2e DL1–DL11 PASS, battery 22/22, parity 32/0,
  coverage 46 suites / 319 cases (35 covered / 2 weak / 6 exempt / 0 uncovered);
  源码指纹前后 `57a3462e15261203f7f40e1e859d80485710ceccca7681a5e89f86f2cc6ce3d4`
  一致 (仅描述测试窗口内的被测代码; 其后的文档编辑不在内)。独立宿主监控 47 窗口中
  1 个 (22:58:26) 记到外部 cargo/rustc (`/tmp/oc-acc-wt`), 其余 46 窗口无外部编译器;
  外部 sqlite 条目全程存在 → **正确性证据, 非清洁性能/长稳声明** (soak 仅
  45 s 门禁烟测: 7/7, 37 轮 ERRS=0, bumps 3 → 4 Build children, RSS 67/71/71M;
  RSS OPEN / 清洁 10800 s 未跑为**当时口径** —— 同一代码面的清洁 10800 s r4 见下条)。
  case-level SKIP 仍在: g24、battery R7
  (registry 7/0/1)、F7/F8 (flannel 10/0); 本代码面无真实 R7 / 两节点 / 真 GPU /
  INF6。**三项均无 e2e** (delivery-e2e 仍 DL1–DL11, 仅单元 / EmbeddedStorage 级);
  canary 专属翻回动态证据仍无。代码未提交。
- **As-built (2026-12-01; 清洁 10800 s 常速 soak r4 PASS 7/7 — retention + registry
  长跑存活证据; 无状态变化, 不改 Q56/Q58 语义; 仅证据, 无代码改动)** — 同一
  2026-11-30 再评审修复 III 代码面 (未提交工作树), `scripts/soak-e2e.sh`
  (`script=da0da2a` = HEAD 未改), `SOAK_SECONDS=10800 SOAK_ITER_SLEEP=1 SOAK_WATCH=1`,
  默认 allocator, `SOAK_RSS_BOUND_MB=160`, 30 s 采样, 完整 net/mount/PID ns + 双信号
  复位 (`env --default-signal` + `unshare --net --mount --pid --fork --mount-proc`),
  非宿主网络; 日志 `/tmp/soak-review-fixes-clean-10800-r4.log`, 2026-11-30
  23:53:40 → 2026-12-01 02:53:55 (+08:00), rc=0, **`PASS soak-e2e (7 checks,
  10801s)`**。溯源: 独立二进制 `/tmp/init-pro-soak-review-fixes-clean-10800-r4`
  sha256 `48cbc523…7e968` 与 `target/debug/init-pro` 前后相等; 源码指纹前后
  `1d07225b…` 一致 (仅描述测试窗口内的被测代码)。与本卡相关的观测: **SK2 8606 轮
  ERRS=0**, **574 次 bump → 10 个 Build children, 无同 tag 多 child**, last =
  observed = **b8596** —— 与 r3 污染跑 (425 bumps → 10 children) 和 1200 s 诊断档
  (251 → 10) 同一 newest-N 形态, 这次是在**清洁**全长窗口下 (对比 2026-11-28
  评审时无 GC 的 574 个累积, 保留语义在常速长跑下有界); **SK7 重启后** soak-keeper
  保留、registry newest-10 标签 (`b1 b8461 … b8596`) + keep-tag `b1`、
  `observedTag=b8596` == last bump (fresh 删除基线 / protected / `InvalidBuildPhase`
  三项仍只有单元级证据, 本 soak 不构成其 e2e)。SK3 RSS 50/136/102M 首/峰/末 (界
  210M), fds 26→28, threads 50→50, SIGTERM exit 0 in 1 s。清洁性: 独立宿主监控 360
  窗口零 cargo/rustc/sqlite/libsql/fio/dd/rsync 命中, 无污染/ABORT; 跑后宿主
  cni0/默认路由/iptables 不变, 无残留进程/挂载。**定性**: 关闭历史清洁 10800 s
  SK3/RSS 验收阻塞 (仅对本测试代码面; 非 heap 根因修复/保证, RSS 全文见 plan/01-api
  T1.2); **canary 专属翻回动态证据仍无** (soak 不翻 tag 回旧值)。代码未提交。全文:
  phase-4-closure §18 / index 2026-12-01 条目。
- **As-built (review-closeout 2026-12-01b; 提交点 / 翻回修复 / retention fresh-GET 守卫;
  不改 Q56/Q58 语义; 实现落盘, 无状态变化)** — (a) **提交点** (`pipeline/commit.rs`):
  promotion patch stable Deployment / canary promote 重置 TrafficSplit / abort-rollback 删子对象
  等外部副作用都无法被失败的 status CAS 撤回, 故 `commit_status` 先把终态 status **+
  `status.pending` marker** (点名仍欠的副作用) CAS 写到快照上 —— Conflict 即 spec/status 已被
  更新, 调用方返回**什么都不碰** (陈旧 spec 永不抵达 stable Deployment); `still_current` 重读
  要求同 uid / 删除标记 / spec / status (`retention::same_deletion_basis`), 不同则留给后续趟
  从 marker 续作; 副作用 (幂等) 后 `clear_pending` (Conflict 留 marker, 下一趟重跑副作用再报
  收敛)。marker 是 crash/resume 记录。promotion marker 只在操作员仍要它时才欠: resume / abort
  应用前对 **live** 对象要求 `promotion_matches_spec` (同 tag / image / target Deployment /
  container), 被 spec 翻走的 marker **永不应用** (见 T8.5 `supersede_release`)。
  (b) **翻回修复** (`pipeline/repair.rs`): `resume_pending` 在 reconcile **最前** (Q58 abort
  之后) 以 fresh 重读续作半应用的 promotion / rollback; tag 翻**回**已观测值而 pipeline 停在
  `Building` / `Publishing` / `Rolling` 时, 仅靠 converged 短路会把「transient phase 谎言」
  永久冻结 (canary 子对象停在末次权重) —— `converged_needs_repair` 把这种趟路由到
  `converge_stale_state`: `Rolling` → `canary::rollback` (提交 `Promoted` + rollback marker、
  回收子对象、split 回 stable), `Building` / `Publishing` → 以已观测 tag 重报 `Promoted`,
  在途 child 继续在其 worker 下运行 (不再 mint、不经它 promote)。`combine` 是 degraded-sweep
  合并: retention 错误只在主流成功后才浮出, **永不阻塞 promote**。(c) **retention sweep
  fresh-GET 守卫** (`pipeline/retention.rs`): 每个 candidate 删除前 re-GET, `still_reclaimable`
  要求**同 uid (同名重建是另一对象) + owner 归属 + 仍终态 + 非当前 tag 引用 (protected)**,
  以 fresh GET 返回的 RV `delete_if_revision` compare-and-delete (`DELETE_RETRIES = 3`, 丢 CAS
  重读; NotFound 幂等), **无 RV 则保留 (fail closed)**。回归 (真实 `EmbeddedStorage`):
  `repair/tests/commit_tests` 2 / `flip_tests` 2 / `resume_tests` 5 / `supersede_tests` 7 /
  `identity_tests` 5 / `rename_tests` 6; `retention/tests/interleave_tests` 3 (LIST 后 candidate 被
  重新激活 (tag 翻回旧值) / 同名重建 (uid 不同) / 被改写到当前 tag —— 三者均保留不删)。证据 (本卡对本轮 all-gates 的唯一一次引用):
  review-closeout all-gates r1 (`/tmp/all-gates-review-closeout-r1.log`, 2026-12-01 06:55:35 →
  07:19:58 +08, rc=0, `RESULT: PASS`, gates=11 rows=33 fails=0 skips=0): workspace **2198/0/0**
  (controllers lib 315/0), clippy -D warnings PASS, delivery-e2e **DL1–DL11 PASS** (11 checks),
  battery 22/22, parity 32/0, coverage 46 suites / 319 cases (35 covered / 2 weak / 6 exempt / 0
  uncovered); 源码指纹前后 `c2087720…e7fa7` 一致 (仅描述测试窗口内被测代码); 宿主监控 49 窗口
  `external_heavy_io=none` → **正确性 + 该窗口清洁证据** (soak 仅 45 s 档烟测, 日志
  `PASS soak-e2e (7 checks, 46s)`: 7/7, 37 轮 ERRS=0, bumps 3 → 4 Build children, RSS
  59/63/63M, observedTag=b31); 上方 2026-12-01 清洁 r4
  10800 s PASS 与 11-30 的 1984 all-gates 均为本轮修改前代码面; 本代码面清洁 10800 s soak
  **PASS 7/7** (review-closeout r1, `/tmp/soak-review-closeout-clean-10800-r1.log`, 2026-12-01
  07:56:46 → 10:56:46 +08, rc=0; 与 all-gates r1 同一二进制 `ec9cd21…`; 本卡相关: 568 次
  bump → 10 个 Build children 无同 tag 多 child, last = observed = b8506, SK7 keeper +
  newest-10 标签 + keep-tag `b1` 保留, RSS 49/136/115M 界 209M; 非 heap 根因结论, 不构成
  canary 翻回动态证据; 全文见 00 卡 T0.6)。**无翻回动态 e2e** (delivery-e2e 仍 DL1–DL11, 翻回仅单元 / EmbeddedStorage 级);
  代码未提交。全文: decisions Q56/Q58 注记 / phase-4-closure §19。
- **As-built (review-fix r2 2026-12-01c; 面关闭下的删除 + pipeline finalizer; 不改 Q56 语义,
  无状态变化)** — (d) **删除路径**: `roll` 在首个 canary 子对象存在**之前**给 ServicePipeline
  CAS 加 `init-pro.io/canary-cleanup` (`pipeline/finalizer.rs`, `commit::CANARY_FINALIZER`;
  `commit::ensure_finalizer` 先于 `Rolling` 提交点); 带该 finalizer 的 DELETE 变为
  `Terminating` 等待 (reconcile 在读 spec **之前**路由到 `canary::cleanup_on_delete`), 不再是
  带走 split 记录的硬删 (此前操作员的 TrafficSplit 会指向即将被 GC 级联删掉的 Service)。
  `cleanup_on_delete` (`canary/teardown.rs`) 以 **fresh 对象**为决策基: ① 先续做已提交的
  `status.pending` (任何种类, 不在其上叠加清理); ② 仍有 owned child / split 未回 stable 时走
  (a) 的提交点 CAS `Aborted` + rollback marker → 应用 → 清 marker (**提交清理期间对象保持
  Terminating**; 第二趟对已回收的发布只 finalize、不写 status); ③ `finalize` 只摘**自己的**
  finalizer (**外部 finalizer 原样保留**, 仅其持有者可完成删除), 终态删除一律 RV-CAS
  (`Client::delete_if_revision`, 对摘除 / 重读返回的 revision; Conflict 重排队, NotFound 幂等,
  永不无条件删 —— 重加的 finalizer 不会被更新版本上删除), 摘除后崩溃的下一趟续做终态删除。
  **面关闭** (`--disable-pipeline`, Q56): 无 worker, 带 finalizer 的被删 pipeline 保持
  `Terminating` 直到平面重新启用 (reconcile 收口) 或操作员手动摘 finalizer (apiserver 完成扫描
  硬删, canary 子对象走 ownerReference GC, **但无人重置 TrafficSplit 权重** —— 操作员需自行
  恢复 `stable 100`)。回归 (真实 `EmbeddedStorage`): `repair/tests/delete_tests` 7 /
  `finalize_tests` 4 / `zero_tests` 的 `roll_holds_the_canary_finalizer_before_the_first_child_exists`
  + `finalizer.rs` 纯函数 2。**证据状态**: r2 实现落盘, **all-gates r2 与新清洁 10800 s soak 均
  PENDING**; 上条 r1 的 all-gates / soak r1 证据为**旧代码面历史** (finalizer / tag 过渡回滚之前),
  不迁移到 r2。无新增动态 e2e (delivery-e2e 仍 DL1–DL11)。代码未提交。全文: decisions Q56/Q58 注记 /
  phase-4-closure §19。

- **依赖 / Depends on** — T8.1 (push client + `docker save` importer), T6.3
  (embedded registry), T1.2 (apiserver CAS), T3.1 (informer/workqueue
  framework).

---

## T8.4 — pipeline 面收尾: CLI flags + 进程内 e2e (M2, Q56)

- **目标 / Goal**
  Make the pipeline plane deployable and default-on like the other embedded
  planes (anyhome, registry), and prove the whole chain in-process without a
  docker daemon.

- **核心实现 / Core implementation**
  - CLI: `--disable-pipeline` (opt-out; the plane is default-on) and
    `--pipeline-dir` (env `INIT_PRO_PIPELINE_DIR`, default `<data-dir>/pipeline`)
    on `server`; the docker binary comes from `INIT_PRO_DOCKER`, the default
    build/save timeout is 900 s (`spec.timeoutSeconds` overrides per Build).
  - Wiring: `crates/cli/src/lib.rs` builds
    `controllers::PipelineConfig` only when the plane is enabled; `None` = no
    pipeline workers, no informers, no enqueues (pre-T8.3 behavior).
  - Flag parity: the live `--help` gate pins the two flags
    (`scripts/cli-flag-parity-test.sh`, line `t83`) so they survive the
    no-op-strip filter and never regress into "unknown flag".

- **验收 / Acceptance**
  - `crates/controllers/tests/pipeline.rs` — in-process e2e: a real registry v2
    server + a fake `docker` shim (archive mode) drive a ServicePipeline to a
    `Succeeded` Build, the tag is pushed into the registry, the target
    Deployment's container image is patched, and the pipeline reports
    `Promoted`/`observedTag`.
  - `scripts/cli-flag-parity-test.sh` (`t83` live `--help` line) green.

- **状态 / Status** — done (Sprint 45, M2, Q56).
- **证据 / Evidence** — `cargo test -p controllers --locked` (the e2e target) +
  `scripts/cli-flag-parity-test.sh`.
- **卡点 / Blockers** — the e2e deliberately uses archive mode (no docker
  daemon in CI); context mode is covered by the executor unit seams only.
- **As-built (长稳清扫 2026-11-26, P-E)** — `scripts/delivery-e2e.sh`
  (DL1–DL10): 真实 `init-pro server` (registry + pipeline 默认开) + curl/
  python3 + fake docker shim, 全离线; build/promote/re-build/split/canary
  promote+abort/invalid/archive+restart 十项, 纳入 all-gates battery。
  e2e 清单机器化: `e2e/cases.toml` + `e2e/cases.d/*.toml` (46 套件 / 310
  case id —— 当时口径; 2026-11-28 follow-up 起为 **319** (现行口径, 见上方 T8.3
  review-closeout 条与 00 卡 T0.6 计数订正)) + `scripts/e2e-coverage.sh` 门禁 (all-gates 第 9 道)。

- **依赖 / Depends on** — T8.3.

---

## T8.5 — canary 发布控制器 (M3, Q58)

- **目标 / Goal**
  Pipeline-owned canary rollout: `ServicePipeline.spec.release` drives a
  `<deployment>-canary` Deployment plus a canary Service cloned from the stable
  one, steps traffic weights through a `TrafficSplit` (T8.2/Q57) with soak
  pauses, then promotes or aborts.

- **核心实现 / Core implementation**
  - API types since M1 (`crates/api/src/pipeline.rs`): `PipelineRelease`
    (`trafficSplit`, `stableService`, `canaryService`, `canaryDeployment`,
    ordered `steps[]`, plus the additive `abort` of Q58 D4), `ReleaseStep`
    (`{weight, pauseSeconds}`), `RolloutStatus` (`step`/`weight`/`since` plus
    the additive `revision`) and the `Rolling`/`Promoted`/`Aborted` phase
    constants.
  - New module `crates/controllers/src/controllers/pipeline/canary/`:
    `plan.rs` = pure decisions (canary names + ownership-conflict check, stable
    selector key subtraction, step selection from `steps[]` and the wall-clock
    soak, advance vs promote vs done, D9 config validation); `apply.rs` =
    merge/ensure helpers (canary Deployment/Service clone-or-update,
    TrafficSplit backend rewrite to `[{stable, 100-w}, {canary, w}]`, canary
    delete, stable image patch via `patch_target_deployment`, status/CAS
    writes); `mod.rs` = the step machine (`Rolling` entry, `status.rollout`
    bookkeeping, promote, idempotent abort).
  - Reconcile hook in `crates/controllers/src/controllers/pipeline/mod.rs`:
    after a Succeeded `Build` for this tag, a valid `spec.release` enters the
    canary machine instead of the immediate stable image patch;
    `spec.release.abort` short-circuits at the top of reconcile (before the
    Build is created). A `metadata.deletionTimestamp` guard precedes both
    (namespace drain ordering; also fixes the pre-existing Build-resurrection
    race).
  - GC rows: `("apps","deployments")` and `("","services")` join
    `gc.rs` `DEPENDENT_KINDS`, so the 2s backstop sweep lists those two kinds
    cluster-wide; canary children carry the `ServicePipeline` controller
    ownerReference.
  - Revisions: canary children are retained at weight 0 after a promote and
    reused by the next tag; abort is the recycle path. Caveats: no health-gated
    auto-abort (a crash-looping canary still promotes) and canary pods share
    the stable pod volumes, so RWO PVCs can block scheduling.

- **验收 / Acceptance**
  - `cargo test -p controllers --locked`: `plan.rs` unit tests (names and
    ownership conflict, selector subtraction, step advance/soak) plus the
    in-process e2e in `crates/controllers/tests/canary.rs`:
    `canary_release_rolls_through_steps_and_promotes`,
    `aborted_release_removes_canary_and_keeps_stable_image`,
    `deleting_the_pipeline_gc_removes_canary_children`.

- **状态 / Status** — done (Sprint 46, M3, Q58).
- **证据 / Evidence** — Q58 lock (D1-D9) + the additive API fields
  (`spec.release.abort`, `rollout.revision`); `cargo test -p controllers
  --locked` (138 lib + 48 integration; the 3 canary e2e tests above green in
  ~6s) and `cargo test --workspace --locked` **1241 passed / 0 failed** (85
  suites); `scripts/all-gates.sh` **gates=10, fails=0** (golden 51/0).
- **卡点 / Blockers** — none.
- **As-built (长稳清扫 2026-11-26, P-E)** — delivery-e2e DL7–DL9 钉住
  promote (`<target.deployment>-canary` + `<stableService>-canary` →
  Promoted, weights 100/0, stable image 切新)、abort (`spec.release.abort`
  → Aborted, 子对象回收, weights 100/0, observedTag/image 不动) 与
  invalid (weight 150 → Failed + Ready=False/ReleaseInvalid)。R1 注记
  (2026-11-29): canary 路径前的 sweep 在非 converged 趟受 T8.3 的 `protected`
  保护 (同一计算), 无新增 canary 实跑证据 —— 终版 all-gates 复跑 PASS 亦不构成
  canary 专属翻回的动态证据。2026-11-30 再评审轮的 fresh 删除基线同样位于 canary
  roll 之前的 sweep, 但依旧**没有** canary 专属动态证据。
- **As-built (review-closeout 2026-12-01b; canary 发布身份钉在 `status.rollout` + 弃置发布
  一次性回收 + identity sweep; 不改 Q58 语义, 无状态变化)** — (a) **发布身份**
  (`canary/identity.rs`): 此前 wind-down (abort / rollback / 回收) 按 **spec** 当前名字找子对象,
  操作员中途改 `spec.release` 的 deployment / service 名就会**删错或漏删** (真 canary 子对象
  与其 split 权重永久遗留)。现在按固定顺序解析: ① in-flight rollout 钉在 `status.rollout`
  的名字 (`roll` 在首个子对象存在**之前**写入, 独立于 spec) → ② `status.pending` marker
  携带的名字 → ③ spec (`spec.release` 仍可解析时; 但 discovery 恰好只命名另一对时以 discovery
  为准 —— promote 后 spec 被改名, 外面那对才是本发布) → ④ **owned** 子对象本身
  (`discover`: canary identity 标签 + **本** pipeline 的 controller ownerReference, 恰好一对
  Deployment / Service, 加上接到该 canary Service 的 TrafficSplit)。无可归属 (legacy 无名
  status 且无 owned child) → `Failed` / `ReleaseIdentityAmbiguous` **fail-closed**, 绝不按名
  裸删。(b) **弃置发布回收** (`canary/supersede.rs`): 已提交未应用的 canary promotion 若其
  tag 已被操作员翻走 (`still_current` 观测到, 或 crash / 失 leadership 间隙), resume **不应用**
  陈旧 promotion (stable Deployment 不会切到无人要的目标), 而是与 abort / rollback **同一提交点**
  收口: `supersede_release` 重读 stable 的 `Stance` → rollback marker (携带 promotion marker 的
  名字, 已移动的 spec 不能重定向回收) 连同真实 status CAS 到 **fresh** 对象 → `still_current`
  → 幂等副作用 (`apply_rollback`: identity + revision 校验删除, split 回 `stable 100`) → 清
  marker。`abandon_release` 是**同 tag** 的姊妹情形: rolling 中操作员删掉 `spec.release`, 该 tag
  的 build 仍是目标 → 直接 promote 并回收 canary, 全部经**一个**带 `MARKER_RECYCLE` 标记的
  已提交 promotion marker (stable patch + split 重置 + 子对象删除都从它 resume, crash 不会留下
  `Promoted` 而 stable 未 patch / 子对象遗留)。(c) **identity sweep** (`canary/apply.rs`
  `recycle_discovered`): discovery 是每次 wind-down 的兜底 —— 无论操作员改了什么名字, owned
  canary child 就是本 pipeline 的发布垃圾、引用它的 split 仍欠一次重置; 全部 identity 校验
  (fresh GET + uid / ownership / RV 后再删), **没有东西按名裸删**。回归 (真实
  `EmbeddedStorage`): `repair/tests/identity_tests` 5 / `rename_tests` 6 (spec 改名 → 指向真
  发布 / `ReleaseIdentityAmbiguous` / abort 回收) / `supersede_tests` 7 / `flip_tests` 2 /
  `resume_tests` 5; `canary/identity` 4。**canary 专属翻回动态 e2e 仍无** (delivery-e2e 仍
  DL1–DL11; 证据与 all-gates 引用见 T8.3 review-closeout 条); 代码未提交。
- **As-built (review-fix r2 2026-12-01c; 在飞发布上的 tag 过渡先回滚 + 删除路径 finalizer;
  不改 Q58 语义, 无状态变化)** — (d) **tag 过渡** (`canary/teardown.rs` `transition_needed` /
  `rollback_transition`, review defect 1): 此前 `converge` 对 `Rolling` 状态直接裁决操作员的
  **新** tag —— 镜像 / `create_build` / `promote` 清掉钉住的 `rollout` 而 canary 子对象停在末次
  权重, 翻到已构建的 tag 甚至在 50/50 split 下 patch 了 stable Deployment。现在 `converge`
  **最前**判定: `Rolling` 且记录引用 (`status.rollout.revision`, 否则 `lastBuild.image`) 指向
  **另一个** tag, 或非 rolling 状态上残留 `Failed` 发布钉住的 rollout → 经与 abort 相同的提交点
  + 身份协议 (`identity::resolve_from`) 先回滚: rollback marker 连同真实 status CAS 到 fresh
  对象 → `still_current` → 幂等 `apply_rollback` (子对象回收, split 回 stable) → 清 marker (崩溃由
  `resume_pending` 续做); **spec 的 tag 不记为 observed**, 下一趟从干净状态构建 / 发布新 tag。
  status 说真话: 在飞 → 曾 promote 过则 `Promoted` + 不变 `observedTag` (旧 tag 仍在跑), 首次发布
  则 `Aborted`, 均带一条 `RolledBack` 条件; 非 rolling 残留 → `Failed` 报告原样保留, 只回收其钉住
  的 rollout / marker / 子对象 / 权重。`Rolling` 但无记录引用 = 当前 tag 的半启动发布, 由 `roll`
  续做 (不是过渡)。(e) **删除路径**: 见 T8.3 review-fix r2 条 (finalizer
  `init-pro.io/canary-cleanup` + `cleanup_on_delete` + `finalize` RV-CAS; 面关闭下保持
  Terminating)。同批补记此前 SSOT 未登记、工作树已含的 `splitReset` marker (T8.5 review
  defect 2; 随 r2 代码面一并由 all-gates r2 覆盖): `commit::PENDING_SPLIT_RESET` —— `roll` 开
  新 revision 时在先于子对象 upsert 的同一 status 写中提交, 应用于 canary Deployment 重镜像
  **之前** —— 上一 revision 的权重不会到达新 pods; 续同一 revision 的 soak 趟不碰 split)。回归 (真实 `EmbeddedStorage`): `repair/tests/transition_tests`
  4 / `delete_tests` 7 / `finalize_tests` 4 / `zero_tests` 3 (splitReset 2 + finalizer 1) /
  `finalizer.rs` 纯函数 2。**canary 专属翻回 / 过渡动态 e2e 仍无** (delivery-e2e 仍 DL1–DL11)。
  **证据状态**: r2 实现落盘, **all-gates r2 与新清洁 10800 s soak 均 PENDING**; 上条 r1 证据为
  旧代码面历史, 不迁移到 r2。代码未提交。全文: decisions Q58 注记 / phase-4-closure §19。

- **依赖 / Depends on** — T8.2, T8.3, T8.4.

---

## 依赖图 / Layer DAG

```text
deps                    -> TODO
T6.3, T4.1              -> T8.1  (M1)
T5.4, T1.1              -> T8.2  (M1)
T8.1, T6.3, T1.2, T3.1  -> T8.3  (M2 core)
T8.3                    -> T8.4  (M2)
T8.2, T8.3, T8.4        -> T8.5  (M3, Q58)

flow:  T6.3 ─> T8.1 ─> T8.3 ─> T8.4 ─┐
       T5.4 ─> T8.2 ─────────────────┴─> T8.5
```
