# Layer 1 — API

Mirrors `index.md` TODO IDs **T1.1–T1.3**. Q59 (supported-subset protocol
compatibility) is the forward governing constraint; Q2's full-conformance
goal is historical. Every supported resource, serialization, and auth path
must be wire-compatible with upstream kubectl/kube-rs, without implying
complete Kubernetes API coverage.

---

## T1.1 — 资源模型与 API group schema

- **目标 / Goal**
  A Rust resource model faithful to Kubernetes API machinery: `TypeMeta`,
  `ObjectMeta`, `ListMeta`, GVK↔GVR, and byte-faithful JSON +
  StrategicMergePatch semantics.

- **核心实现 / Core implementation**
  - Built on `kube-core` 4.x + `k8s-openapi` 0.28 (`v1_32` feature) core
    types; add our own schema registry for init-pro API groups
    (`init-pro.io/*`) and pass-through for native groups.
  - **Wire format = JSON-only for v1 (decision Q10):** API server, etcd
    storage, and watch all use `application/json`. protobuf is explicitly
    deferred — see `decisions.md` Q10.
  - `ApiVersion` parsing + GVK↔GVR helpers; `SchemaRegistry` mapping GVK →
    type info (kind/resource/plural/list-kind/scope) for core/v1 types
    (Pod, ConfigMap, Secret, Service, Namespace, Node, Event).
  - Byte-faithful JSON round-trip (serde) on a fixed object set; StrategicMergePatch
    core algorithm (containers/volumes/labels by merge-key) + JSONPatch fallback.
  - OpenAPI/v2 schema discovery skeleton (served by T1.2; full `kubectl explain`
    is gated behind a running server — see Q10 consequences).

- **验收手段 / Acceptance**
  - `cargo test` JSON round-trip equality (deserialize → serialize → bytes
    equal canonical fixtures) on Pod/ConfigMap/Namespace representative objects.
  - GVK→GVR conversion round-trips without information loss.
  - StrategicMergePatch: container list merges by name, volumes merge by name.
  - **Deferred to T0.6/T1.2:** `kubectl get --raw` + `kube-rs` round-trip
    (needs the HTTP server); `kubectl explain pods.spec` (needs discovery +
    running server — recorded in Q10).

- **状态 / Status** — done
- **证据 / Evidence** — `crates/api`: GVK/GVR wrappers (`gvk.rs`),
    schema registry (`schema.rs`), JSON round-trip (`serde_ext.rs` +
    `tests/json_fidelity.rs`), StrategicMergePatch (`patch.rs`), `init-pro.io` CRD types
    (`initpro.rs`), discovery doc builders (`discovery.rs`). 39 tests in
    `api` + 1 in `cli`; `cargo test --locked --workspace`
    181 green; `cargo clippy --workspace --all-targets -- -D warnings` clean.
- **卡点 / Blockers** — Resolved by **Q10** (JSON-only v1; protobuf deferred).
- **依赖 / Depends on** — T0.3

---

## T1.2 — APIServer 核心 (REST + kubectl 真实交互)

- **目标 / Goal**
  A working API server: etcd-backed REST handlers for supported core resources,
  supporting `kubectl get/apply/watch` and `kube-rs` clients (Q59
  supported-subset, protocol-level acceptance).

- **核心实现 / Core implementation**
  - `axum`/`hyper` front-end exposing `/api`, `/apis/*`, `/api/v1/...`.
  - Generic REST storage: each resource maps to etcd keys
    (`/registry/<group>/<version>/<resource>/<ns>/<name>` — upstream layout).
  - Watch: etcd watch → filter/project → chunked `application/json` stream
    with `resourceVersion` monotonicity.
  - `apply` (server-side): field manager + StrategicMergePatch
    (hardest semantic; reuse upstream patch library semantics).
  - Admission webhook seam (no-op default for v1).

- **验收手段 / Acceptance**
  - End-to-end script: `kubectl apply -f pod.yaml`; `kubectl get pod -oyaml`;
    `kubectl get pod -w` (assert events stream); `kubectl delete`.
  - kube-rs example binary does the same against `init-pro`.
  - All cases pinned in T0.6 golden.

- **状态 / Status** — done (T1.2a discovery, T1.2b CRUD+watch, T1.2c server-side apply all complete)
- **证据 / Evidence** — Sprint 10: T1.2a discovery handlers landed (T0.6 golden 4/4). Sprint 10.5: T1.2b REST CRUD + watch landed in `crates/apiserver/` — `api_app()` builds the full router (discovery + CRUD + watch routes) over `Arc<dyn StorageBackend>`; `AppState` resolves resource paths, `collection.rs` (create/list/watch), `item.rs` (get/replace/delete/patch). Handlers: resourceVersion CAS on PUT/DELETE (409 on stale), strategic-merge/merge/JSON PATCH, namespace auto-injection, key-cursor list pagination, live-watch chunked stream (ADDED/MODIFIED/DELETED). 15 apiserver integration tests + 1 watch streaming test (real TCP). `cli/runtime.rs` constructs `EmbeddedStorage` and passes it to `serve()`. Server-side apply field-manager = T1.2c (next). Sprint 11: T1.2c server-side apply landed — `crates/api/src/apply/` (`field_set.rs` FieldTree/FieldsV1 extraction keyed by merge-key; `mod.rs` `apply_object` merge/conflict/prune + `get_managed_fields`/`set_managed_fields` round-trip) + `crates/apiserver/src/apply.rs` (PUT/PATCH dispatch on `application/apply-patch+yaml`: 201 create / 200 update (CAS) / 409 conflict / `force` ownership steal). +15 tests (8 api + 7 apiserver); golden G13/G14 → 14/14. T1.2 → done.
- **卡点 / Blockers** — Server-side apply field-manager complexity; opt-in
    scope for v1.
- **As-built (长稳清扫 2026-11-26, P-D A1/A7 + P-E/F 修复)** — A1 分页:
  LIST 曾按 `mod_revision` 序切片却用 key 游标 (重发/漏发), 现在先按 key
  排序再分页 (`collection.rs`)。A7 请求硬化: `hardened()` 最外层
  `TimeoutLayer` (`REQUEST_TIMEOUT` 1800 s → 504) + 并发上限
  (`MAX_IN_FLIGHT` 1024, 超出 load-shed → 503), 错误体为 `metav1.Status`。
  watch `timeoutSeconds` (上限 `MAX_WATCH_SECONDS` 3600) 由服务端到点结束
  流 (200), 不再只靠客户端断开。

- **As-built (RSS 定性评审 2026-11-27, 新发现)** — merge-patch 并发 409:
  `item.rs` `do_patch` 以刚读 revision 做 CAS, 冲突即 409 且不重试 (上游
  apiserver 对无 `metadata.resourceVersion` 前置条件的 PATCH 内部重读重放)。
  常速独立 soak 三跑 0 次 (2026-11-28 的 10800 s 干净跑 8595 轮亦 0 次);
  20× hammer 18/9531; **与 hammer 并行的 1 h 常速跑出现 2 次** — 并行负载
  抬高服务端写延迟, 放大竞态窗口。客户端可重试、无数据损失, 属 Q59 线行为
  差异; 待裁决是否补有界重试 (重读 + 重放, 上限 ~5, 耗尽仍 409)。证据:
  CHANGELOG 同日「新发现 (评审登记)」+「10800 s 决定性跑登记」。

- **As-built (RSS 10800 s 决定性跑 2026-11-28, 正式缺陷)** — 常速干净跑
  (`SOAK_SECONDS=10800`, `script=5ae69a5`, 无并行负载) SK3 FAIL: RSS 53M 首 /
  217M 峰 / 200M 末 (超临时预算 +160M); 仅 2 次 flush 的谷底 113M → 196M
  (+83M/周期), 无封顶 → **RSS 为正式缺陷** (不随 flush 回收的慢增长结构,
  非缓存预热); 机制待 heap profile (block cache/SST index/filter、按 revision
  增长的内存结构、arena 碎片)。对照 (g) `MALLOC_ARENA_MAX=2` 1200 s hammer:
  谷底 75→176→184M — 分配器只压低绝对水平 (峰 194M vs 默认 346M), 不消除
  抬升; 候选 ① 单独不足以修复。SK2 8595 轮 0 错 (常速无 409); hammer 无
  并行负载仍 411/15986 次 409 → 409 加速由写速率/revision 数驱动。证据:
  CHANGELOG 同日「10800 s 决定性跑登记」+ (g)。

- **对照证据 (最终代码 1200 s 高强度 soak, 2026-11-28 20:05; 不关 RSS)** —
  最终工作树二进制, `SOAK_SECONDS=1200 SOAK_ITER_SLEEP=0.02 SOAK_WATCH=1`
  (与 v4 同款 net/mount/pid 隔离; 日志 `/tmp/soak-final-code-1200.log`,
  `script=da0da2a`): **PASS 7/7, 1203 s** —— RSS 67M 首 / 140M 峰 / 140M 末
  (界 首+160M), 40 样本单调抬升、30 s 采样未见 flush 谷; 3761 轮 ERRS=0;
  fd 26→26, threads 52→52; SIGTERM 0 s exit 0; 重启存活 (observedTag=b3751)。
  这是 0.02 s pacing 高强度**诊断档** (吞吐 ≈3.1 轮/s, 受 `SOAK_WATCH=1` 的
  watch drain 限制, 与历史 `SOAK_WATCH=0` hammer 跑不可比), **不是** 10800 s
  常速证据: **RSS OPEN 不变**, 仍需 10800 s 常速复验 + heap profile (全文:
  CHANGELOG 同日条目 / phase-4-closure §14)。**代码面前缀**: 本条与上一条
  (v4 / 1200 s) 登记的都是 2026-11-29 追加审阅修复**前**的代码面。

- **As-built (post-review 2026-11-29, 10800 s 常速 r3: 受污染 FAIL, 仅诊断)** —
  修复后二进制 (sha256 `b06e29e9…`, 源码指纹前后 `eeb5636e…`; 2026-11-29 批修复后、
  **R1/G61 轮修改前**代码面), `SOAK_SECONDS=10800
  SOAK_ITER_SLEEP=1 SOAK_WATCH=1`, 默认 allocator, RSS bound 160,
  `script=da0da2a`; 日志 `/tmp/soak-post-review-10800-r3.log`, 10:05:43 → 13:06:45,
  `FAIL soak-e2e (7 checks, 10861s)`, rc=1。宿主外部编译首个/末个记录窗口
  10:06:43/13:06:38 (中间有清洁窗口); env-monitor 327 窗口 139 个有 cargo/rustc;
  结束 load 84.50/117.74/167.02; r1/r2 观测到外部编译即主动 ABORT)。与本卡相关的观测:
  **SK2 FAIL** 6369 轮 / ERRS=208 —— 全部 api error 自 t≈7900 s 起, 208 = 112 个
  `-> 000` (curl 未得到 HTTP 响应: 首例 `delete soak-cm-5985 -> 000`; 112 =
  create 48 / replicas=N 44 / delete 10 / patch 6 / bump 4) + 96 个 `-> 404`
  (紧随 create 000 之后对同一对象的 patch/delete, 级联; 无其它状态码)。形态与外部编译抢占下的客户端
  超时一致, 但**不在污染下归因** (既未证明是服务端缺陷, 也未证明不是;
  2026-11-28 已落地的 PATCH 有界重放在该跑中未单独计量)。
  SK3 PASS 49M/113M/88M (360 样本, 回落 96→80M @2529 s、113→54M @5342 s) 但
  **不关闭 RSS**: 历史清洁 `/tmp/soak10800.log` 仍 6/7、SK3 FAIL 53/217/200M。
  SK6 FAIL `exit=-1 after 21s` (首实例 13:06:04 SIGTERM 后 server.log 未见
  drain 完成行) —— 首次观测到 drain 预算超时, 同样仅在污染下, 不作结论。
  **RSS OPEN 不变; 清洁 10800 s 验收当时仍阻塞** (当时口径; 下方 2026-12-01b soak r1 PASS 条自
  2026-12-01c review-fix r2 起亦为旧代码面历史, r2 代码面的清洁 soak PENDING, 见下方 review-fix r2
  条; 2026-12-01 清洁 r4 条为旧代码面历史) (全文: CHANGELOG 同日条目 / phase-4-closure §15)。

- **As-built (2026-12-01, 清洁 10800 s 常速 soak r4 PASS 7/7; 历史 SK3/RSS 验收阻塞
  在该代码面关闭; 仅证据, 无代码改动)** — 2026-11-30 再评审修复 III 代码面 (未提交
  工作树), `scripts/soak-e2e.sh` (`script=da0da2a` = HEAD 未改), `SOAK_SECONDS=10800
  SOAK_ITER_SLEEP=1 SOAK_WATCH=1`, 默认 allocator, `SOAK_RSS_BOUND_MB=160`, 30 s
  采样, 完整 net/mount/PID ns + 双信号复位 (`env --default-signal` + `unshare
  --net --mount --pid --fork --mount-proc`, lo + dummy0), 非宿主网络; 日志
  `/tmp/soak-review-fixes-clean-10800-r4.log`, 2026-11-30T23:53:40+08:00 →
  2026-12-01T02:53:55+08:00, rc=0, **`PASS soak-e2e (7 checks, 10801s)`**。溯源:
  独立二进制 `/tmp/init-pro-soak-review-fixes-clean-10800-r4` sha256
  `48cbc52390f749172afc2b10654389ab2a8c14cd5f8d4024c68c4fd88dd7e968` 与
  `target/debug/init-pro` 前后相等; 源码指纹前后 `1d07225b…` 一致 (仅描述测试窗口内
  的被测代码)。与本卡相关的观测: **SK2 8606 轮 (界 5400) ERRS=0** —— 清洁常速下
  客户端侧全程零 api error (与 2026-11-28 清洁跑 8595 轮 0 错同量级; 常速下本就不
  触发 409, 不构成 PATCH 有界重放被触发或 hammer 级 409 的压力证据);
  **SK3 RSS 50M 首 / 136M 峰 / 102M 末** (359 样本, 界 首+160 = 210M, 峰值在界内) ——
  对比 2026-11-28 清洁跑 53/217/200M (超界): 本代码面 10800 s 常速下未见超界, 但
  2026-11-28 观测到的慢增长结构**机制未做 heap profile**, 本 PASS 是验收证据,
  **不是** heap 根因修复或对未来代码面的保证; SK4 fds 26→28; SK5 threads 50→50;
  SK6 SIGTERM → exit 0 in 1 s (r3 的 `exit=-1 after 21s` drain 超时在清洁窗口下未复现,
  仍不作根因结论); SK7 重启存活 (`observedTag=b8596`, keeper 保留)。清洁性: 独立
  宿主监控 360 窗口零 cargo/rustc/sqlite/libsql/fio/dd/rsync 命中, 无污染/ABORT;
  跑后宿主 cni0/默认路由/iptables 不变, 无残留进程/挂载。历史 `/tmp/soak10800.log`
  6/7、r1/r2 中止、r3 污染 FAIL 记录原样保留。全文: phase-4-closure §18 / index
  2026-12-01 条目 / decisions Q33 注记。

- **As-built (follow-up 2026-11-28, PATCH 冲突重放)** — merge-patch 并发 409
  的「待裁决是否补有界重试」已落地: `crates/apiserver/src/patch_conflict.rs`
  把 PATCH 分成两类 —— (a) **无显式 `metadata.resourceVersion` 前置条件且可
  安全重放** (merge / strategic / 无 RV 的 json-patch): CAS Conflict 后重读
  最新对象并把同一 patch 重放, 最多 `MAX_PATCH_CONFLICT_RETRIES = 5` 次, 耗尽
  仍返回原 409; 每趟都从新读的 JSON 开始, 并发写入者的字段不会被覆盖或复活。
  (b) **显式 RV / SSA (`apply-patch+yaml`) / 不可重放语义**: CAS Conflict 时
  直接返回 409、不自动重放 (前置条件匹配则正常写入, 并非任何情况下都 409), 绝不
  重放。JSON-Patch `test /metadata/resourceVersion` 针对 **GET 投影后的
  `current.mod_revision`** 判定 (stale → 409, 零写入), 而非原始 blob 里缺失/
  过期的嵌入 RV; wire-only RV 在落盘前剥离。非法 RV (非字符串、负数、浮点、
  bool、数组、对象、`"abc"`) → **400 Invalid** 且在任何读写之前, 绝不当作
  「无前置条件」。`NotFound`/后端错误不是冲突, 保留各自状态码。回归:
  `tests/patch_conflict_retry.rs` (重放保住并发字段 / 持续冲突有界 6 GET+6
  write 后 409 / 显式 RV 不重试 / 删除竞态 404 / json-patch 重放) +
  `tests/patch_rv_precondition.rs` (新鲜 RV test 成功 / 陈旧 RV test 409 零写
  / PUT 后 stale 嵌入 RV 不作判据 / wire-only RV 剥离 / 非法 RV 400) +
  `patch_conflict_support/`; 已入 workspace 总门禁 (v4: 1859 passed / 0 failed)。
- **既存残留 (登记 2026-11-29 R1/G61 轮复核; 该轮未修、无代码改动; **已于 2026-11-30
  再评审轮闭环, 见下条**)** — 上述有界
  重放只接在通用 `item::do_patch` 路径上; `node_status.rs` 的
  `PUT|PATCH /api/v1/nodes/{name}/status` 是**单次 CAS 专用路由** (自读
  `mod_revision` → `item::apply_patch` 到 scratch 副本 → 只回写 `.status` →
  `store.update(.., cas_rev)` 一次, 冲突即 409, 不经 `do_patch`), 因此**不覆盖**在
  重放之内; kubelet 心跳撞上并发写仍会拿到一次 409 (客户端 GET-modify-PUT 重试
  兜底)。属 Q59 线行为差异, 待裁决是否补同样的有界重放, 勿据 R1/G61 条目宣称
  已修。R1/G61 轮终版 all-gates
  (`/tmp/all-gates-r1-g61-final-20261129.log`, RESULT PASS, workspace 1878/0/0,
  clippy -D warnings PASS, 该轮代码面) 是回归证据, 但门禁内**没有**针对
  `node_status.rs` 并发 PUT/PATCH 冲突重放的用例 —— 它**不证明**该专用路由的冲突
  重放, 一次 409 的行为与上述残留在该代码面原样不变。
- **As-built (再评审 2026-11-30, Node `/status` PATCH 有界重放 + DELETE RV 严格解析;
  上一条残留闭环)** — (1) `node_status.rs` 的 `PATCH /api/v1/nodes/{name}/status`
  不再是单次 CAS 专用路由, 与通用 `item::do_patch` 共用**同一个**
  `patch_conflict::replay_patch` 状态机: 无调用方 `metadata.resourceVersion` 前置
  条件 → CAS 冲突在 fresh 重读对象上重放 (每轮 re-GET), 上限
  `MAX_PATCH_CONFLICT_RETRIES = 5`, 耗尽仍返回原 409; 显式 RV 前置条件 → 单次尝试
  (stale RV 立即 409, 零成功写入), 调用方 RV 即存储 CAS 版本; JSON-Patch
  `test /metadata.resourceVersion` 对 GET 投影后的 live `mod_revision` 判定 (非原始
  blob 里被剥离/过期的嵌入 RV); 非字符串/畸形 RV → `400 Invalid` 且先于任何读写;
  仍只写回 `.status` (metadata/spec/typeMeta 改动丢弃), admission 对最终落盘对象
  执行。**PUT** `/status` 语义不变。回归 `tests/node_status_patch_conflict.rs`
  (10 项, 驱动**真实 axum handler**: 进程内 oneshot + `patch_conflict_support/`
  故障注入 backend, 冲突确定性; 覆盖 stale/fresh merge RV、live/stale json-patch
  test、无前置条件冲突在新基座重放、重放中被删 404、预算耗尽 409、非字符串 RV
  400、缺失节点 404; `seed_node` 走 status 路径、读取走 item 路径 —— status 子资源
  无 GET) + `tests/node_status.rs` 补 generic-route 对照 (错误路由会静默测错契约)。
  (2) **DELETE `?resourceVersion=` 严格解析** (`item.rs::delete_cas_revision`): 旧
  实现 `.ok()` 吞掉畸形值 → **静默无条件删除**; 现在与 PUT/PATCH 的
  `metadata.resourceVersion` 同一规则 —— 畸形值 (`"abc"`/负数/浮点/指数/bool/溢出/
  带空白) → `400 Invalid` 且**先于存在性查找** (缺失对象亦 400 而非 404), 对象
  字节不变; 省略或空串仍是既有无条件删除 (`Preconditions.ResourceVersion == ""`)
  —— **当时口径; 自 2026-12-01 review-closeout 起改为 fresh-read 有界 CAS, 不再有任何
  无条件删除, 见下方 review-closeout 条**;
  匹配 RV → 删除 (200 + 后续 404); stale RV → `409` 零写 (硬删与 finalizer 软删
  两路, 不盖 deletionTimestamp); `?resourceVersion=0` 维持既有 409 契约 (已登记、
  刻意不编码的上游分歧, 本修复不改)。回归 `tests/delete_rv_precondition.rs`。
  证据: 再评审终版 all-gates (`/tmp/all-gates-review-fixes-final-20261130.log`, gate
  目录 `/tmp/init-pro-all-gates.SYUHyp`, 22:52:55 → 23:16:20 rc=0, RESULT PASS,
  gates=11 rows=33 fails=0 skips=0): workspace **1984/0/0** (apiserver lib 126/0 +
  上述集成套件), clippy -D warnings PASS, golden 97/0; 源码指纹前后 `57a3462e…`
  一致 (仅描述测试窗口内的被测代码)。宿主监控记到外部 sqlite 条目 + 1 个外部编译器
  窗口 → **正确性证据, 非清洁性能/长稳证据** (all-gates 口径不变; 同一代码面的清洁
  10800 s 常速 soak r4 见上方 2026-12-01 条); 代码未提交。
- **As-built (review-closeout 2026-12-01b; supported-API 写路径的 CAS / 所有权 / dryRun
  线补齐, Q59 子集内不改上游 status/error 语义; 实现落盘, 无状态变化)** —
  (1) **DELETE 一律 CAS** (`item_delete.rs`): 上一条「省略或空串仍是无条件删除」自本轮起
  **不再成立** —— 无调用方 RV 的 DELETE 不再发无条件 `delete(key, None)`, 每次尝试从 fresh
  读开始, 以该读的 revision 作 CAS (软删戳 / 剥 marker / 硬删同一条规则), 丢 CAS (并发
  finalizer 写、陈旧 marker 竞态) 则重读并在最新对象上**重判删除模式**, 有界
  `MAX_DELETE_RETRIES = 3`, 耗尽 → 409 Conflict; 显式 RV 保持严格 (畸形 → 400 先于任何
  读写, 缺失对象亦 400; stale → 409 零写; 其后任何丢 CAS 直接 409, 不在调用方没见过的
  revision 上重放; `rv=0` 仍 409)。finalizer 完成后的硬删 (`item::finalize_if_complete`)
  同样以读 revision CAS。(2) **`v1.DeleteOptions` body** (`item_delete_options.rs`):
  `preconditions.uid` / `preconditions.resourceVersion` / `propagationPolicy` / `dryRun`
  与 query 合并 (`kubectl delete --cascade=orphan` / client-go 形态); 空 body / `{}` /
  `null` 完全兼容; 畸形 body → 400 先于任何读写; **同一选项 query 与 body 取值不同 →
  400** (不做静默选择); uid 对刚读对象不匹配 → 409 零写。(3) **`deletionTimestamp` /
  finalizers 服务端拥有** (`deletion.rs`, POST / PUT / PATCH / SSA / status 子资源 /
  `pods/binding` 共用纯函数): 非终止对象加戳 → 400; 终止对象清/改戳 → 409 (省略或
  `null` = 无意见, 恢复存储戳); 终止中新增 finalizer → 409; 畸形 `metadata.finalizers`
  → 400; POST 带 `deletionTimestamp` → 400 (刻意登记的子集差异)。(4) **Orphan marker
  服务端拥有** (`item_orphan.rs`): client 写植入 marker → 400、剥离 → 恢复存储 marker;
  finalizer 门控对象的 marker 与软删戳**一起持久化** (后续任何写者的完成删除都携带它);
  硬删失败则 marker 按读 revision CAS 回滚 (有界 `MAX_MARKER_ROLLBACK_ATTEMPTS = 3`);
  body 无法承载 marker → 422 而非静默无 marker 删除 (fail-closed); 写后校验。(5) **UID/RV
  围栏含无 RV PUT** (`deletion::uid_mismatch` + `item.rs` PUT / PATCH / SSA +
  `node_status.rs` / `pod_status.rs` status): 无 RV 的 PUT 也是 fresh 读 + CAS (此前
  `if_revision = None` 盲写, 覆盖读后落地的并发写); uid 不匹配 → 409 零写, 空 uid =
  无意见 (kubelet 心跳不受影响)。(6) **dryRun** (`dry_run.rs`): 非 DELETE 写路由的
  `?dryRun=All` → **400 Unsupported** 先于任何读写 (此前静默忽略并执行**真写**); 非 `All`
  值 / 重复 key → 400; DELETE 路由保持真投影 (`dry_run_response`, 零写、不动隧道状态)。
  (7) SSA create 的 `metadata.resourceVersion` 必须为空 (`apply.rs`, 400)。回归 (真实 axum
  handler + 进程内 `EmbeddedStorage` / 故障注入 backend): `tests/delete_cas_retries.rs` 11 /
  `delete_options_body.rs` 8 / `delete_rv_precondition.rs` 7 / `delete_marker_persistence.rs`
  6 / `deletion_timestamp_apply.rs` 4 / `deletion_timestamp_create.rs` 2 /
  `deletion_timestamp_guard.rs` 8 / `finalizer_completion.rs` 5 / `orphan_marker_preserve.rs`
  4 / `orphan_marker_rollback.rs` 6 / `patch_rv_precondition.rs` 7 / `put_rv_precondition.rs`
  7 / `put_cas_interleave.rs` 5 / `uid_fence.rs` 4 / `dry_run_writes.rs` 4 /
  `dry_run_subresources.rs` 1。证据 (本卡对本轮 all-gates 的唯一一次引用): review-closeout
  all-gates r1 (`/tmp/all-gates-review-closeout-r1.log`, 2026-12-01 06:55:35 → 07:19:58 +08,
  rc=0, `RESULT: PASS`, gates=11 rows=33 fails=0 skips=0): workspace **2198/0/0** (apiserver
  lib 144/0 + 上述集成套件), clippy -D warnings PASS, golden **97/0**; 源码指纹前后
  `c2087720…e7fa7` 一致 (仅描述测试窗口内被测代码); 宿主监控 49 窗口
  `external_heavy_io=none` → **正确性 + 该窗口清洁证据, 非 10800 s 长稳证据** (上方
  2026-12-01 清洁 r4 PASS 与 11-30 的 1984 all-gates 均为本轮修改前代码面; 本代码面的清洁
  10800 s 常速 soak 已 **PASS 7/7** — review-closeout r1 (`/tmp/soak-review-closeout-clean-10800-r1.log`,
  2026-12-01 07:56:46 → 10:56:46 +08, rc=0; 与 all-gates r1 同一二进制 `ec9cd21…`; 本卡相关:
  SK2 8516 轮 ERRS=0, SK3 RSS 49/136/115M 首/峰/末 界 209M, fds 26→28 / threads 52→52,
  SIGTERM exit 0; 非 heap 根因结论; 全文见 00 卡 T0.6 review-closeout soak 条)); 代码未提交。
  全文: decisions Q59 注记 / phase-4-closure §19。
- **As-built (review-fix r2 2026-12-01c; SSA 子资源身份 (T1.2c); Q59 子集内不改上游语义; 实现落盘,
  无状态变化)** — `api/apply/mod.rs`: `ManagedFieldEntry` 增可选线上字段 `subresource`
  (`skip_serializing_if` none; 缺省 / 空串 = 主资源, 主资源条目**不出现**该字段); 归属 / 冲突 /
  prune 按上游 `(manager, operation, subresource)` 三元组键控 —— 同一 field manager 在主资源与
  `status` 子资源上各自独立持有 fieldsV1, 互不冲突也互不 prune。修前: kubelet 以同一 manager 名
  main → `nodes/status` → main 时, status apply 会用 `f:status` **替换**其主资源 Apply 条目, 下一次
  main apply 随即 prune 掉 status 与其不再「拥有」的主字段 —— 数据丢失序列。调用面: `nodes/status`
  的 PATCH apply 路由传 `ApplyOptions::subresource = Some("status")` (`apiserver/node_status.rs`);
  主资源 apply (`apiserver/apply.rs`) 恒为 `None`; `pods/status` 目前只有 PUT、无 apply 路由 (api
  crate 文档以它举例, 不构成路由承诺); 主资源 apply 带 `.status` 仍登记 `f:status` 的既有收窄不变。
  回归: `api/tests/apply.rs` +3 → 11 (`subresource` 可选线上字段 / main→status→main 保留双归属 /
  冲突 · force · prune 限定在子资源内), `apiserver/tests/node_status_apply_ownership.rs` 2 (真实
  路由 main→status→main)。**证据状态**: r2 实现落盘, **all-gates r2 与新清洁 10800 s soak 均
  PENDING**; 上条 r1 all-gates / soak r1 证据为**旧代码面历史** (subresource 身份之前), 不迁移到
  r2。代码未提交。全文: decisions Q59 注记 / phase-4-closure §19。

- **依赖 / Depends on** — T1.1, T2.2

---

## T1.3 — 认证授权 (T1.3a TLS+静态 token + T1.3b RBAC supported-subset, Q47/Q59; S50 落地)

- **目标 / Goal**
  Authn/Authz compatible with kubeconfig, bearer tokens, and RBAC
  (`Role`/`RoleBinding`/`ClusterRole*`) — delivered as a Q59
  supported-subset; 子集外项见下方留白清单与 phase-4 §6 台账。

- **核心实现 / Core implementation (as delivered, S50)**
  - **T1.3a — TLS serving + 静态 token 认证 (Q47 LOCKED)**: `rcgen
    0.13.2` 直依赖 (features crypto/pem/ring) 自签 CA + serving cert
    (SAN localhost/127.0.0.1 + `--tls-san` 追加), `tokio-rustls`
    acceptor 挂 axum (`apiserver::tls`); `--token-file`/
    `INIT_PRO_TOKEN_FILE` wired 为 kubeadm CSV
    (`token,user,uid,"groups"`，引号内逗号分隔组)，**fail-closed** —
    文件不可读/畸形 → server 拒绝起播 (rc=1, 日志
    `refusing to serve unauthenticated`)，绝不退化为无认证服务; CA 落盘
    `<data-dir>/server/tls/server-ca.crt`。serve.rs 重构为
    `ServeOptions` (h2c/TLS 双姿态)，就绪日志保 `discovery listening`
    子串 (golden/e2e 起播判据)。
  - **kubectl https + kubeconfig (Q47)**: 单 rustls 栈 (ring
    provider，无双栈)；**仅信任 kubeconfig `certificate-authority`**
    (无 CA 的 https 是硬错误 `kubeconfig server is https:// but
    carries no certificate-authority (Q47)`，不落系统 CA); kubeconfig
    server/CA/token 三字段起步 (完整 parity = Q47 显式弃置)，server
    优先级 flag > `INIT_PRO_SERVER` > kubeconfig > DEFAULT_SERVER。
  - **T1.3b — RBAC 授权 (Q59 supported-subset)**: `api::rbac` 四 wire
    类型 (Role/RoleBinding/ClusterRole/ClusterRoleBinding);
    `apiserver::authz` 授权中间件 (verb/resource/group/namespace/name
    属性匹配 + 非资源 URL 规则) + `authz_bootstrap`
    (cluster-admin@system:masters + system:node@system:nodes，kubelet
    token 开箱可用)；**discovery 条件注册** — RBAC 组与
    ServiceAccount 仅在 `--token-file` armed 时注册
    (`served_schema(auth_armed)`)，默认姿态 golden G02/G03 字节 pin
    不变 (G112 交叉断言)。
  - **P3 节点侧 token 透传**: agent `--token`/`INIT_PRO_TOKEN`
    (WiredShared，server 侧传 None) → run_agent/run_supervised →
    kubelet (`KubeletConfig::with_server_token`；
    `HttpJson::with_token` 于 `request_head_ct` 单一 chokepoint 注
    Authorization，request+watch 全覆盖) +
    `AgentRunnerConfig.server_token`; flanneld 不读 env token，走生成
    kubeconfig (`<data-dir>/agent/flannel/kubeconfig.yaml`，
    `user.token` 白名单校验)；flannel_keeper 带 token 起 keeper。
  - **Q59 子集外 (显式留白，phase-4 §6 standing)**: x509 客户端证书
    authn、bootstrap token 动态轮转、webhook authn/authz seam、
    anonymous 显式关断面、`kubectl auth can-i`。

- **验收手段 / Acceptance (as delivered)**
  - `scripts/auth-e2e.sh` **A1-A7** (真机): authn 401 (匿名/坏
    token) → RBAC allow/deny 矩阵 (nobody 403 / admin CRUD / kubelet
    node 写) → 非资源 URL allow → armed discovery
    (`rbac.authorization.k8s.io` + `serviceaccounts`) → TLS + kubectl
    kubeconfig 三态 (CA 信/无 CA 硬错/h2c 拒) → fail-closed。
  - golden `suites/auth.sh` **G107-G113**: SRV2 `--token-file` 三
    token CSV 的 wire 姿态 + G112 交叉断言主 server (未 arm) 不含
    RBAC/SA + G113 teardown 稳定性；默认 h2c 基线字节不动。
  - parity t78-auth (`server --token-file --tls-san`); 单测: rcgen
    生成/CSV 解析/authz 矩阵/kubeconfig 三态/server 优先级链/flannel
    kubeconfig 注入/kubelet 每 head 一枚 token stamp。

- **状态 / Status** — done (S50, 2026-11-21)
- **证据 / Evidence** — auth-e2e A1-A7 ✓; golden 75/75 (+G107-G113)
  ✓; parity 28/28 (t78-auth) ✓; workspace tests 1404/0 ✓;
  CHANGELOG S50。
- **卡点 / Blockers** — none
- **依赖 / Depends on** — T1.1
