# k3as (init-pro) 核心架构差异剖析与全仓 Bug / 性能审计报告

> 审计基线：`node04:/root/k3as`（commit `4c7c8ee`，v0.3.3，21 crates / 610 `.rs` / 180,370 LOC）

---

## 1. k3as 与标准 K8s / K3s 的本质差异

`k3as`（交付为单一 multicall Rust 二进制 `init-pro`）并非在 K8s/K3s 外围套壳，而是面向 **单租户集群 / AI Agent / 高密度推理与游戏服务** 重新设计的极简容器与编排内核：

| 架构维度 | 标准 K8s / K3s | k3as (`init-pro`) | 本质收益与边界（ADR 锁止） |
|---|---|---|---|
| **容器启动链路** | `kubelet → CRI gRPC → containerd → containerd-shim-runc-v2 → runc → overlayfs + pivot_root + CNI` | `kubelet → EngineBackend (Unix sock) → single-thread engine → nsrun clone3(child_stack=0) → execve`（**Host-Direct 模式 Q60**） | 彻底消灭 containerd / shim / runc 守护进程与镜像解压开销；普通推理/业务 Pod 零镜像拉取 |
| **Namespace 隔离模型** | 默认隔离全部 6–7 类命名空间（PID/MNT/NET/UTS/IPC/CGROUP/USER）+ 强制私有 rootfs | **Host-Direct（`init-pro.io/rootfs: "/"`）**：核心隔离 **PID namespace**（`CLONE_NEWPID` + 私有 `/proc`）与 cgroup v2 资源边界；保留私有 `NEWNS` 仅做挂载传播隔离防污染宿主；**无 `CLONE_NEWNET`** | 进程视图清晰隔离、cgroup 限额与回收可控，同时零 overlayfs / 零 pivot_root / 零 veth NAT 损耗；强隔离场景（Agent 沙箱 Q63）才显式切回私有 rootfs + 独立 `CLONE_NEWNET` + Provider Broker |
| **文件系统（FS）** | OCI 分层 tar 解压 + overlayfs + `pivot_root` + 设备白名单映射 | **直接复用宿主机根文件系统 `/`**（`RootPlan::HostRoot`），直通宿主机 `/dev`（含多卡 GPU 直通 Q61）与宿主机预装工具链/模型权重 | 启动免 unpack/copy，GPU/大权重文件零冗余拷贝；租户隔离靠“一租户一集群独占节点”而非容器 rootfs |
| **网络（Network）** | Pod 独立 `netns` + CNI veth pair + bridge/flannel + kube-proxy iptables/IPVS NAT | **默认直接与宿主机网络互通**（共享宿主机 `netns`，无 `CLONE_NEWNET`，Pod IP 即 Node IP，直连宿主机环回与 LAN）；仅显式启用 flannel `CLONE_NEWNET` 时走 veth | 零虚拟网卡转发/NAT 损耗、零 kube-proxy 规则膨胀、服务直连宿主机 MySQL/ORLM |
| **编排控制面 & 存储** | Go 多组件（apiserver/controller-manager/scheduler）通过 HTTP+Protobuf 访问外部 etcd 或 kine(SQLite) | 单一 Rust 二进制，JSON-only K8s Wire 子集（Q10/Q59），进程内共享 `Arc<dyn StorageBackend>`（Q19，零 HTTP 往返），默认内存 `EmbeddedStorage` 或嵌入式 `rdb` RocksDB（Q33） | 极低内存占用（单进程）、协议兼容 `kubectl`/Argo/Ingress 生态 |
| **一级公民能力** | Ingress Controller（Traefik/Nginx）、Argo Workflows、AI Agent 全为外部 CRD + 独立 Pod/Sidecar 插件 | **全部内建为发行版一级公民**：<br>1) **HTTP/HTTPS/WSS & LLM Router**（`crates/router` + 进程内 `openrusty` + 4 WASM 插件 + 128MiB 多模态 Salt KV 亲和）；<br>2) **Workflow**（`argoproj.io/v1alpha1` `Workflow`/`CronWorkflow` via `arust-workflow` + 内置 `anyhome` NFSv3 共享工作区）；<br>3) **Agent & Llm**（`init-pro.io/v1` `Agent`/`Llm` + `opencoder` + Q63 无凭据沙箱 Broker） | 控制面与数据面同进程联动（Storage Watch 毫秒直推 Router/Workflow/Agent），运维面收敛为单二进制 |

---

## 2. 核心调用链图解

```
kubectl / HTTP Client
   │  (K8s JSON-only API, Q10)
   ▼
apiserver (crates/apiserver) ──► StorageBackend (Embedded / rdb RocksDB)
   │                                  ▲  ▲  ▲  (进程内 Arc 零 HTTP, Q19)
   │                                  │  │  │
   ├── controllers (Deployment/RS/Endpoints/GC/Workflow/CronWorkflow/Llm/Pipeline)
   ├── scheduler   (Pod + Agent + Llm 统一 Filter/Score/Bind 调度器)
   └── router      (内嵌 openrusty: Ingress :80/:443 + NodePort + ClusterIP + LLM :8180)
                                      │
                                      ▼ (LIST + WATCH)
node agent (crates/kubelet)
   ├── Pod sync ──► EngineBackend ──► init-pro engine serve ──► nsrun::clone3 (Host-Direct PID-NS)
   ├── Agent    ──► opencoder / Q63 hardened sandbox + Provider Broker (Unix sock)
   ├── Llm      ──► ORLM GPU Runtime (node02/03/04) + 零重启模型热切
   └── Anyhome  ──► 嵌入式 NFSv3 DirFs (/workflow/<name> 共享工作区)
```

---

## 3. Phase 1 全仓实证 Bug 台账（14 项真实缺陷）

| # | 模块与文件 | 精确符号 / 位置 | 缺陷根因与现网/测试影响 |
|---|---|---|---|
| **B1** | `crates/engine/src/session.rs` | `poll_bounded` | 握手后 `deadline=None` 进入无限 `sleep(20ms)` 循环，完全不检查 `SHUTDOWN`、`StdinTie` 父进程退出与 `pause_idle` 子进程退出，空闲长连接会导致引擎拒绝退出 |
| **B2** | `crates/engine/src/server.rs` & `session.rs` | `ACCEPT_POLL=20ms`, `IDLE_POLL=20ms`, `EVENT_SLICE=200ms` | 50Hz 忙轮询导致 `node04` 现网每个空闲 `--pause` 每天空烧 **3+ 分钟 CPU**；运行态 `next_event(200ms)` 不监听 Unix socket，致 `Ping`/`Signal`/`Exec` 最高阻塞 200ms |
| **B3** | `crates/engine-proto`, `engine/src/exec.rs`, `kubelet/src/engine/pump.rs` | `FrameKind::Stdout(2)/Stderr(3)` 混用 | 容器主进程 stdio 与 `exec` 子进程 stdio 复用同一帧类型，`pump.rs` 在 exec 窗口内把容器日志静默混入 `kubectl exec` 输出；且容器日志被无意义地经 Unix socket 复制到 kubelet 后丢弃 |
| **B4** | `crates/kubelet/src/probe_run.rs`, `probe_dispatch.rs`, `runner.rs` | `run_exec_probe(Option<&CriCtl>)` | `exec` 探针硬绑 `CriCtl`，未走 `Arc<dyn CriBackend>::exec_container`，导致 `--container-engine=builtin` 下所有 `exec` 探针 100% 失败（`"no staged crictl binary"`） |
| **B5** | `crates/apiserver/src/collection.rs` | `do_list` | 先 `store.list(&prefix)` 后 `store.current_revision()`，两者间并发写入会被标注为新 RV 却不在快照中，导致后续 `watch?resourceVersion=R+1` 永久丢失事件（Watch-Gap） |
| **B6** | `crates/controllers/src/controllers/endpoints.rs` | `reconcile` → `resolve_target_port(p, &pods)` | 传入整个 namespace 的全部 `pods` 而非匹配 `spec.selector` 的 `matched_pods`，导致同名 `targetPort` 跨 Service 串味路由到错误端口 |
| **B7** | `crates/apiserver/src/authz.rs` | `authorize` | 每次 API 请求全表扫描 RocksDB 反序列化全部 `ClusterRoleBinding` + 全 namespace `RoleBinding` + 逐条 `get` Role，且 `RoleBinding` 未按 `attrs.namespace` 过滤 |
| **B8** | `crates/router/src/llm_gateway.rs` | `scan_json_string_field`, `read_json_str`, `extract_routing_hints` | 转义序列（`\n`/`\t`/`\uXXXX`）解析失真；未匹配字段的值被当成下一轮 key；非 JSON multipart 也跑 5 遍 JSON 扫描；128MiB 请求最多重复全扫 5 遍（640MiB） |
| **B9** | `crates/router/src/llm_http_watch.rs` | `http_list_llms`, `read_next_watch_line`, `supervise_llm_http` | `connect`/`read_headers`/`LIST` 零超时保护可永久挂死 edge LLM Router；按 chunk 独立 `from_utf8_lossy` 破坏跨块多字节 UTF-8；LIST 响应无字节上限 |
| **B10** | `crates/router/src/llm_watch.rs`, `llm_gateway.rs`, `llm_external.rs` | `supervise_llm_storage`, `spawn_llm_gateway` | **现网已触发测试失败**：`supervise_llm_storage` 无条件读取宿主机 `/etc/k3as/llm-external-peers.json`，污染隔离测试导致 `llm_gateway_e2e` 红灯；且 `RouterPluginsSpec::Disabled` 被静默覆盖为 `LlmFullStack` |
| **B11** | `link_repos/arust-workflow/crates/workflow-engine/src/cron.rs` | `fire`, `reconcile` | `CronWorkflow` 丢弃 `spec.workflowMetadata.annotations`；无视 `spec.timezone` 导致 `Asia/Shanghai` 03:00 任务在 UTC 03:00（北京时间 11:00）错时触发 |
| **B12** | `crates/cli/src/anyhome_vfs.rs` | `FSMap::new` | 根目录存在 `id_to_path[0]` 但 `fsmeta` 误填 `fileid=1`，与 `next_fileid=1` 分配的首个子项 `fileid=1` 碰撞 |
| **B13** | `crates/kubelet/src/runner.rs`, `agents.rs`, `llms.rs` | `sync_task`, `agent_run_task`, `llm_run_task` | Watch 变更不触发执行循环（干等 2s/500ms/250ms 定时器），Pod 需经历 3 个 2s 周期（4–6 秒）才进入 Running；`launch.rs` `SOCKET_POLL=50ms` 额外拖慢启动 |
| **B14** | `crates/router/src/nodeport.rs`, `gate.rs`, `cli/src/anyhome_dirfs.rs` | 单线程运行时 / 双重 lookup / 每块 fsync | 全部 Ingress+NodePort 锁死单线程 `new_current_thread()`、`GatedRouter` 每请求双 lookup + 克隆 + IP 解析；`DirFs::write` 每块强刷 `sync_all()` + 每 RPC 重复 `canonicalize` |

---

## 4. 改造前基线门禁记录（2026-12-20 实测）

- **`cargo clippy --workspace --all-targets -- -D warnings`**：`0 warnings`（PASS）
- **`scripts/unsafe-audit.sh`**：`PASS (Q48 boundary intact)`（仅 `crates/nsrun` 含 `unsafe` 且全部有 `SAFETY:` 注释，其余 20 个 crate 均 `#![forbid(unsafe_code)]`）
- **`scripts/engine-singlethread-check.sh`**：`PASS (Q48 single-thread invariant)`（`engine` 仅依赖 `engine-proto` + `nsrun`，零 async/thread spawn）
- **`cargo test --workspace --locked --no-fail-fast -- --test-threads=8`**：**`2,467 passed / 2 failed / 0 ignored`**
  - 现网实证红灯 #1：`router/tests/llm_gateway_e2e.rs::storage_llm_watch_routes_models_sse_sessions_and_hot_evicts`（行 170 超时，根因 B10：`supervise_llm_storage` 无条件读入宿主机 `/etc/k3as/llm-external-peers.json` 污染隔离存储视图）
  - 现网实证红灯 #2：`router/tests/llm_http_watch_e2e.rs::http_llm_watch_discovers_and_drains_over_apiserver`（行 92 超时，同源根因 B10）
- **现网 `node04` 运行态观测**：`init-pro agent --container-engine builtin --builtin-rootfs host --llm-router-listen 0.0.0.0:8180` 下，十余个空闲 `init-pro engine serve --pause --host-net` 进程单日累计空烧 CPU `2m12s – 3m08s`/进程（根因 B2 50Hz 忙轮询）；`games-backup-node02-daily` `CronWorkflow` 声明 `timezone: "Asia/Shanghai"` `0 3 * * *` 实际触发于 `2026-12-20T03:00:01Z`（北京时间 11:00，根因 B11）。

