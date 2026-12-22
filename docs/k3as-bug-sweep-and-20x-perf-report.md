# k3as 架构解析、五轮全仓 Bug 清扫（B1–B50）与 20x 性能优化验收报告

> 仓库：`node04:/root/k3as`（基线提交 `4c7c8ee`，21 个 Rust crates + `openrusty` / `arust-workflow`）  
> 验收日期：2026-12-20（Round 1 + Round 2 + Round 3 + Round 4 + Round 5 全闭环）  
> 全仓门禁：**138 套件 / 2,537 passed / 0 failed**（+ **178/178 `openrusty-core`+`openrusty-wasm`** + **80/80 `arust-workflow`**），**0 warnings**，**32/32 CLI parity**，**75/75 Golden Conformance**

---

## 一、k3as 与 K8s / K3s 的核心架构差异

| 维度 | 传统 K8s / K3s | k3as (`init-pro`) |
|---|---|---|
| **容器启动与隔离** | `containerd` + `runc` + OCI 镜像解压 + OverlayFS + `pivot_root` + 全套 Namespace | **Host-Direct PID-NS 模式**（`crates/nsrun` + `crates/engine`）：单线程 `clone3(CLONE_NEWPID \| CLONE_PIDFD)` 仅隔离 PID 命名空间，默认 `init-pro.io/rootfs: "/"` 直用宿主机 FS（零 OverlayFS / 零镜像解包），仅在 Q63 强化沙箱或显式 rootfs 场景叠加 `CLONE_NEWNS` + Landlock/Seccomp/UID 隔离；Host-Direct/Host-Net 沙箱已零 pause 进程内存虚拟化 |
| **网络模型** | 每 Pod 独立 `CLONE_NEWNET` + `veth` + CNI + `iptables/IPVS/eBPF` NAT | **默认共享宿主机网络栈**（无 `CLONE_NEWNET`、无 veth/NAT），跨节点按需启用内置 Flannel；Service/NodePort/Ingress 由同进程 Rust 代理直转 |
| **控制平面** | `etcd` + 多进程控制面组件 | 单二进制 `init-pro` 多调用融合，兼容 K8s HTTP/JSON、LIST+WATCH、服务端 `labelSelector`/`fieldSelector`、SSA、RBAC、Service/Endpoints 与核心控制器，内嵌 RocksDB（`RdbStorage` 组提交 + 内存回放缓存）/ 内存 `EmbeddedStorage` |
| **原生一级公民** | 依赖外部 Traefik/NGINX、Argo、Agent 平台与 CSI/NFS | 内置 **HTTP/LLM Router**（`openrusty` + Wasmtime KV 调度 + `Llm` CRD）、**Workflow**（`arust-workflow` + `Workflow`/`CronWorkflow` + 内置 `anyhome` NFSv3 工作区）、**Agent**（`Agent` CRD + Q63 沙箱与凭证 Broker） |
| **安全边界（Q48）** | 全仓分散系统调用 | 除 `crates/nsrun` 外 20 个 crate 全部 `#![forbid(unsafe_code)]`；`crates/engine` 强制单线程零异步运行时 |

---

## 二、五轮全仓 Bug 清扫清单（50 项实 Bug，全部附回归测试）

### 第一轮清扫（B1–B16）
| 编号 | 模块 | 缺陷根因与修复要点 |
|---|---|---|
| **B1** | `nsrun` + `engine` | 20ms 轮询 `try_wait`/`sleep` 改为统一 `poll(2)`（`pidfd` + socket + pipe），空闲唤醒 `49/s -> 0/s` |
| **B2** | `engine/session.rs` | 修复握手超时条件 `!greeted` 取反并拆分 `session_tests.rs` |
| **B3** | `engine-proto` + `engine` + `kubelet` | 新增 `FrameKind::ExecStdout(5)`/`ExecStderr(6)` 与 `ContainerSpec.stream_stdio`，阻断容器主输出污染 `ExecIn` |
| **B4** | `kubelet/probe_*` | Exec 探针直连活动 `Arc<dyn CriBackend>::exec_container`，不再绕回外部 `CriCtl` |
| **B5** | `kubelet/runner*` | 新增 `runner_wake.rs`（Watch→Sync `Notify` + 语义差分去回声）与 `1ms..25ms` 引擎 socket 指数探测 |
| **B6** | `storage` + `apiserver/collection.rs` | 新增原子 `list_with_revision`/`list_shared_with_revision`，闭合 `do_list` Watch-Gap |
| **B7** | `controllers/endpoints.rs` | 命名 `targetPort` 仅在 `matched_pods`（selector 匹配且非 Terminating）内解析 |
| **B8** | `apiserver/authz*` | 新增按 `rbac.authorization.k8s.io` 分组版本精确失效的倒排索引 `RbacCache` |
| **B9** | `router/gate*`, `nodeport`, `clusterip` | 新增预编译 `CompiledGateTable` 并升级 NodePort/ClusterIP 为多线程 Tokio 运行时 |
| **B10** | `router/llm_external.rs`, `llm_watch.rs`, `cli` | **修复主干既有 2 个失败 E2E**：隔离默认网关与宿主机 `/etc/k3as/llm-external-peers.json`（生产显式 opt-in） |
| **B11** | `router/llm_gateway.rs`, `llm_scan.rs` | 单趟零 DOM 扫描器（RFC 8259 转义解码、禁止 JSON 误扫 multipart）、保留 `Disabled`、修复 `/openrusty/*` 与 `/metrics` 分支缩进 |
| **B12** | `router/llm_http_watch.rs` | 改标准 `?watch=true`、`Vec<u8>` 防多字节 UTF-8 跨块损坏、全链路超时、32MiB/8MiB 响应上限与指数退避重连 |
| **B13** | `arust-workflow/cron.rs` + patch | 透传 `CronWorkflow.spec.workflowMetadata.annotations`，实现 `spec.timezone` 纯函数解析与非法时区拒收 |
| **B14** | `cli/anyhome_*` | 修复 NFSv3 根目录 `fileid=1` 与首子项碰撞（统一为 `0`），缓存 `canon_root` 并新增 64-FD `pread`/`pwrite` 池 |
| **B15** | `kubelet/agents*`, `llms.rs` | 拆分 `agents_watch.rs`（314 行），为 Agent/Llm 回路接入 Watch + `SlotGuard` 释放双向 `Notify` 唤醒 |
| **B16** | `kubelet/agent_exec_sandbox_tests.rs` | 补齐 3 处 `try_hardened` 遗漏的 `io_test_serial::gate()` 锁，消除并行测试竞态 |

### 第二轮深度 Review 新清扫（B17–B22）
| 编号 | 模块 | 缺陷根因与修复要点 |
|---|---|---|
| **B17** | `scheduler/filters.rs` | `NodeUnschedulableFilter` 原忽略 toleration 的 `effect`/`operator`/`value` 致错误绕过 cordon；现委托零分配 `tolerates_taint_parts` |
| **B18** | `scheduler/affinity.rs` | 补齐 `matchExpressions` 的 `Gt`/`Lt` 数值操作符；`anti_affinity_violated` 补齐默认同命名空间/`namespaces` 语义；`anti_affinity_penalty_in_snap` 补齐非 hostname `topologyKey` 跨节点惩罚并消除 `Value::pointer` 堆分配 |
| **B19** | `controllers/{client.rs, informer.rs}` | 为 `ObjectStore` 新增 `AtomicU64` `version()`；新增原子 `Client::list_with_revision` 闭合 Informer 初始 LIST→WATCH 窗口 |
| **B20** | `kubelet/{framing.rs, http/pool.rs, http/client.rs}` + `apiserver/tls.rs` | 修复 `framing.rs` 对 `204`/`304`/`1xx` 与 `chunked` 在 Keep-Alive 上阻塞等 EOF 的缺陷；预编译 `PreparedTls` + Keep-Alive 连接池 + `TCP_NODELAY` |
| **B21** | `apiserver/{wire_cache.rs, item.rs, collection.rs, service*.rs}` | 新增 `(key, mod_revision)` 有界 `WireJsonCache` 使 `do_get`/`do_list`/`do_watch` 零深拷贝零重序列化；`service`/`service_ip` 改零拷贝 `list_shared_with_revision` |
| **B22** | `controllers/deployment.rs` + `openrusty-wasm` + `openrusty-proxy` | 修复仅含 `matchExpressions` 的 Deployment 漏注 `pod-template-hash`；`openrusty-wasm` 复用预编译 `Module`/`InstancePre`；清理 `openrusty-proxy` 弃用告警 |

### 第三轮深度 Review 新清扫（B23–B34）
| 编号 | 模块 | 缺陷根因与修复要点 |
|---|---|---|
| **B23** | `storage/{key.rs, embedded.rs, rdb_backend/mod.rs}` | `delete` 遗漏 `validate(key)?` 且 `validate` 未拦截段内 `/`、`\0`、`.`、`..` 路径穿越；现统一在 `create`/`update`/`delete` 拒绝非法与穿越 key |
| **B24** | `storage/rdb_backend/{history.rs, watch.rs}` | 写穿内存回放缓存 `ReplayCache` 显式区分内存下界与持久化 `watermark`，冷重连自动透明回退 RocksDB `log/` 磁盘扫描，绝不误报 `410 Compacted` |
| **B25** | `kubelet/sync.rs` | Host-Direct Pod（`init-pro.io/rootfs: /`）原仍生成 `Action::EnsureImage` 违背 Q60 契约；现对 Host-Direct Pod 跳过 sandbox/container 拉镜动作 |
| **B26** | `kubelet/engine/{backend.rs, registry.rs}` | 修复 `stop_sandbox_engine` 向 PID 1 发 `SIGTERM` 被 Linux PID Namespace 忽略导致每次沙箱销毁挂起 **7–10s**（改为 `Shutdown` + 提前关闭 `stdin`），并为虚拟沙箱实现零 I/O 停机、以 `Notify` 替代 `STATE_POLL=100ms` 轮询 |
| **B27** | `kubectl/{http.rs, http_pool.rs}` + `apiserver/kubelet_hop.rs` | 修复 `204`/`304`/`1xx` 与 `chunked` 帧结束判断缺失、多 `Transfer-Encoding` 头覆盖 `chunked` 标志、有 body 无 `Content-Type` 漏写 `Content-Length` |
| **B28** | `apiserver/{selector.rs, collection.rs}` + `scripts/golden/suites/negative.sh` | 攻克 Golden **G52 FINDING (a)**：`do_list` 与 `do_watch` 完整实现服务端 K8s `labelSelector` + `fieldSelector` 过滤，非法语法返回 `400 Bad Request` |
| **B29** | `kubectl/{discovery.rs, http_pool.rs}` | `kubectl api-resources` 原串行逐一新建 TCP/TLS 拉取全部 API Group；现预编译 `PreparedTls` + Keep-Alive 连接池 + `tokio::join!` 与 8 并发 `JoinSet` |
| **B30** | `controllers/daemonset.rs` | `node_matches` 原仅评估 `nodeSelectorTerms[0]` 且缺失 `Gt`/`Lt`；现按 K8s 规范以 OR 语义求值全部 `nodeSelectorTerms` 并完整支持 `Gt`/`Lt` |
| **B31** | `arust-workflow/workflow-engine/src/dag.rs` | 修复空 `depends: ""` 报错、带点任务名（如 `step.1`）被误截断、括号表达式 `(A && B)` 解析失败，并将 Kahn 算法由 `O(T^2)` 升至 `O(V + E)` |
| **B32** | `controllers/{replicaset.rs, daemonset.rs}` + `arust-workflow/workflow.rs` | 消除 `replicaset`/`daemonset` 稳态无变更时冗余第二次 `client.list`；`workflow.rs` 按计划按需 list `pods`/`agents` 并将 `child_for` 由 `O(S*P)` 降至 `O(1)` 哈希查找 |
| **B33** | `controllers/tests/canary/transition.rs` | 修复竞态缺陷：退出轮询前补齐 `status.pending.is_none()` 判定（对齐 `flipback.rs`） |
| **B34** | `kubelet/agent_exec_sandbox_lifecycle_tests.rs` | 修复高负载下前序分离 staging 线程退出竞态：`a_budget_below_the_dispatch_floor_never_dispatches` 补齐 `SETTLE` 等待 |
### 第四轮深度 Review 新清扫（B35–B42）
| 编号 | 模块 | 缺陷根因与修复要点 |
|---|---|---|
| **B35** | `apiserver/{selector.rs, collection_index.rs}` | `parse_value_set` 原误放行空集 `app in ()`/`notin ()` 且 `matches` 无法匹配线协议投影 `metadata.resourceVersion`；现 fail-closed 拒收空集并返回 `400`，新增 `matches_entry(&StoredEntry)` + 零分配 `eq_u64_str` 与 `field_equals`（LIST/WATCH 同步生效） |
| **B36** | `apiserver/collection.rs` | 负数 `?limit=-5` 原被静默当作全量返回；现严格返回 `400 Bad Request`，并将 `paginate` `continue` 游标查找升为 `O(log N)` `partition_point` 二分 |
| **B37** | `cli/netpol_compile.rs` | `port_entries` 原忽略 K8s `endPort` 致 `{port: 8000, endPort: 8010}` 退化为单端口；现支持 `--dport <port>:<endPort>`、`endPort == port` 化简、非法 `< port` / `> 65535` / 非整数 fail-closed 跳过，且缺省 `metadata.namespace` 默认回退 `"default"` |
| **B38** | `cli/netpol_compile.rs` | `compile_netpol` 原对每个本地 Pod 重复全表扫描策略 × 集群 Pod 并深拷贝 `peers`/`ports`/`podSelector`（`O(N_local * P * R * N_cluster)`）；现单趟构建借用式 `PodIndex`（NS 分桶 + 标签倒排）+ 活跃 NS 策略按需预编译 + 有序二路归并 |
| **B39** | `controllers/{client.rs, object.rs, informer.rs, controllers/gc.rs}` | `gc::sweep` 原每次对 10 类依赖深拷贝全集群 `serde_json::Value` 并对每个受控对象再次整树克隆 `cached_owner` 与 `controller_of`；现新增 `Client::list_shared_entries`（借用 `Arc<StoredEntry>` + 零分配路径 NS/RV）、`controller_ref` 与 `ObjectStore::get_by_key` 零拷贝扫描 |
| **B40** | `controllers/{controllers/gc_fence.rs, controllers/mod.rs, runner_wiring.rs}` | 2s 周期兜底 GC 在集群稳态空闲期仍全量重扫；新增 `GcSweepFence`（以 `cluster_rev` + 8 类 owner 缓存 `version/synced/mounted` + `intents_empty && claims_empty` + `intents_epoch` 围栏），稳态 `O(1)` 跳过、任意写入/缓存变更/删除即刻失效 |
| **B41** | `registry/{uploads.rs, http.rs}` | `uploads.rs::patch`/`finish` 原静默忽略畸形 `Content-Range`、单次 `POST ?digest=` 落盘后再二次全盘读盘哈希、`http.rs::reply_complete` 未放行 `204`/`304`/`1xx`；现畸形/倒置 `Content-Range` 统一 `416 RANGE_INVALID`，单趟流式 `append_and_hash_body` 消除二次读盘，`reply_complete` 正确放行无体状态码 |
| **B42** | `kubelet/engine/image/{unpack.rs, pull.rs}` | `unpack.rs` 原逐条目反复 `canonicalize(dest)` + 逐层祖先 `lstat` + `create_dir_all`；`pull.rs` 原串行拉层、未对重复 digest 去重且每 blob 双次 `fsync`；现引入 `UnpackContext` 目录缓存（白名单/替换/符号链接精确失效保 C1 安全）+ 去重 8 路并发 `JoinSet` + 消除双次 `fsync` 并 `spawn_blocking` 提交 |

### 第五轮深度 Review 新清扫（B43–B50）
| 编号 | 模块 | 缺陷根因与修复要点 |
|---|---|---|
| **B43** | `apiserver/{service.rs, service_ip.rs, service_alloc.rs, collection.rs, item.rs, apply.rs}` | `service_ip::default_cluster_ip` 原允许显式分配 `/16` 等网段的网络地址与广播地址；`service::prepare`/`service_ip::prepare`/`validate_on_write` 原用 `if let Ok(...)` / `.unwrap_or_default()` 静默吞掉存储读取错误并在空 `used` 集上冲突分配；现新增 `ServiceCidr::is_allocatable`（保留 RFC 3021 `/31`、`/32`，wider CIDR 拒绝网络/广播地址返回 `422`）及 `ServiceError::Storage`（存储故障 fail-closed 返回 `500`） |
| **B44** | `apiserver/{service_alloc.rs, collection.rs, state.rs}` | 创建单个 Service 原触发 3–4 次全集群 `/registry/services` 扫描与 `BTreeSet` 重建（批量创建退化为 `O(N^2 log N)`）；现新增按 `group_revision("services")` 围栏的 `ServiceAllocCache`（缓存 `used_ips`/`used_nodeports` 与单调低位游标，删改后自动重建回收空洞），并对 `ExternalName`/headless/无端口/非 NodePort 零存储短路，无并发写入时（`sc == snap_rev && mod_rev == gb + 1`）O(1) 记账并跳过 `heal_*_collision` 复扫 |
| **B45** | `kubectl/rollout.rs` | `evaluate` 原忽略 `spec.paused == true`（输出误导性副本等待文案）；且 `rollout_status` 未对底层 HTTP GET/Watch 施加外层 `deadline` 超时约束；现暂停中 Deployment 输出标准 `"deployment is paused"`，并对初始 GET 与后续 Watch/Poll 全程严格执行 `tokio::time::timeout_at(deadline)` |
| **B46** | `kubectl/{http_watch.rs, http.rs, http_pool.rs, rollout.rs}` | `rollout_status` 原固定 250ms 轮询 GET 致收敛空等；现新增复用 `TransportPool`（TLS+Bearer）的增量流式 Watch 客户端 `http_watch.rs`（支持 chunked/raw NDJSON），以 `?watch=1&fieldSelector=metadata.name=<name>&resourceVersion=<rv>` 零轮询毫秒级响应 `ADDED`/`MODIFIED`/`DELETED`，并保留对无 Watch/无 RV 服务端的平滑回退 |
| **B47** | `controllers/controllers/namespace.rs` | `clear_finalizers` 原直接将 `metadata.finalizers` 置空并执行终端硬删除，误删第三方自定义 finalizer；现新增 `remove_kubernetes_finalizer` 仅剥离 `"kubernetes"`，若仍存在第三方 finalizer 则仅持久化剩余列表并延后终端删除直至清空 |
| **B48** | `storage/{backend.rs, embedded.rs, rdb_backend/*}`, `controllers/{client.rs, object.rs, controllers/{mod.rs, namespace.rs, endpoints.rs, ordinal.rs, statefulset.rs}}` | 新增无序零拷贝 `StorageBackend::list_shared_unordered`（免去 `O(N log N)` `mod_revision` 排序）并接入 `StorageClient::list_shared_entries`；`namespace::reconcile` 改用零拷贝扫描 + 128 路有界 `JoinSet` 并发删除（触发 `RdbStorage::WriteGroup` 组提交且保 `DRAIN_KINDS` 顺序）；`endpoints`/`statefulset` 改用零拷贝扫描与预提取选择器，消除非匹配对象整树克隆与热路径 `Value::pointer()` |
| **B49** | `router/{endpoints.rs, ingress.rs}` | `endpoints::find_service` 在显式 `ns/name` 未命中时原剥离命名空间回退全局裸名查找，造成**跨命名空间误路由泄露**；`ingress::backend_upstream` 原用 `n.clamp(0, 65535)` 将非法端口静默钳制为 `0`/`65535`；现显式 `ns/name` 严格精确查找 fail-closed，Ingress 端口严格校验 `(1..=65535)` 越界即拒收 |
| **B50** | `router/{endpoints.rs, gateway_config.rs, gateway.rs, gate_compiled.rs, route.rs}`, `openrusty-core/config.rs` | 消除 `gateway_config::ingress_config` 的 `O(R^2)` `exact_fallback`（新增 O(path-depth) `ExactFallbackIndex`）与 `O(R*U)` `Vec::contains` 去重（改为 `HashMap<&UpstreamRef, Option<String>>`）；`EpSubset` 解析期预填 `parsed_ips`；`gateway.rs` 每折单次预解析上游并复用于零分配 `fingerprint`/`ingress_config`/`CompiledGateTable`；`HostMatcher::matches` 零分配 ASCII 比较；同步修复 `openrusty-core::config::validate` 隐藏的 `O(R*U)` 线性扫描（改为 O(1) `seen.contains`） |

---

## 三、全套基准实测 Before-vs-After 对比（五轮综合）

数据来源：`08-5-all-benchmarks.log` + `09-1..09-5` + `10-1..10-5`（同一台 `node04`、`--test-threads=1` 顺序实测）：

| 编号与热路径 | 核心指标 | 优化前（BEFORE） | 优化后（AFTER） | **实测加速比** | 轮次 |
|---|---|---:|---:|---:|:---:|
| **1. Host-Direct 虚拟沙箱生命周期** (`host_direct_sandbox_lifecycle`) | 5× 沙箱创建+停止+清理（零 pause 进程 / 省 29MB RSS） | `35,228.529 ms` | **`0.127–0.419 ms`** | **83,906x–277,017x** | **R3** |
| **2. GC 2s 周期稳态围栏** (`gc_sweep_1500_objects`) | 1,500 对象 × 50 轮稳态兜底（强制全扫随 R5 无序列表再降至 `171.3 ms` / **10.2x**） | `1,749.781 ms` | **`0.036–0.081 ms`** | **21,602x–48,606x** | **R4+R5** |
| **2. OpenRusty Wasm 热重载** (`llm_wasm_reload`) | 10× `LlmFullStack`（4 `.wasm`）重载 | `10,115.396 ms` | **`6.819 ms`** | **1,483.4x** | R2 |
| **3. Engine 运行期 RPC Ping** (`engine`) | `midrun_ping_avg` / 空闲唤醒 | `205.438 ms` / `49/s` | **`0.288 ms`** / **`0/s`** | **713.3x**（唤醒 **∞**） | R1 |
| **4. RdbStorage 集合 LIST** (`storage`) | 300 对象 × 100 次 LIST | `1,717.675 ms` | **`2.637 ms`** | **651.4x** | R1 |
| **5. Kubelet Pod 冷启动** (`kubelet_coldstart`) | 默认 2s `sync_period` 端到端均值 | `5,918.49 ms` | **`18.55 ms`** | **319.1x** | R1+R2 |
| **6. AnyHome NFSv3 4MiB 写入** (`anyhome_nfs_write`) | 128 × 32 KiB 耗时 / 吞吐 | `1,111.882 ms` (`3.6 MB/s`) | **`4.822 ms` (`829.6 MB/s`)** | **230.6x** | R1 |
| **7. LLM 64MiB 尾字段扫描** (`router`) | `scan_64m_tail_ms` | `2,357.831 ms` | **`11.862 ms`** | **198.8x** | R1 |
| **8. RdbStorage 热 Watch Replay** (`rdb_watch_replay_hot`) | 200 次 Watch 断线重连回放 150 条事件 | `761.732 ms` | **`3.893–12.086 ms`** | **63.0x–195.7x** | **R3** |
| **9. APIServer 300-Pod HTTP LIST** (`apiserver_list_300_pods`) | 100× HTTP LIST（`189,612 B`）/ 500× GET | `5,580.551 ms` / `376.150 ms` | **`30.245 ms`** / **`34.777 ms`** | **184.5x** / **10.8x** | R2 |
| **10. RdbStorage 单对象 GET** (`storage`) | 1,000 次 GET | `55.870 ms` | **`0.403 ms`** | **138.6x** | R1 |
| **11. HTTP Gateway 20,000 路由** (`router`) | `compiled_gate_20k_ms` | `1,195.730 ms`（同跑 `524.6 ms`） | **`9.423 ms`** | **126.9x**（同跑 **55.7x**） | R1 |
| **12. Scheduler 50 节点批量调度** (`scheduler_batch`) | 50 节点 × 500 Pod 调度 100 Pending | `9,752.781 ms`（共享 `6,868.9 ms`） | **`220.236 ms`**（重建 `490.1 ms`） | **44.3x**（共享 **31.2x**） | R2 |
| **13. Kubelet 容器退出状态唤醒** (`kubelet_wait_state_wakeup`) | 20× `wait_state`（含 1ms 触发延时） | `2,023.841 ms` | **`51.543–52.269 ms`** | **38.7x–39.3x** | **R3** |
| **14. APIServer RBAC 端到端 HTTP** (`apiserver_rbac_authz`) | 200 次真实 loopback TCP HTTP | `937.274 ms` (`213.4 QPS`) | **`27.493 ms` (`7,274.6 QPS`)** | **34.1x**（纯 RBAC **>2,000x**） | R1+R2 |
| **15. EmbeddedStorage 16 并发 GET** (`storage`) | 16 × 1,000 并发读 | `206.997 ms` | **`6.295 ms`** | **32.9x** | R1 |
| **16. ObjectStore 5,000 对象按 NS 列表** (`object_store_ns_list_5000`) | 100 ns 共 5,000 对象，500× 单 ns `list` | `79.707 ms` | **`2.535–2.576 ms`** | **30.9x–31.4x** | **R3** |
| **17. APIServer 服务端 Selector 过滤** (`apiserver_selector_list_500`) | 500 Pod 筛选 5 Pod × 100 次 HTTP LIST | `1,191.050 ms`（`157,753 B`） | **`65.538–67.755 ms`**（`1,652 B`） | **17.6x–18.2x**（带宽 **95.5x↓**） | **R3** |
| **18. RdbStorage 64 并发组提交写** (`rdb_concurrent_writes`) | 64 并发 × 5 轮 = 320 笔 `sync=true` CAS 写 | `425.514 ms`（`752.0 w/s`） | **`36.345–44.950 ms`**（`7,119–8,805 w/s`） | **9.5x–11.7x**（debug NVMe） | **R3** |
| **19. Kubelet HTTPS Keep-Alive** (`kubelet_https_keepalive`) | 100 次真实 rustls HTTPS GET | `169.555 ms`（100 握手） | **`18.355 ms`**（`5,448.2 QPS`） | **9.24x**（握手 **100x↓**） | R2 |
| **20. Kubectl 并发 Discovery + 连接池** (`kubectl_discovery_16_groups`) | 16 API Group 5ms RTT × 5 次 `api-resources` | `603.194 ms`（`95` 次建连） | **`129.020–148.134 ms`**（`8` 次建连） | **4.07x–4.68x**（建连 **91.6%↓**） | **R3** |
| **21. Workflow 500 任务 DAG 编译** (`workflow_dag_compile_500`) | 500 任务 20 层 DAG × 50 次 `build_plan` | `389.898 ms`（`O(T^2)`） | **`169.782 ms`**（`O(V+E)`） | **2.30x**（消除 `O(V^2)` 退化） | **R3** |
| **22. APIServer 2,000-Pod 倒排索引筛选** (`collection_index_2000_pods`) | 2,000 Pod × 400 次多维 Selector（全链路 HTTP `597.8 -> 39.1 ms` / **15.3x**） | `494.969–577.146 ms` | **`1.305–1.385 ms`** | **379.3x–416.8x** | **R4** |
| **23. Image Store 16 层并发拉镜** (`image_pull_16_layers`) | 16 唯一层 + 2 重复层 + 1 config（20ms RTT + ZFS 真实落盘） | `15,036.170 ms` | **`88.916–274.841 ms`** | **54.7x–169.1x** | **R4** |
| **24. CLI NetworkPolicy 规则预编译** (`netpol_compile_500_50`) | 500 Pod / 10 NS / 50 策略 × 10 轮（产出 501 链 / 57,551 规则完全一致） | `3,352.249 ms` | **`86.584–88.773 ms`** | **37.8x–38.7x** | **R4** |
| **25. Image Store 3,000 文件解压** (`image_unpack_3000_files`) | 6 层嵌套 3,000 文件解压（消除 ~24,000 次 `realpath`/`lstat`/`mkdir`） | `125.395 ms` | **`108.089 ms`** | **1.16x**（syscall **4.25x↓**） | **R4** |
| **26. Kubectl Rollout Watch 推送** (`kubectl_rollout_watch_vs_poll`) | 10 次 rollout 收敛检测延迟（含 20ms 模拟变更总耗时 `2,530.5 -> 221.2 ms` / **11.4x**） | `2,310.455 ms`（均值 `231.0 ms`） | **`3.429–3.748 ms`**（均值 `0.34 ms`） | **616.4x–673.8x** | **R5** |
| **27. APIServer Service 分配缓存** (`service_alloc_1000_services`) | 1,000 Service 分配（全链路 HTTP 500 Service 创建 `899.1 -> 134.0–142.6 ms` / **6.3–6.7x**） | `2,315.557–2,335.032 ms` | **`24.759–24.967 ms`** | **92.7x–94.3x** | **R5** |
| **28. Router ExactFallbackIndex** (`router_exact_fallback_2000`) | 2,000 规则 `Exact` 扩展回退（全链路 2,000 规则配置+校验+Gate `493.1 -> 60.5–62.3 ms` / **7.9–8.1x**） | `62.150–69.758 ms` | **`1.200–1.230 ms`** | **51.8x–56.7x** | **R5** |
| **29. Namespace 200 对象并发 Drain** (`namespace_drain_200_objects_rdb`) | `RdbStorage` 同窗口 100 Pod + 100 CM（空载 ZIL `250.0 -> 14.7 ms` / **17.1x**，高负载 ZFS `21,350 -> 633 ms`） | `21,350.064 ms`（空载 `250.0 ms`） | **`633.150 ms`**（空载 **`14.655 ms`**） | **17.1x–33.7x** | **R5** |
| **30. Endpoints 1,000-Pod 零拷贝调谐** (`endpoints_reconcile_1000_pods`) | 1,000 Pod 筛选 5 Pod × 200 轮 `endpoints::reconcile` | `2,974.451 ms` | **`209.539–212.035 ms`** | **14.0x–14.2x** | **R5** |

---

## 四、全仓质量门禁汇总（100% 绿灯）

- `scripts/unsafe-audit.sh`：**PASS** ｜ `scripts/engine-singlethread-check.sh`：**PASS**
- `rustfmt --edition 2021 --check` & 400/800 行红线：五轮全部新增（<=400 行）/修改（<=800 行）`.rs` 文件 100% PASS
- `cargo clippy --workspace --all-targets --locked --offline -- -D warnings`：**PASS（0 警告）**
- `cargo test --workspace --locked --offline -- --test-threads=4`：**138 套件，2,537 passed，0 failed，31 ignored**（较基线净增 +70 个回归测试且 0 失败）
- `link_repos` 单元测试：**`openrusty-core` 78/78 + `openrusty-wasm` 100/100（178/178 PASS）** ｜ **`arust-workflow` 80/80 PASS**
- `scripts/cli-flag-parity-test.sh`：**32 passed / 0 failed** ｜ `scripts/golden-conformance.sh`：**75 passed / 0 failed**（含 **G52** 服务端 Selector 契约校验）

---

## 五、下一代演进路线图（Post-Round-5）

Round 4 路线图中的 **Kubectl Watch 流式 `rollout status`**（检测延迟 **616x–674x**）与 **Storage 原生无序 `list_shared_unordered`**（推动 `endpoints` **14.2x**、`namespace` 并发 Drain **17.1x–33.7x**、`gc::sweep` 强制全扫再提速 **1.75x**）已在 Round 5 全面落地。下一阶段最高杠杆方向：
1. **常驻单线程多容器 `clone3` Worker Daemon**：用单个持久 `engine` 进程 + `poll(2)` 管理同节点数百个 Host-Direct PID-NS 容器，消除每个容器进程的 `execve(init-pro engine)` 启动开销。
2. **Controllers 事件驱动 Informer 本地投影替代全量 LIST**：将 `endpoints::reconcile`、`statefulset::reconcile`、`replicaset::reconcile` 直接接入 `ObjectStore` 命名空间索引，省去高频调谐对存储的重复 `Arc` 切片构建。
3. **Kubectl 通用 `--watch` / `wait` 复用 `http_watch::WatchStream`**：将 `10-2` 沉淀的流式 chunked Watch 传输层推广到 `kubectl get -w`、`kubectl wait` 与 `logs -f` 统一断线续订。
