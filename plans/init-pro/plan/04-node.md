# Layer 4 — Node / Agent (containerd + kubelet + CNI)

Mirrors `index.md` TODO IDs **T4.1–T4.10**: bundled containerd + CRI,
the kubelet equivalent, CNI networking, netpol, node registration, pod
log layout, env/probes/resources/volumes hardening. The built-in
engine track (T4.11–T4.14) lives in `plan/04b-builtin-engine.md` —
split out of this file at T4.14 (file-size limit), same 7-field card
format.

---

---

## T4.1 — containerd bundling 与 CRI 实现

- **目标 / Goal**
  Bundled containerd (single binary, Q1) exposing a CRI socket the kubelet
  equivalent talks to (k3s `pkg/agent/containerd/` parity).

- **核心实现 / Core implementation**
  - Embed containerd via T0.2; configure
    (`link_repos/k3s/pkg/agent/containerd/config_linux.go` parity).
  - Supervise as `init-pro containerd` (multicall alias, T0.1).
  - CRI plugin enabled; init-pro kubelet uses the CRI gRPC API.
  - Default runtime class + image pull policy defaults.

  - **Spike (Sprint 15, Q24 — superseded by the as-built below):**
    `scripts/t41-containerd-spike.sh` (5/5) proved the chain — vendored
    containerd 1.7.20 + runc 1.1.13 + cni-plugins 1.5.1 staged k3s-style
    and booted through the multicall seam, CRI plugin `ok`.

  - **As-built (Sprint 16, Q25/Q26):** new `crates/runtime`:
    `config.rs` renders TOML v2 from `ContainerdConfigVars::for_data_dir`
    (CRI plugin enabled; `sandbox_image` from `INIT_PRO_SANDBOX_IMAGE`,
    default `registry.k8s.io/pause:3.10`); `stage.rs` does idempotent
    SHA-256 staging of the containerd tree (containerd, ctr, shims,
    runc, crictl, `aux/` cni-plugins) plus the CNI loopback conflist
    `10-init-pro.conflist`, with `vendor_bin_root` resolving
    `INIT_PRO_VENDOR_BIN` -> exe-relative `../../vendor/bin` -> cwd;
    `supervisor.rs` gates boot on socket health (UnixStream poll), backs
    off `base << restarts` capped at 5 s, resets the ladder after
    STABLE_AFTER 30 s, and drains via SIGKILL + bounded 10 s wait —
    deliberately **no SIGTERM step** (containerd child-reaping is not
    guaranteed for a foreign runtime; k3s kills the tree too — Q25).
    `infra::signal::Shutdown` is now **sticky** (fired flag +
    `Notified::enable`), fixing lost wakeups during select gaps for
    every consumer. CLI agent wiring calls `start_agent_runtime` and
    drains the runtime FIRST on shutdown; `init-pro crictl ...` /
    `init-pro ctr ...` are intercepted pre-clap and re-exec the staged
    peer with endpoint injection (`crictl_endpoint_args` /
    `ctr_address_args` in multicall). `crictl` v1.31.1 is pinned in
    `vendor/versions.toml` (sha256
    `0a03ba6b1e4c253d63627f8d210b2ea07675a8712587e697657b236d06d7d231`,
    staged like every peer).
    CRI client strategy per **Q26**: route B (crictl subprocess) now,
    route A (native gRPC, ~100-crate dep cost) only when T4.2 needs
    streaming/watch.

- **验收手段 / Acceptance**
  - `init-pro crictl ps` / `init-pro ctr` round-trips; a sandbox container runs.
  - As-built: runtime 17 unit + 2 integration tests
    (`crates/runtime/tests/supervisor_integration.rs`: kill -9 rebirth +
    crictl round-trip over the live CRI socket; SKIP, not fail, when the
    vendor bin is absent), multicall 15, golden **G24**
    (`scripts/golden-conformance.sh` — agent supervises containerd,
    `crictl version`/`ps` over CRI; sandbox-pull smoke SKIPs when the
    registry is unreachable).

- **状态 / Status** — done
- **证据 / Evidence** — runtime 17+2 / multicall 15 / infra 29 tests;
  golden G24; Q25/Q26 ADRs
- **卡点 / Blockers** — none (debt for T4.2: image pre-pull/airgap
  store, cgroup delegation, native CRI client trigger per Q26)
- **后续项 / Follow-up — FIXED (Sprint 28, Q24-Q26 域)** — supervisor 关停
  顺序竞态（Sprint 27 取证：慢的 pod teardown 被孤儿化 shim，宿主残留
  shm/overlay 挂载）按既定方向修复：**先停 task/sandbox → 等 CRI 清零 →
  再停 containerd**。两层根因均修：(1) 装配层——supervisor 只听共享
  Shutdown token，join 顺序只排 await 不排实际停机；改为专用
  `runtime_shutdown` token，cli drain 顺序 kubelet join → CRI sandbox 清零
  确认（`wait_sandboxes_gone` 5s 有界轮询，与 harness 宽限窗对齐）→
  trigger supervisor → flannel → anyhome（`crates/cli/src/runtime.rs`）。
  (2) teardown 形状——kubelet 收到 shutdown 原本直接 return；新增
  `sync::drain_sandboxes`（15s 预算内逐 sweep：每个 sandbox **先 stop/rm
  其容器 task，再 stopp/rmp**；NotFound 容忍、瞬态拒绝 250ms 退避下个
  sweep 重试）。task-first 是承重墙：对带 RUNNING 容器的 sandbox 直接
  StopPodSandbox 会在请求内停活容器、撞破 crictl 2s 截止
  （DeadlineExceeded），rmp 随即 "is running" 弹回；同步路径因 `plan`
  分周期 teardown 从未踩到。harness `purge_run_shims` 退化为
  `assert_no_run_shims`（残留 = FAIL；杀/umount 仅为测试主机卫生，四个
  per-suite 调用点同批转换）。验收证据（当次复跑）：压负载（nice 19 双
  忙循环）3× golden **39/0 全绿、exit 0、`zero-shim-leftovers` 零触发、
  无需 purge 兜底**；微 e2e 实测 drain 时序 `teardown done(sandboxes=1)
  → CRI drained(13ms) → containerd drained`，随后 datadir shims=0
  mounts=0（对照：一次性 stopp/rmp 下 shims=1 mounts=2）。Tests: 935 →
  940（NEW `tests/sync_drain.rs` 5 例，含容器先于 sandbox 的顺序回归钉）。
- **As-built (长稳清扫 2026-11-26, C12/C13)** — `runtime/supervisor.rs`
  `spawn_error_is_fatal` (NotFound / PermissionDenied / InvalidInput →
  `SuperviseExit::FatalSpawn`, 坏 bundle 不再无限重试) + `spawn_retry_plan`;
  `runtime/cri.rs` `bounded_output` (`kill_on_drop(true)`) 给每次 `ctr`
  调用上界, 超时映射 `CriError::Io`。
- **As-built (长稳清扫 2026-11-26, P-D C2)** — `runtime/cri.rs` 临时
  containerd 配置 (携带 Secret env) 改 `O_EXCL` + 0600 创建, 名字冲突走
  nonce 重试, 绝不写穿已存在的路径。

- **依赖 / Depends on** — T0.2

---

## T4.2 — kubelet 等价 (pod 生命周期 + status)

- **目标 / Goal**
  A Rust kubelet equivalent: pod sync loop, status reporting, volume mount,
  probes, eviction — API-compatible with what the API server expects.

- **核心实现 / Core implementation**
  - `init-pro-kubelet`: list/watch pods for its node, reconcile desired→actual
    via CRI (T4.1) + volume plugins.
  - Status上报 via `/api/v1/nodes/<name>/status` + pod status subresource.
  - Readiness/liveness/startup probes; graceful pod termination.
  - Node condition + capacity/allocatable reporting.

  - **As-built (Sprint 17, Scope A):** new `crates/kubelet` (15th
    workspace crate, pure-functional; 11 src files + 3 test files):
    `kubelet::spawn(cfg: KubeletConfig, cri: Arc<dyn CriBackend>,
    shutdown: infra::Shutdown) -> Vec<JoinHandle<()>>`,
    `KubeletConfig::new(server_url, node_name, data_dir)` (+
    `sandbox_image` from `INIT_PRO_SANDBOX_IMAGE`), and
    `kubelet::default_node_name()`. Minimal HTTP/1.1 client (`http.rs`
    + `framing.rs` chunked decoder) and watch stream (`watch.rs`):
    LIST+watch `/api/v1/pods` keeping a desired map filtered by
    `spec.nodeName == node` — own HTTP stack because the crate must
    stay dependency-light and the apiserver is HTTP-only (Q21).
    Level-driven sync loop (`sync.rs`/`exec.rs`) diffing desired vs
    CRI snapshot → sandbox/container actions; status builder
    (`status.rs`: phase Running/Pending, PodScheduled+Ready
    conditions, containerStatuses with `cri://` ids,
    restartCount=attempt); node registration + kube-node-lease Lease
    heartbeat (`node.rs`); status writes via `PUT pods/status`.
    CRI via the vendored crictl (**Q26** route B): `crates/runtime`
    gains `cri.rs` + `cri_json.rs` — a `CriCtl` driver implementing
    12 CRI ops (runp/stopp/rmp/create/start/stop/rm/ps/pods/images/
    import/pull/version-class) over the staged binary, plus a serde
    layer over `crictl -o json`; v1.31.1 quirks codified (`stop`/`rm`
    verb names, explicit `stopp` before `rmp`, default 2 s RPC
    timeout flake → explicit `--timeout` on stop).
    apiserver side: `PUT /api/v1/namespaces/<ns>/pods/<name>/status`
    subresource (`crates/apiserver/src/pod_status.rs`: read-first,
    merge only `.status`, CAS; 404/422/409 semantics). Agent wiring:
    `--node-name` flag; kubelet spawned from the agent branch when
    `--server` is `http://` (https:// URLs rejected with a warning
    and the kubelet skipped — keeps golden G24 green); subcommand-
    aware flag-strip filter; drain order kubelet → runtime →
    apiserver → controllers → scheduler.
    Workload image per **Q27**: `scripts/build-pause-image.sh` builds
    a static pause binary (gcc `-static -Os`) into a hand-assembled
    OCI layout — ref `init-pro.local/pause:0.1`, imported via the
    staged `ctr` into namespace k8s.io (`INIT_PRO_DATA_DIR=<dd>
    init-pro ctr -n k8s.io images import <tar>`), agent started with
    `INIT_PRO_SANDBOX_IMAGE=init-pro.local/pause:0.1`. CNI
    requirement: containerd CRI hard-fails `runp` unless the sandbox
    gets an eth0 IP → `crates/runtime/src/stage.rs` conflist changed
    loopback-only → bridge + host-local (10.42.0.0/24 subnet).
    Two bugs fixed (both exposed by G25): `pods/status` +
    `pods/binding` CASed on the stored blob's embedded
    `metadata.resourceVersion`, which lags `mod_revision` after any
    client read-modify-write (deterministic 409 loop) — now CAS on
    `entry.mod_revision`; apiserver graceful drain waited forever on
    open watch streams (the kubelet holds one) — now a 2 s
    `DRAIN_GRACE` deadline in `serve.rs`.
    Sprint 18 (S1) extension: the kubelet reports podIP/podIPs +
    hostIP=127.0.0.1 — `crates/runtime/src/cri_json.rs` parses
    `crictl inspectp` output (`PodSandboxInspect` + `cri.rs`
    `inspect_pod_sandbox`) and `crates/kubelet/src/status.rs`
    surfaces `status.network.ip`; the node object gained an
    InternalIP address (`crates/kubelet/src/objects.rs`).

- **验收手段 / Acceptance**
  - Golden (T0.6): run a Deployment pod to `Running`+`Ready`; kill the
    container, observe restart; delete pod, observe terminated.
  - As-built (Scope A): golden **G25** — exactly those three
    assertions (pod Running+Ready on the agent node; killed container
    restarted with a new id; deployment delete tears down to zero
    sandboxes), gated on vendor bundle + `cc`, SKIP-not-fail like
    G24. Tests: 551 → 631 workspace (kubelet 53; apiserver 48 → 51
    incl. +5 pods/status wire tests; +17 runtime CRI driver incl.
    live-containerd integration; new `tests/drain_deadline.rs`).

  - **As-built (Sprint 20, Scope B):** probes + volumes + pull policy
    + hostname landed (S1–S5): 探针引擎 `crates/kubelet/src/probes.rs`
    (399 行, HTTP-only `ProbeSpec`/`Tracker` 状态机, startup 门控 +
    readiness/liveness + liveness 失败→重启容器 + restartPolicy 门控
    + Ready 条件派生 + `ContainerView.exitCode` 透出)；卷
    `crates/kubelet/src/volumes.rs` (400 行, emptyDir 按 volume name +
    configMap/secret 投影按 object name + FNV-1a 内容指纹原地刷新 +
    sandbox 清理联动; `Mount` struct + `ContainerConfig.mounts`
    (Box 修复 large_enum_variant))；imagePullPolicy 默认化
    (`ContainerSpec.image_pull_policy` 解析时默认: latest/无 tag→
    Always, digest→IfNotPresent, 显式 Never; `ensure_image` 带 policy
    参数, sandbox 镜像恒 IfNotPresent)；`PodSandboxConfig.hostname`
    透传 = pod name (skip-if-empty, S4)。golden **G26a–d** 端到端
    (探针门控 Running+Ready、/fail → liveness 重启 restartCount≥1 →
    /healthz 恢复 + Ready、crictl stop → emptyDir 跨重启 bootcount==3、
    configMap 投影 + ECHO==pod name；echo 镜像确定性构建新增
    /healthz+/fail+/bootcount+CONFIG 行)。门禁 31/31 ×2 无 SKIP +
    ST1–ST6 6/6 + D1–D4 4/4 + clippy 0。

  - **As-built (Sprint 24, Scope C):** logs/exec 数据面走上游形状的三段
    链路 (**Q31**): (1) apiserver 中继 `crates/apiserver/src/pod_io.rs`
    (280 行) + `kubelet_hop.rs` (253 行)，路由
    `/api/v1/namespaces/{ns}/pods/{name}/log|exec`，寻址链
    Pod→nodeName→Node InternalIP + 注解 `init-pro.io/kubelet-port`
    (回退 10250)，hop 失败 → 404/502；(2) kubelet 局部监听器
    `crates/kubelet/src/server.rs` (364 行, axum 升正依赖) +
    graceful drain；(3) crictl 子进程 `runtime::CriCtl::exec_container`
    (`--timeout` 裸秒数修复, 非 0 rc 不当错误)。CLI 新增
    `--node-ip/--kubelet-port`（含 nop-strip 豁免）；kubectl 新动词
    `logs [-f|--tail] [-c]` / `exec POD -- CMD…`，`INIT_PRO_SERVER`
    env 回退全动词生效；`-f` 为客户端 250ms 轮询（记录在案的偏差）。
    缺陷修复：metadata.uid 此前无人分配 —— apiserver create、SSA 创建
    分支、controllers StorageClient.create 三处写入接缝统一注入。
    golden **G30** 四断言 → **38/38 全绿** (vendor+cc 门控; 随机端口
    证明注解寻址)。local-up.sh 单机 UX：健康后导镜像、REST 一键 demo.sh
    (kubectl apply/get 现仅 argoproj.io v1alpha1)、LOCAL_UP_DATA_DIR
    持久化模式。测试 workspace 903/0；clippy 0; parity 16/16;
    discovery ALL。

  - **As-built (Sprint 27, `nfs` 卷类型 — T-anyhome, Q36):** kubelet
    volumes 新增第四种 inline 卷 `nfs`（k8s `NFSVolumeSource` 形状:
    `server`/`path` 必填, `readOnly` 缺省 false —— `objects.rs::nfs_source`,
    server/path 缺失或为空的条目跳过不报错）。挂载走宿主机 `mount.nfs`
    子进程（`nfs_mount.rs`, 经 PATH 查找）：
    `mount.nfs -o vers=3,tcp,nolock,noacl[,port=P,mountport=P]
    server:path target` —— anyhome 把 NFS/MOUNT/portmap 复用在 ONE
    端口上，所以 `port=` 与 `mountport=` 是同一个值（上游 README 的
    官方挂载行）；`server` 无可用数字端口时省略 `port=` 选项，内核
    缺省 2049 生效。幂等性来自 `/proc/self/mounts` 内省（内核八进制
    转义解码）：已是挂载点则跳过；清理 `cleanup_volumes_in` 先
    `umount`（嵌套挂载按路径深度倒序、子先于父）后删目录 —— umount
    失败保留整棵树并返回 Err，绝不穿过活挂载点删除内容。测试策略：
    纯 helper 与子进程 runner 分离，测试注入 fake 可执行脚本（fake
    `mount.nfs`/`umount` 记录 argv、可注入退出码），不污染进程环境。

- **状态 / Status** — done (Scope A+B+C, Sprint 24; **Q31**; Sprint 27
  补 `nfs` 卷类型/Q36)
- **证据 / Evidence** — Sprint 24: workspace 903 通过 / 0 失败;
  golden **38/38** ×(G25/G26/G30 vendor+cc); flag parity 16/16;
  discovery parity ALL; clippy -D warnings 0. 前序: golden G25 27/27,
  G26 31/31 ×2, ST1–ST6 6/6, D1–D4 4/4 (Sprint 17/20 evidence 保留)。
- **卡点 / Blockers** — 无 (A+B+C 全部交付)。**S37c 实机跟进
  (候选工单)**: F3 — agent 重启后 ~12 s 内 logs/exec 中继 500 (embedded
  containerd socket 未就绪; 验收脚本已用轮询吸收, 建议 relay 侧短重试
  或就绪门)。
- **顺延 / Deferred (future enhancements, 非 TODO 阻塞)** — probes
  TCP/exec 类型；imagePullSecrets（私有仓库认证）；CSI 卷；
  exec attach/port-forward 流式子协议；kubelet 监听器 TLS + authN
  （随 T1.3 安全工作面）。
- **As-built (长稳清扫 2026-11-26, B2/C2/C3/C4)** — B2 `node_status.rs`
  (NEW): 心跳只在 status 语义变化 (capacity/allocatable/conditions/
  addresses) 时 PUT, 时钟字段至多 `STATUS_REFRESH_FLOOR` 300 s 刷一次,
  transition 时间戳透传不重置。C2 `drain.rs` (NEW) `join_bounded`
  (`DRAIN_JOIN_TIMEOUT` 10 s, `DrainOutcome::{Finished,Failed,
  Abandoned}`); `http.rs` → `http/{mod,body,client}.rs`, body 逐读
  `BODY_READ_TIMEOUT` 30 s; 镜像拉取 `PULL_DEADLINE` 10 min。C3 磁盘压力
  镜像 GC: `image_gc.rs` + `engine/image/disk.rs` +
  `engine/backend/pressure.rs` (Pressure <10% 或 <2 GiB / Critical <5% 或
  <1 GiB, 10 min grace, Critical 每轮 ≤4 最旧未用 ref;
  `CriBackend::image_gc` 默认 no-op + `ImageGcStats`), 每次 sync 顺带跑。
  C4 pod 删除连 `<log-root>/<uid>` 目录一起清 (`cleanup_volumes`, uid
  形状校验 + umount 先行); `log_retention.rs` (NEW) 7 天日期目录清扫。
- **As-built (长稳清扫 2026-11-26, P-D K7/K9/K10 + C6)** — K10 watch
  re-LIST 由固定 500 ms 改为 `watch_backoff.rs` 的 500 ms 倍增封顶 5 min
  (周期 ≥60 s 即重置; pod watch 与 Agent watch 共用)。K7 kubelet HTTP body
  读带上限 (`read_to_end_capped`), `RawBody` chunk-size 按 RFC 7230
  十六进制解析 (原按十进制)。K9 probe period/timeout/threshold 钳到 ≥1
  (饱和不回绕)。C6 agent 退出时 kubelet drain (`stopp`+`rmp`) 20 s 上界
  (`KUBELET_DRAIN_TIMEOUT`)。
- **As-built (review-closeout 2026-12-01b; 探针声明 tri-state + 有界公平并发 dispatch + status 语义去重 / incarnation 围栏; T4.2/T4.8, 实现落盘, 无状态变化)** —
  (1) **探针声明 tri-state** (`probes.rs`): 已声明但畸形 / 不支持的探针既非「未声明」也非可执行 spec —— 解析为 `ProbeHandler::Invalid`(reason),
  永不运行, 容器保持 NotReady, runner 发 Warning 事件; **命名端口不再静默回退 80** (`httpGet` / `tcpSocket` 的命名端口 = invalid; 缺省端口仍为 80);
  同样 invalid: HTTPS scheme、`httpGet`/`tcpSocket` 非空 `host`、自定义 `httpHeaders`、同时多个 handler、畸形 knobs。`terminationGracePeriodSeconds`
  是被识别的 knob: 须为正整数 (`>= 1`; `0`/负数/浮点/bool 为畸形声明, 缺省/`null` 可以), 否则忽略; 仅带它的 spec 仍是「未声明探针」。
  (2) **有界公平并发 dispatch** (`probe_dispatch.rs`, 挂在 `runner::probe_pass` 后): 此前逐个 inline await, 一个 wedged 端点按其 `timeoutSeconds`
  (无上界 u32) 拖住整个 sync 周期; 现在到期探针各自成任务, `MAX_PROBES_IN_FLIGHT = 32` 有界, 单趟最多等一个 sync 周期 (硬上界 `PROBE_PASS_BUDGET` 5 s)
  且不越过最早在途探针自身到期; 结果按 seq + pod incarnation 折叠 (晚到的下一趟折, 永不丢; `timeoutSeconds + EXPIRY_SLACK` 250 ms 内无报 → 本趟计失败,
  上游语义); 超过 cap 的到期探针按 `order_due` 最旧先派 (确定 key 平局), 不再饿死 pod map 字典序尾部。
  (3) **incarnation 围栏** (`probes.rs` `tracks_incarnation`, `ready_sandbox` 按 pod UID 选沙箱): 探针身份 `ns/name#uid:<uid>` (UID 未知时为 `ns/name`),
  重启容器 / 同名重建 pod 的旧结果不触碰新 incarnation 的 tracker; `status_semantically_eq` 的语义键覆盖 per-container `ready` / `hostIP` / `podIPs` /
  `podIP` (任一变化必重写, 不被时间戳去重吞掉); `agent_objects.rs` `is_reset_echo` 仅接受**精确** `Pending` + `Ready=False` / `Restarted` 形状
  (T7.1/T7.7 orphan-reset 回声; 其它同实例回写不摘 reset 标记)。回归: `probes::parse_tests` 10 / `probes::dispatch::tests` 6 /
  `probes::dispatch::pass_tests` 3 (真实 socket) / `status_dedupe_tests` 4; e2e `scripts/probe-e2e.sh` P1–P4 仍 4/4 (all-gates 8.12), **无新增实机 / 真硬件证据**。
  证据 (本卡对本轮 all-gates 的唯一一次引用): review-closeout all-gates r1 (`/tmp/all-gates-review-closeout-r1.log`, 2026-12-01 06:55:35 → 07:19:58 +08, rc=0,
  `RESULT: PASS`, gates=11 rows=33 fails=0 skips=0): workspace **2198/0/0** (kubelet lib 510/0), clippy -D warnings PASS, golden **97/0**; 源码指纹前后
  `c2087720…e7fa7` 一致 (仅描述测试窗口内被测代码); 宿主监控 49 窗口 `external_heavy_io=none` → **正确性 + 该窗口清洁证据, 非 10800 s 长稳证据**
  (11-30 的 1984 all-gates 与 2026-12-01 清洁 r4 soak PASS 均为本轮修改前代码面; 本代码面清洁 10800 s soak **PASS 7/7** — review-closeout r1 (`/tmp/soak-review-closeout-clean-10800-r1.log`, 2026-12-01 07:56:46 → 10:56:46 +08, rc=0; 与 all-gates r1 同一二进制 `ec9cd21…`; 本卡相关: SK2 8516 轮 ERRS=0, SK3 RSS 49/136/115M 界 209M (359 样本), fds 26→28 / threads 52→52, SIGTERM exit 0 in 0 s, 2 次优雅 drain 0 ERROR/WARN; 非 heap 根因 / 真硬件 / 多节点结论; 全文见 00 卡 T0.6)); 代码未提交。工作区 I/O 隔离面
  见 07 卡 T7.7; 全文: index.md 2026-12-01b 条目 / phase-4-closure §19。

- **依赖 / Depends on** — T4.1, T3.2
- **As-built (Sprint 37c, 2026-11-15, 双节点实机)** — heartbeat 的
  GET-modify-PUT 顺带 reconcile Node 注解 `init-pro.io/kubelet-port`
  (纯函数 `reconciled_kubelet_port_annotation`, 已正确则跳写; commit
  `1242c5f`, 3 单测)。修复前: 改 `--kubelet-port` 重启后 relay 拨旧端口。
  实测: 10250→10260 注解 6 s 收敛、中继跟随, 回退同理。验收沉淀:
  `scripts/acceptance-2node-e2e.sh` (A14) + `scripts/build-netpod-image.sh`;
  遗留发现 (同名 Agent 重建不 re-reconcile = F4、
  agent 重启 ~12 s 中继竞态 = F3、sandbox 不收养 = F2) 见 CHANGELOG Sprint 37c。

- **Forward Phase 3 notes (Q60/T4.15, Q61/T7.2; not as-built, T4.2 stays done):**
  - Strict host-direct selection precedes sync image planning. `image` is retained
    wire metadata only; literal `init-pro.io/rootfs: /` selects host rootfs. On
    create/restart/reconcile emit no `Action::EnsureImage` for workload or pause/
    sandbox and perform no pull, presence/ref/CAS/layer resolution/materialization,
    image-config merge, layer copy/merge, or `pivot_root` for `/`. Omitted/defaulted
    and valid explicit pull policies are accepted but irrelevant; invalid explicit
    policy gets Kubernetes-style validation rejection, not silent defaulting. Q55
    ordinary host-directory presence-only behavior stays unchanged; host-direct/GPU
    never falls back to containerd.
  - Canonical Node status construction always receives current eligible GPU
    inventory and serves registration, every heartbeat, agent restart, and every
    full status rebuild; the current heartbeat replaces full status. Capacity/
    allocatable expose total eligible inventory only on compatible builtin host-
    direct nodes; incapable/backend-transitioned nodes must not retain stale nonzero
    values. Assigned-Pod accounting stays in the scheduler/allocation ledger. Test
    all construction paths and inventory/capability/backend transitions.

---

## T4.3 — CNI/网络 (flannel 等价 + ServiceLB L4 + ClusterIP 面, Q34/Q41/Q44; S51 收口)

- **目标 / Goal**
  Pod networking via a bundled CNI (flannel-equivalent VXLAN/Host-GW) +
  cluster Service VIP handling + L4 load balancing (ServiceLB, k3s).

- **核心实现 / Core implementation**
  - CNI plugins bundled (T0.2); node-pod CIDR allocation via API
    (`node.spec.podCIDR`).
  - Flannel-equivalent overlay in Rust or supervised flannel binary;
    configure via `link_repos/k3s/pkg/agent/flannel/setup.go` parity.
  - kube-proxy-equivalent iptables/nftables (or eBPF) for Service ClusterIP.
  - ServiceLB: DSR/local L4 LB for `LoadBalancer` Services on bare metal
    (k3s `servicelb`).

    Note (Sprint 18, **Q28**): the Service NodePort plane does NOT
    live here — it is carried by the built-in Router (`crates/router`:
    one reverse-proxy listener per allocated nodePort, on by default,
    `--disable-kube-proxy` opts out). T4.3 still owns the pod-network
    CNI and any future ClusterIP dataplane.

  - **Scope A as-built (Sprint 25, Q34 — CNI 换底 flannel-rust):**
    - 内嵌 flanneld：`crates/cli/src/flannel.rs` 把 flanneld daemon
      （flannel-rust 上游, 默认 vxlan backend）跑在 agent 进程内；
      上游 `install_signal_handlers` 关闭（wave 0 上游改造），SIGTERM 经
      init-pro 自身 infra::Shutdown 的 CancellationToken 桥接。
    - CNI meta-plugin：multicall 别名 `flannel` →
      `flannel_cni::skel::run()`，由 containerd 经
      `<runtime>/aux/flannel` symlink 调用（runtime::stage 负责 aux
      staging + symlink）。
    - node podCIDR 分配：`crates/controllers` 新 node-cidr reconciler
      （`Kind::NodeCidr`），按 `ManagerConfig.cluster_cidr`
      （`--cluster-cidr`, 默认 10.42.0.0/16）给每个 Node 写 `/24` podCIDR。
    - conflist + 修复：`runtime::stage` 新增 `10-flannel.conflist`；
      C 侧 delegate 去掉 `isDefaultGateway`（双默认路由）、钉住
      `iptables_forward_rules: true`（FORWARD-DROP 杀 pod↔pod）。
    - Node 条件：`crates/cli/src/flannel_keeper.rs` 以 5s 循环维持
      `NetworkUnavailable=False`。**债务**：apiserver status patch 缺
      `status/conditions` merge key，一次性条件写入尚不可行
      （upstream 式 status subresource merge 待做）。
    - 新 CLI flag：`--flannel-backend`、`--cluster-cidr`。
  - **As-built (Sprint 35, Q41; S51 更正)：** ServiceLB L4 /
    LoadBalancer VIP announce 已落地 —— `controllers/service_lb.rs`
    announce 控制器（klipper-lb 语义：显式 `spec.loadBalancerIP` 优先，
    否则首 Node InternalIP；非空 ingress 永不改写；CAS status 写 +
    限速重排；`--disable servicelb` 关闭）+ NodePort 面放行
    LoadBalancer 型 Service。**S51 归属更正**：L4 数据面由 NodePort
    平面承载 —— `router/src/servicelb.rs` 从未接入 `router/src/lib.rs`
    （死文件，从未编译入 plane，其 "3 L4 plane tests" 从未运行），
    S51 删除；Sprint 35 CHANGELOG 的文件级归属据此更正，announce
    控制器 + nodeport LoadBalancer admission 为真，Q41 本身仍有效。
  - **Scope C as-built (Sprint 51, Q44 LOCKED —— ClusterIP 分配面 +
    Router VIP 承载面)：**
    - 分配面归 apiserver：`crates/apiserver/src/service_ip.rs` (290L) +
      `service_ip_tests.rs` (248L)；`--service-cidr` 从 noop 转 wired
      (**server only**, agent 不持有)，经 S50 `wired_for_server` 先例
      接线（与 `--tls-san` 同机制），默认 `10.43.0.0/16`，畸形 CIDR =
      server 启动 fatal fail-closed；分配 = in-CIDR 顺序分配 + 既有
      Services 去重，显式 `spec.clusterIP` 尊重（in-CIDR 校验，
      out-of-CIDR → 422 拒绝），冲突 → CAS 自愈（乐观重读 + 409 重试）；
      headless（`clusterIP: None`）保持 None（为 T6.2a DNS 消费保留）；
      经 `collection.rs` create 路径 `prepare_clusterip` +
      `heal_clusterip_collision` 接入；flag 链 `ServerCmd`/`ServerBind`/
      `lib.rs` → `ServeOptions.service_cidr` → `AppState.service_cidr`。
    - 承载面归 Router：`crates/router/src/clusterip.rs` (302L) +
      `clusterip_tests.rs` (117L)，仿 `nodeport.rs` 建模 —— 每 ClusterIP
      Service port 一个 openrusty reverse-proxy listener（TCP only；
      UDP 显式 out-of-subset），ready-Endpoints 上游，reconcile 循环按
      Q57 TrafficSplit per-endpoint 折叠权重（与 NodePort 面同一折叠；
      split 对象名 == 入口 Service 名，SMI 惯例），plane enable 旗标
      门控；headless/ExternalName Service 不分 VIP 不监听。
    - bind = 回环别名：`crates/router/src/vip.rs` (132L) —— `ip addr
      add VIP/32 dev lo`（klipper/k3s 先例），幂等（add-if-absent，
      容忍 EEXIST），drain 全量清理；接线 `cli/runtime_server.rs`
      （plane spawn + 3-tuple drain：listeners + aliases）与
      `cli/runtime.rs`（drain 顺序：nodeport 面先于 clusterip）。
    - **single-node VIP scope**：回环别名使 VIP 从节点自身及任何能
      路由到它的客户端可达；跨节点 ClusterIP 可达性不主张（无
      per-node ARP/routing magic），记录为 single-node scope（klipper
      parity：k3s servicelb 无 L2 announcer 时同性质）。
    - flannel host-gw 后端（S51 实证）：fresh cluster 以 host-gw
      backend 起播 F6a-F6d；两节点跨机 host-gw F7/F8 为环境门控
      opt-in 实机证据面（`FLANNEL_E2E_REMOTE_NODE`/`FLANNEL_E2E_
      REMOTE_BIN`/`FLANNEL_E2E_REMOTE_DD`，缺失/不可达 → SKIP 不 FAIL）。
    - D7 conditions-merge 债务（本卡 Blockers 原第一项）S51 收口：
      `crates/api/src/patch.rs` `kubernetes_defaults()` 增
      `status/conditions → type` strategic-merge key（按 condition type
      list merge，k8s 语义）；`crates/cli/src/flannel_keeper.rs` 改经新
      `HttpJson::patch_json_strategic` PATCH
      `/api/v1/nodes/{name}/status` 单写 NetworkUnavailable 条件（此前
      整体 conditions 替换可能 clobber 其他 actor 的条件）。
    - 明确 out: sessionAffinity/UDP/externalTrafficPolicy（Q28 原文
      其余部分继续有效）；跨节点 VIP 可达性（single-node scope）；
      netpol 归 T4.4；wireguard backend 为 informational（F9，上游
      余量）。

- **验收手段 / Acceptance**
  - Golden: pod-to-pod across nodes; ClusterIP reachable; LoadBalancer
    Service gets an external IP and routes.
  - As-built (Scope A): `scripts/flannel-e2e.sh` F1–F5 on a real
    single-node cluster — F1 node podCIDR 从 cluster-cidr 分配；F2 flannel
    注解（`flannel.alpha.coreos.com/*`）+ `NetworkUnavailable=False`；
    F3 podIP 落在 node podCIDR 内；F4 flannel 织物上 pod↔pod 可达；
    F5 信息性说明（上游 conformance host-gw/multi-node/netpol 不在
    Scope A 内）。
  - As-built (Scope B, S35): announce 控制器 CAS status 写 + 单测
    （`controllers` announce reconciler 9 tests）。
  - As-delivered (Scope C, S51): `scripts/service-traffic-e2e.sh`
    **ST1-ST10b 11/11** — ST7 分配面（两次 in-CIDR 分配 10.43.0.1/.2
    互异、out-of-CIDR 显式 IP → 422 拒绝、headless → None）；ST8 VIP
    dataplane（真实 HTTP 经 `10.43.0.1:18081` lo 别名穿 Router 到真
    pod）；ST9 drain 零残留（lo 无 10.43 别名、无监听、无 init-pro
    进程）；ST10/ST10b TrafficSplit 折入 VIP per-endpoint 权重 + 后端
    回归 503-后-收敛。`scripts/flannel-e2e.sh` **10/10** — F6a-F6d
    host-gw（net-conf.json body == host-gw + 10.42.0.0/16、node 注解
    backend-type=host-gw 带 podCIDR、subnet.env FLANNEL_NETWORK=
    10.42.0.0、host route 10.42.0.0/24 dev cni0）；F7/F8 两节点跨机
    host-gw 数据面 + remote route 环境门控（缺/不可达 → SKIP 不 FAIL）；
    F9 informational（wireguard 为上游余量；netpol 归 T4.4）。分配/冲突
    单测 `service_ip_tests.rs` (248L) + `clusterip_tests.rs` (117L)。

- **状态 / Status** — done (Scope A flannel CNI Q34, Sprint 25; Scope B
  ServiceLB announce/L4 Q41, Sprint 35; **Scope C ClusterIP 分配面 +
  Router VIP 承载面 Q44 + flannel host-gw, Sprint 51**)
- **证据 / Evidence** — Sprint 25: flannel-e2e F1–F5 5/5（F5 信息性）；
  workspace 852 tests green; flannel multicall selftest 9 别名含 flannel。
  Sprint 35: announce reconciler 单测（9）；service-traffic ST1–ST6 6/6
  （NodePort 面, Q28/Q32）。**Sprint 51**: service-traffic-e2e
  **ST1-ST10b 11/0**（ST7-ST10b 新增）；flannel-e2e **10/0**（F6a-F6d
  新增, F7/F8 环境门控 SKIP）；flag-parity **29/29**（新增 t79-
  service-cidr：`server --service-cidr` 入 live --help, agent 不持有）；
  workspace tests **1433/0**; clippy -D warnings 零；golden **75/75**；
  CHANGELOG S51。
- **卡点 / Blockers** — none（卡面收口）。原第一项债务（flannel_keeper
  缺 `status/conditions` merge key）S51 由 D7 收口（strategic-merge key
  `status/conditions → type` + `patch_json_strategic` 单写条件）；
  遗留归他卡：netpol = T4.4（S52 收口, Q64）；wireguard backend informational（F9）；
  F7/F8 两节点跨机 host-gw 为 opt-in 实机证据面（环境门控）；
  `ingress_listen` CLI flag 接线（router 侧, 非本卡）已由 T5.5 S41 slice 落地
  （`server --ingress-listen`, 默认关），本卡无遗留。
- **As-built (长稳清扫 2026-11-26, C8)** — `cli/flannel.rs`: flanneld
  退出不再终态, 受监督重启 (250 ms 起倍增、5 s 封顶, 稳定运行 30 s 清零
  streak); `flannel_keeper.rs`: 下线期间 node 打
  `NetworkUnavailable=True (FlannelExited)`, 恢复即清, keeper 周期 5 s
  (3 次失败后 30 s); `stage.rs` `prune_stale_bundles` 清理旧 bundle;
  drain `FLANNEL_DRAIN_TIMEOUT` 10 s 上界。测试 `flannel_tests.rs` (NEW)。
- **依赖 / Depends on** — T4.2

---

## T4.4 — 网络策略 (netpol supported-subset, Q64; S52 收口)

- **目标 / Goal**
  `NetworkPolicy` enforcement (k3s `pkg/agent/netpol/` parity): allow/deny
  ingress/egress isolation by label/namespace/ipBlock selectors.

- **核心实现 / Core implementation**
  - Translates NetworkPolicy objects into dataplane rules consistent with
    T4.3's chosen dataplane.
  - Watches policies + pods/endpoints; reconciles rule sets.
  - **As-built (S52, Q64 — API 面 + 执行面):**
    - API 面上游 1:1: 手写 `networking.k8s.io/v1` NetworkPolicy 类型
      （`api/src/networking/network_policy.rs` 196L +
      `network_policy_rules.rs` 365L）注册进 discovery——**golden G31
      字节锁步变更**（fixture `golden/discovery-networking-v1.json` +
      suite 断言 + 注册**同一 commit 原子落地**, T0.6 合并门纪律）;
      LabelSelector 匹配委托 `api::label_selector_matches`
      （controllers 复用, 零重复）。
    - 子集口径（Q59）: ingress+egress 隔离; peers = podSelector /
      namespaceSelector / ipBlock（cidr + except, CIDR 减法在
      `cli/src/netpol_cidr.rs`）; TCP/UDP 数字端口; policyTypes k8s
      默认; 空 rules = default-deny。**OUT**（admission 422）: SCTP、
      命名端口、非法 peer 混排（如 podSelector+ipBlock 同一 peer）。
    - 执行面（agent 侧）: `cli/src/netpol_keeper.rs`——5s 全量重生成
      LIST 循环（pods/namespaces/networkpolicies）+ `netpol_compile.rs`
      纯函数程序编译; 数据面 = **in-tree iptables shell**
      （`netpol_iptables.rs`; flannel-core trafficmngr 评估后弃——为
      flannel masq 整形而非任意 per-pod 策略程序, 钉定树不动）:
      `INIT-PRO-NPOL-FWD` 分发链自 FORWARD pos 1 跳入
      （bridge-nf-call-iptables 路径承接同节点桥接 pod 流量）、per-pod
      `INIT-PRO-NPOL-{I,E}<12hex>` 链 = conntrack ACCEPT + allow 规则
      + 终端 REJECT（**deny 是 REJECT fail-fast, 非 DROP**）、每次
      重生成单条 `iptables-restore --noflush` payload（幂等显式 `-F`;
      `iptables-save` 陈链剪枝）、LIST 失败降级 WARN（执行停在最后
      好程序, agent 绝不下线）、shutdown teardown 零残留。
    - 排除（Q52）: builtin-engine 节点与 hostNetwork Pod 永不被
      policing; 无 CNI（flannel none）= 不执行。
    - Flag: `--disable-network-policy` wired 在 `agent`（默认开）,
      `server` 侧 accept-noop-warn（k3s 把它拼在 server; init-pro 的
      执行面是 agent 本地的）——parity t80。

- **验收手段 / Acceptance**
  - Golden: a `default-deny` namespace blocks traffic; a selected pod is
    allowed; egress policy honored.
  - As-delivered (S52): `scripts/netpol-e2e.sh` **NP0-NP4 12/12** —
    NP0 基线连通; NP1 default-deny + 子集准入（SCTP/命名端口/非法
    混排 422）; NP2 选中放行; NP3 egress ipBlock 白名单; NP4 策略
    删除剪枝 + 零残留 teardown; root/vendor/iptables 缺失 → SKIP
    （Q25）; 已 append 进 `all-gates.sh`（gate-8）。

- **状态 / Status** — done (Sprint 52, Q64)
- **证据 / Evidence** — Sprint 52: netpol-e2e **NP0-NP4 12/0**
  （all-gates gate-8）; workspace tests **1488/0**; golden **97/0**
  （G31 字节锁步变更, SKIP g24 = registry 不可达环境门控 Q25）;
  flag-parity **31/31**（+t80-netpol）; clippy -D warnings 零;
  CHANGELOG S52。
- **卡点 / Blockers** — none（卡面收口）。记录在案: 规则量
  O(被隔离 pod × peers) 逐 pod 枚举链（无 ipset 依赖）=
  supported-subset 边界; 链命名空间 host-global → 一 host 一 agent
  姿态（同 host 第二个 agent 覆写共享链——测试环境遗留部署碰撞
  观察, 非产品缺陷）; golden discovery 字节 = 后续任何 API 增补的
  合并门事件。
- **依赖 / Depends on** — T4.3

---

## T4.5 — 节点注册/心跳/代理隧道 (隧道面 Q65; S52 收口)

- **目标 / Goal**
  Node registration with the API server, heartbeat (lease/Status), and the
  server↔agent tunnel (k3s `pkg/agent/tunnel`, `pkg/daemons/control/tunnel.go`).

- **核心实现 / Core implementation**
  - Node object bootstrap on agent start; `NodeLease` heartbeat loop. —
    已由 T4.2 Scope A 交付（`kubelet/src/node.rs`）。
  - Tunnel: agent dials server; reverse proxy for apiserver→kubelet
    reachability (logs/exec hop), reconnect/backoff.
  - **As-built (S52, Q65 — agent-dialed 反向中继隧道):**
    - 协议（JSON-only Q10; 认证 = agent 的 Q47 bearer token,
      `Target::NonResource` → AUTHENTICATED）: `POST /api/v1/nodes/
      {name}/tunnel/register`（心跳锚）· `GET .../tunnel/next`（server
      park 25s; 204 空 / 200 `{id,method,path,headers,bodyB64}`）·
      `POST .../tunnel/responses/{id}`（`{status,headers,bodyB64}`）;
      wire 类型 `apiserver/src/tunnel_wire.rs`, b64 helper
      `common/src/b64.rs`。k3s 式 remotedialer 全多路复用与
      WebSocket/SPDY 显式 OUT（不重开 Q31）。
    - Registry（`apiserver/src/tunnel_registry.rs`）: park=活性
      （LongPollGuard drop 即 unpark）、代际守卫防陈旧 unpark、死泊
      自愈、pending id→oneshot、`RELAY_TIMEOUT_SLA`=10s。
    - 缝: `kubelet_hop::call_kubelet_relayed`——**DIRECT 优先**; 仅
      transport 错误回退中继（HTTP 错误状态不回退）; 回退失败与直连
      失败同 502 形状（Q31 客户端透明）。单节点默认姿态零变化
      （直连永远赢）。
    - Dialer（`cli/src/tunnel_dialer.rs`）: agent run path 默认开,
      退避 1s→15s 指数帽, 客户端长轮询帽 35s > server 25s（免竞态）,
      重注册 SLA ≤30s（SIGSTOP/SIGCONT 实测 5-6s）;
      `--disable-proxy-tunnel` 退出（parity t81）。
    - Node 地址修正: `--node-ip` 未设 → `kubelet/src/config.rs::
      detect_outbound_ip(server_url)`（bindless UDP connect 探
      apiserver host 出向 IP, 兜底 127.0.0.1）——两节点默认姿态不再
      广告 loopback。

- **验收手段 / Acceptance**
  - Golden: agent joins, `kubectl get nodes` shows `Ready`; sever tunnel,
    observe reconnect within SLA.
  - As-delivered (S52): `scripts/acceptance-2node-e2e.sh` **16/16 两轮
    一致** — T1 exec 穿 kubelet 直连端口 INPUT DROP（中继回退）;
    T2 隧道断开重连 SLA（实测 5-6s ≤ 30s）; T3 `--disable-proxy-tunnel`
    回归（直连 exec + Ready=True）。

- **状态 / Status** — done (注册/心跳 T4.2 Scope A; 隧道面 Sprint 52, Q65)
- **证据 / Evidence** — Sprint 52: acceptance-2node **16/16**（两轮）;
  workspace tests **1488/0**; flag-parity **31/31**（+t81-proxy-tunnel）;
  golden **97/0**; clippy -D warnings 零; CHANGELOG S52。
- **卡点 / Blockers** — none（卡面收口）。记录在案: exec 流式不穿
  隧道（单请求/响应 = Q31 范围, standing）; 中继跳加长轮询交接延迟;
  隧道永不承重（处处直连优先）; 无 mTLS（Q21 明文前提）。
- **As-built (长稳清扫 2026-11-26, P-D A8)** — `tunnel_registry.rs`: 未认证
  park 曾先 `or_default()` 建节点项再查 token (任意节点名可撑大注册表),
  改 `get_mut` 查找; Node 对象删除即 `forget_node_tunnel` (token/
  generation/parked 请求随节点消失)。
  agent 侧 (`cli/tunnel_dialer.rs`) park 401 → `poll_next` Err → 退避 →
  循环头 `register()` 旋转 token 自愈 (与 T2 掉隧道同属 park 自愈: SIGCONT
  后视客户端 35 s 上限落 `Err` 或 `Ok(None)`, 两臂均回 `register()`;
  `tunnel/register` 不校验 Node 存在, Node 删除后不依赖 kubelet 重建);
  收尾 2026-11-27 代码路径核实, 600 s 独立 soak PASS 见 CHANGELOG 收尾补遗。

- **依赖 / Depends on** — T4.2, T1.2

---

## T4.6 — Pod 日志布局与轮转 (日期目录 + 100MB copytruncate)

- **目标 / Goal**
  Container log files carry a per-day directory segment and never exceed
  100 MiB on disk per live file: `<data_dir>/pods/<pod-uid>/<YYYY-MM-DD>/
  <container>.<attempt>.log`, rotated externally (copytruncate) with N=5
  retained generations. This is the k8s-kubelet `containerLogManager`
  shape, sanctioned by Q31's already-accepted external-rotation deviation
  and locked as **Q39**.

- **核心实现 / Core implementation**
  - Write side (`kubelet/src/sync.rs`): `plan()` takes an INJECTED UTC
    date (stays pure) and composes the sandbox `log_directory`
    `<log_root>/<uid>/<date>/` (`log_rotate::dated_dir`); the container
    `log_path` stays RELATIVE (`<name>.<attempt>.log`) so containerd
    joins the pair itself and opens/holds the fd once. The date is pinned
    at plan time — a container alive across midnight keeps writing into
    its own (older) date dir. `exec.rs` mkdirs the dated dir before
    `runp` (unchanged mechanism).
  - Date source: `common::time::utc_date` (Hinnant civil date, same
    algorithm family as `now_rfc3339` — no chrono).
  - Rotator (`kubelet/src/log_rotate.rs`): pure `rotation_plan` +
    `rotate_one` copytruncate (copy -> `.1`, shift `.N-1` -> `.N`,
    evict `.N`, truncate the live file in place — writer fds stay
    valid) + `sweep` over ONLY date-shaped dirs under each pod dir (the
    `volumes/` sibling can never match). Constants: 100 MiB / 5
    generations / 60s scan (`LOG_MAX_SIZE`/`LOG_MAX_FILES`/
    `SCAN_PERIOD`, `LogRotatePolicy::default()`).
  - Runner (`runner.rs`): 5th task `log_rotate_task` — periodic
    `spawn_blocking` sweep; per-file failures are logged and retried on
    the next tick.
  - Read side (`server.rs::resolve_log_path`): highest attempt across
    EVERY date dir (a still-running pre-rollover container lives in an
    older dir while a sibling's restart made a newer one), newest date
    as tie-break; pre-T4.6 flat layout kept as a fallback so
    upgraded-node legacy containers stay readable. `kubectl logs -f`
    already handles file-shrink (truncate) on the client side.

- **验收手段 / Acceptance**
  - Unit: `log_rotate.rs` (date shape, plan shifts/eviction, copytruncate
    semantics, sweep scoping to date dirs + volumes/legacy immunity,
    retention cap, missing-root no-op), `server_tests.rs` (cross-date
    resolution + legacy fallback + route-L over HTTP on the dated
    layout), `sync_plan.rs` (dated `log_directory` + relative
    `log_path` pinned), `common::time::utc_date`.
  - Integration: `kubelet_http_integration` (5 loops incl. the rotation
    task; full spawn against FakeCri stays green).
  - e2e (>100MB in-pod churn driving an actual split): optional follow-up
    under `scripts/` — not gating.

- **状态 / Status** — done (Sprint 32)
- **证据 / Evidence** — `crates/kubelet/src/log_rotate.rs`,
  `crates/kubelet/src/{sync,server,runner}.rs`,
  `crates/common/src/time.rs`; `cargo test -p kubelet -p common` green.
- **卡点 / Blockers** — none
- **依赖 / Depends on** — T4.2

---

## T4.7 — 容器 env/envFrom 投射

- **目标 / Goal**
  Pod spec 的 env (literal + fieldRef-free) 与 envFrom (ConfigMap/Secret)
  在容器创建时投射进 CRI `envs`。

- **核心实现 / Core implementation**
  - `crates/kubelet/src/objects.rs` ContainerSpec 增 `env`/`env_from`
    解析 (literal + ConfigMap/Secret ref)；`optional` 语义: 缺 required
    ref → 容器创建失败事件。
  - `sync.rs` 的 `envs: Vec::new()` 改为 create 时解析填充（对齐 k8s:
    env 不热更新，无 watch 联动）。
  - CRI 层 `cri_json.rs` envs 字段已存在，零改动。
  - 明确 out: Downward API、projected env。

- **验收手段 / Acceptance**
  - 解析/解析失败单测 + 新 `scripts/pod-env-e2e.sh` E1–E4（容器
    printenv 经 logs 断言；vendor bundle 缺席则 SKIP，Q25 教义）。

- **状态 / Status** — done (Sprint 38)
- **证据 / Evidence** — `crates/kubelet/src/env.rs` (357) + `env_fetch.rs`
  (212) + `env_tests.rs` (274, 10 例) + `tests/sync_plan.rs` (+2); e2e
  `scripts/pod-env-e2e.sh` E1-E4b 5/5 绿 (printenv 经 log subresource 断言,
  CRI 帧剥离); workspace **998 passed / 0 failed**; clippy 0; parity 20/20。
- **卡点 / Blockers** — none
- **依赖 / Depends on** — T4.2

---

## T4.8 — 探针补全 (tcpSocket + exec)

- **目标 / Goal**
  httpGet 之外补 tcpSocket/exec 两类探针。

- **核心实现 / Core implementation**
  - `probes.rs` 扩 tcpSocket（tokio connect，数字端口）与 exec
    （复用 `CriCtl::exec_container`，rc==0 即健康，无 shell 语义照抄
    k8s）；`runner.rs` 分派。
  - 明确 out: 命名端口（IntOrString 顺延，Deferred 注记）。

- **验收手段 / Acceptance**
  - 本地 listener 单测 + e2e 探针成功/失败双路径（失败路径驱动重启
    可见）。

- **状态 / Status** — done (Sprint 39)
- **证据 / Evidence** — `cargo test -p kubelet` 167/0 连续 3 轮
  (closed-port 用例加 8-新鲜端口重试加固, 消除并行 bind 抢端口竞态);
  隔离 worktree(HEAD + 本卡 7 文件) `cargo test --workspace` 1005/0/75
  (基线 998 + 净增 7); `scripts/probe-e2e.sh` P1-P4 全绿 (tcpSocket
  开/闭端口 × readiness/liveness + exec rc0/rc1 × readiness/liveness,
  echo 镜像 8080 + wfstep, 紧凑探针参数, restartCount 数值断言);
  golden 73/73 (用户双节点集群下线后的权威全电池补录); parity 22/22
- **卡点 / Blockers** — none
- **As-built (长稳清扫 2026-11-26, P-D K9)** — `probes.rs` period/timeout/
  threshold 钳到 `1..=u32::MAX` (上游要求 ≥1, 0 会让 tracker 空转;
  `initialDelaySeconds` 仍允许 0)。指针: 探针声明 tri-state (`ProbeHandler::Invalid`, 命名端口不再回退 80) + 有界公平并发 dispatch (`probe_dispatch.rs`) 的 review-closeout 2026-12-01b as-built 条记在本卡 T4.2 (与 status 去重 / incarnation 围栏同条)。

- **依赖 / Depends on** — T4.2

---

## T4.9 — 资源限制 → CRI linux.resources + QoS 分级

- **目标 / Goal**
  Pod resources.limits/requests 运行时强制进容器 cgroup。

- **核心实现 / Core implementation**
  - `cri_json.rs` 新增 `linux.resources` 结构（沿用 crictl proto
    字段名惯例）。
  - `objects.rs` 解析 `resources.limits/requests`（调度侧已消费
    requests，本卡补运行时强制）。
  - `sync.rs` 映射 cpu shares/quota/period + memory limit；新增纯函数
    QoS 分级（Guaranteed/Burstable/BestEffort）。
  - 明确 out: 节点真实 capacity 探测、eviction。

- **验收手段 / Acceptance**
  - 映射/QoS 单测 + e2e（容器内 `cat /sys/fs/cgroup/memory.max`
    断言）。

- **状态 / Status** — done (Sprint 40)
- **证据 / Evidence** — 单测: `kubelet::resources` (映射/QoS 纯函数) +
  `runtime::cri_json::linux_resources_wire_shape` +
  `common::quantity`; e2e: `scripts/resources-e2e.sh` R1-R4 (容器内
  `/sys/fs/cgroup/{memory,cpu}.max` 断言 + `status.qosClass`);
  gate: `all-gates.sh` (含 battery 新增 resources-e2e.sh)。
- **卡点 / Blockers** — none
- **依赖 / Depends on** — T4.2

**Sprint 40 实现注记 (2026-11-16):**
- `common::quantity` 为 quantity 解析 SSOT（自 scheduler/resources.rs
  迁入并 `pub use` 回 scheduler，两侧共享）；T4.9 无新 Q 码（纯
  upstream 对齐，QoS 语义即卡面）。
- QoS 语义 = upstream `GetPodQOS`（仅 regular containers、仅
  cpu/memory、解析后等值比较）：无任何 request/limit → BestEffort；
  每容器 cpu+memory requests==limits → Guaranteed；其余 →
  Burstable。写入 `status.qosClass`（upstream parity）。
- cpu 映射 = upstream `MilliCPUToShares`（floor 2）/`MilliCPUToQuota`
  （无 limit → **-1** 显式禁用，period 恒 100000，即使无 limit 也随
  上游恒定下发）；memory 仅在有 limit 时下发 bytes。
- `ContainerConfig.linux` 序列化为 crictl proto 字段名
  (`cpu_period`/`cpu_quota`/`cpu_shares`/`memory_limit_in_bytes`)，
  零值省略（quota -1 例外）。
- Out（Deferred 台账）: 节点真实 capacity 探测、eviction。

---

## T4.10 — kubelet 卷消费扩展 (hostPath + PVC)

- **目标 / Goal**
  kubelet 能消费 HostPath 与 PVC 卷（经 bound PV 解析真实路径）。

- **核心实现 / Core implementation**
  - `objects.rs` VolumeKind 增 `HostPath` + `Pvc`。
  - `sync.rs` mounts 组装（PVC → bound PV → hostPath 路径解析）。

- **验收手段 / Acceptance**
  - `scripts/storage-e2e.sh` V4–V6 —— STS 的 PVC 真实 Bound 并可写，
    pod 重建后数据仍在（Q22 的 "Pending forever" 就此 Superseded，
    Q46）。

- **状态 / Status** — not-started (S45 排期)
- **证据 / Evidence** — —
- **卡点 / Blockers** — 依赖 T6.2b provisioner 先落地 (S44)
- **依赖 / Depends on** — T4.2, T6.2

---
