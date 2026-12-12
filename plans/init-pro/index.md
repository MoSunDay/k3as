# init-pro — Index (SSOT)

This file is the **single source of truth** for all 54 TODOs. The
`plan/<layer>.md` files mirror the same TODO IDs (same content, per-layer
grouping for easier editing). **Edit both in lock-step.** Layer 4 is split
across `plan/04-node.md` (T4.1-T4.10) + `plan/04b-builtin-engine.md`
(T4.11-T4.15, split at T4.14 for the file-size limit); the delivery plane
is `plan/08-delivery.md` (T8.1-T8.5, M1-M3).

Legend & rules: see `README.md` §6 and `template/TODO.md`.

## Status table

| ID | Layer | Title | Status | Depends on |
|----|-------|-------|--------|------------|
| T0.1 | 0 | 单一二进制 multicall crate 骨架 | done | — |
| T0.2 | 0 | 构建与 bundling pipeline | done | T0.1 |
| T0.2b | 0 | link_repos 钉定物化 (pin-clone bootstrap, Q38) | done | T0.2 |
| T0.3 | 0 | 公共基础设施 crate (log/config/signal) | done (长稳清扫 2026-11-26: drain 期二次 SIGTERM/SIGINT 直接 exit 130 (infra/signal.rs, B12)) | T0.1 |
| T0.4 | 0 | CLI: multicall + k3s 兼容 flag | done | T0.1, T0.3 |
| T0.5 | 0 | 规划体系与文档中枢 | done | — |
| T0.6 | 0 | 协议兼容性测试基线 (golden conformance) | done (长稳清扫 2026-11-26 P-E: golden 清单纳入 e2e/cases.toml 登记册 (15 shard 内 84 个 case id + harness gate G01–G05 = **89 个 distinct G id**; 完整清单以 `e2e/cases.d` 为 SSOT), 门禁 9 e2e-coverage.sh 校验登记册 ↔ BATTERY ↔ 日志证据; follow-up 2026-11-28 v4 隔离跑: golden **97 条 OK 断言行 / 0 FAIL** (断言行 ≠ id 数); post-review 2026-11-29: G23/G30 收尾改有界 SIGKILL + wait、G26/G30 有界 CRI 收敛等待, 断言/超时不放宽, v6 复跑仍 97/0 —— v6 为 R1/G61 轮修改前代码面; R1/G61 轮同日: G61 新增 `WL61_NEVER_READY` latch, PASS 需曾观测 `g61-sts-0 Running False ` (封住 Pending 无沙箱空通过, 既存条件本次闭环), POST/status GET/DELETE `--max-time 10`, 20 s 窗口与 ordinal-1 breach 断言不放宽; R1/G61 轮终版复跑 (同日 19:18–19:42, `/tmp/all-gates-r1-g61-final-20261129.log`, 源码指纹 `6aa838f7…` 前后一致): golden **97/0, G61 OK 且 latch 已武装** (修改后代码面; 此前同日首轮全门禁仅 clippy FAIL, 不计 PASS); 2026-11-30 再评审轮: G61 读纪律补全 —— 每次观测读取严格 (READ-FAIL 不算「无 pods」)、全 20 s 窗口任一读失败即 inconclusive FAIL、删除前再终检一次, 门/预算/case id 不变, 终版 all-gates (`/tmp/all-gates-review-fixes-final-20261130.log`, 指纹 `57a3462e…` 前后一致) golden **97/0, G61 OK** (上述 R1/G61 轮证据属其代码面); review-closeout 2026-12-01 (r1 all-gates `/tmp/all-gates-review-closeout-r1.log`, 指纹 `c2087720…` 前后一致): golden **97/0** (修改后代码面); 登记册计数口径订正: **46 suites / 321 total cases** (登记册全部 case id; 2026-12-02 trial-closure: DL12/DL13 入册, 319 为其前口径), golden G id = 84 shard case id + 5 harness gate (G01–G05) = **89**, registry-wide **96 个 G 前缀 id** 仅在计入 agent-exec-e2e 额外 7 个 G1–G7 时成立, 97 是 OK 断言行数 (≠ id 数); G60–G63 登记在 `golden:workloads`, G64–G66 登记在 `golden:cronworkflows` (搭 workloads pair, 随其 SKIP)) | T0.1 |
| T1.1 | 1 | 资源模型与 API group schema | done | T0.3 |
| T1.2 | 1 | APIServer 核心 (REST + kubectl 真实交互) | done (长稳清扫 2026-11-26: LIST 先按 key 排序再切分页游标 (A1); 请求 deadline 1800 s + 并发上限 1024 + load-shed 503 (A7); watch timeoutSeconds 服务端到点结束流 (P-E/F 修复 3)); follow-up 2026-11-28: PATCH 并发 409 补齐——无显式前置条件且可安全重放的 patch 在 CAS Conflict 后 GET 重放, 最多 5 次; 显式 RV / SSA / 不可重放语义 CAS Conflict 时直接 409、不自动重放, JSON Patch `test` 对投影后的 `current.mod_revision`, 非法 RV → 400 Invalid (`patch_conflict.rs`, 新增回归已入 workspace 总门禁); 2026-11-30 再评审轮: Node `/status` PATCH 接入同一 `replay_patch` 状态机 (无调用方 RV 前置条件 → fresh 重读有界重放 5; 显式 RV → 单次, stale 即 409 零写; json-patch `test` 对投影 RV; 非法 RV → 400 且先于任何读写; 仍只写回 `.status`), 真实 status 路由回归 `tests/node_status_patch_conflict.rs`; DELETE `?resourceVersion=` 严格解析 —— 非法值 400 且在任何读写之前 (原 `.ok()` 吞掉 = 静默无条件删除), 省略/空串**当时**仍为无条件删除 (review-closeout 轮起改为 fresh-read CAS, 见下), `tests/delete_rv_precondition.rs`; review-closeout 2026-12-01 (Q59 as-built; r1 all-gates `/tmp/all-gates-review-closeout-r1.log` workspace **2198/0/0**): DELETE 一律 CAS —— 无调用方 RV 时 fresh 读 revision 作 CAS (软删戳 / 剥 marker / 硬删), 丢 CAS 重读重判, 有界 `MAX_DELETE_RETRIES = 3` (耗尽 409), **不再有无条件删除**; 显式 RV 仍严格 (stale 409 零写); `v1.DeleteOptions` body (uid/RV/propagationPolicy/dryRun 与 query 合并, 畸形 400 先于读写, 冲突 400); `deletionTimestamp` / finalizers 服务端拥有 (每条写路由共用: 非终止加戳 400 / 终止中清改戳 409 / 终止中加 finalizer 409 / 省略或 null 无意见); Orphan marker 服务端拥有 (植入/剥离拒绝, 丢 CAS 回滚重判, 写后校验); UID/RV 围栏含无 RV PUT (fresh 读 CAS); 非 DELETE 写路由 `dryRun=All` → 400 Unsupported (原为静默真写), DELETE 真投影零写; 子集差异 (刻意): DELETE `rv=0` 409 / POST+SSA create 带 deletionTimestamp 400 / SSA create RV 须空; 新集成套件 16 个 (名单见 Q59/Q65 注记); review-fix r2 (2026-12-01c, Q59 as-built): SSA `ManagedFieldEntry` 增可选线上字段 `subresource` (缺省/空 = 主资源, 主资源条目不出现该字段), 归属 / 冲突 / prune 按 `(manager, operation, subresource)` 三元组键控 —— 同名 field manager 在主资源与 `status` 子资源上各自独立持有 fieldsV1 (`api/apply/mod.rs`, `nodes/status` PATCH apply 路由传 `ApplyOptions::subresource`, 主资源 apply 恒 `None`; `pods/status` 目前仅 PUT); 实现落盘, r2 面已提交 (24a79ee); 试用面证据见 2026-12-02 条目 (r1 2198/0/0 属旧代码面历史) | T1.1, T2.2 |
| T1.3 | 1 | 认证授权 (T1.3a TLS+静态 token Q47 + T1.3b RBAC supported-subset, 均落地 S50) | done | T1.1 |
| T2.1 | 2 | etcd 语义数据面（纯 Rust 实现，Q17） | done | T0.2 |
| T2.2 | 2 | etcd v3 数据面 = APIServer storage backend | done | T2.1, T1.1 |
| T2.3 | 2 | rdb/RocksDB 持久化后端 (kine 语义, Q33) | done (长稳清扫 2026-11-26: compaction POLICY + 周期驱动补齐 (机制自 T2.2/T2.3 在但无生产调用方; rdb:// only, 300 s, DEFAULT_RETAIN 1000, B3)); P-D: LIST/replay/compaction 的同步 RocksDB 扫描移到 blocking pool (rdb_backend/scan.rs, G3); 清洁 10800 s 常速 soak r4 2026-12-01 (`/tmp/soak-review-fixes-clean-10800-r4.log`, PASS 7/7, 360 监控窗口零外部负载): rdb:// server RSS 50/136/102M 首/峰/末 (峰 < 210M 界), 8606 轮 ERRS=0, 重启存活 — 历史 SK3 RSS 验收阻塞在该代码面关闭; review-closeout 代码面清洁 soak r1 2026-12-01 亦 PASS 7/7 (`/tmp/soak-review-closeout-clean-10800-r1.log`, 359 监控窗口零外部负载: RSS 49/136/115M 首/峰/末, 8516 轮 ERRS=0) (均非 heap 根因修复/保证; 见 2026-12-01 / 2026-12-01b 条目) | T2.2 |
| T3.1 | 3 | kube-controller-manager 等价核心循环 | done (长稳清扫 2026-11-26: GC cache-sync 门 (A2) + reconcile panic 受监督 (A3, commit 13e26a2); Endpoints 带 Service controller ownerRef (B4); DRAIN_KINDS × served kinds 交叉核对 (B5)); P-D: node_cidr /0 panic + 独占 end 环回 (A2), GC 不删 PVC (A3) + owner 比 uid (A4), leadership 丢失释放 in-flight key (A5), informer re-LIST 退避 50 ms→5 s (A6); follow-up 2026-11-28: informer 起点 `max(max_rev, cluster_rev+1)` (静默前缀在 compaction 后不再自旋; `informer_compaction` 回归) + **per-owner-kind GC 权威** (未挂载/未同步 cache 不权威; `--disable-pipeline` 不误删 Build/canary; Embedded + RDB 重开回归); 2026-11-30 再评审轮 (Q20 as-built): GC sweep 删除改为对本趟 LIST 到的 RV 做 compare-and-delete (`Client::delete_if_revision`; Conflict/NotFound 良性跳过, 无 RV 的 listed 对象保留, 永不回退盲删, per-dependent 错误隔离) + Orphan 意图前移到 informer 同步 pre-apply hook (`run_with_pre_apply`, `Pending` → post-apply `Applied`, sweep 跳过 pending 意图的 dependent); **显式边界**: 意图表进程内内存、无崩溃安全, relist 合成 DELETE (`prev: None`) 无 owner 对象无法登记意图; review-closeout 2026-12-01 (Q20 as-built): 授权删除登记为 claim (`gc_claims.rs`: 覆盖其 owner 的 Orphan 登记到达即撤销, `seq` 代 + uid-strict owner 身份, 随 owner intent 终止, 新 term 清表, post-CAS 答 `Revoked` 则本趟失败不 prune) + Orphan 任务进 leadership 持有注册表 (`gc_tasks.rs`: 单 supervisor + `JoinSet`, `abort_set` 连带中止, 不再 detached); **显式边界 (续)**: 意图/claim/任务表进程内内存无崩溃安全 (重启即丢, 2 s backstop + owner DELETE 事件重建), `OwnerDeleted` 逐 owner 事件入队无合并/上限 (规模未实测); 新测试 4 个 (`gc_*_tests.rs`), r1 all-gates workspace **2198/0/0** | T1.2, T2.2 |
| T3.2 | 3 | 调度器 (kube-scheduler 等价 + extender seam) | done | T1.2, T4.1 (由 Q24 spike 满足) |
| T3.3 | 3 | bootstrap / 证书 / token 轮转 | not-started | T1.3, T2.2 |
| T3.4 | 3 | HA 多 server (etcd 集群 + 选举) | abandoned (user-adjudicated, Q67 2026-12-02: 内网单租户试用口径放弃; 闭环分母 54 → 53 可收口; 重开需新裁决) | T2.2, T3.3 |
| T4.1 | 4 | containerd bundling 与 CRI 实现 | done (长稳清扫 2026-11-26: containerd spawn 致命错误分类不再无限重试 (C12) + ctr 调用 kill_on_drop 有界 (C13)); P-D: cri 临时配置 O_EXCL + 0600 + nonce 重试 (C2) | T0.2 |
| T4.2 | 4 | kubelet 等价 (pod 生命周期 + status) | done (Scope A+B+C, Sprint 24; 心跳顺带收敛 kubelet-port 注解 1242c5f, 双节点实测 Sprint 37c); 长稳清扫 2026-11-26: node status 语义写门 (B2), drain/body 读/pull 有界 (C2), 磁盘压力镜像 GC (C3), pod 删除残留 + 7 天日志保留 (C4); P-D: watch re-LIST 退避 500 ms→5 min (watch_backoff.rs, K10), agent 退出 kubelet drain 20 s 上界 (C6), HTTP body 字节上限 + chunk-size 十六进制 (K7), probe period/threshold 钳 ≥1 (K9); review-closeout 2026-12-01: 探针声明 **tri-state** (`ProbeHandler::Invalid` 带原因 —— 声明但畸形/无法忠实执行者永不运行且保持 NotReady + Warning 事件; 命名端口/HTTPS/非空 host/自定义 httpHeaders/多 handler/畸形 knobs 均 invalid, 不再静默回退 80; `terminationGracePeriodSeconds` 须 ≥1 否则 invalid) + 有界公平并发 dispatch (`probe_dispatch.rs`) + tracker 按 pod incarnation (`ns/name#uid:<uid>` + container id/attempt) 隔离, 新 incarnation 不继承旧 tracker | T4.1, T3.2 |
| T4.3 | 4 | CNI/网络 (flannel 等价 + ServiceLB L4) | done (Scope A flannel CNI Q34 + Scope B ServiceLB announce/L4 Q41 + **Sprint 51 Scope C**: ClusterIP 分配面 apiserver `--service-cidr` wired (Q44, 默认 10.43.0.0/16, fail-closed) + Router VIP 承载面 `clusterip.rs`/`vip.rs` loopback 别名 (Q57 折叠复用, single-node scope) + flannel host-gw 后端 F6a-F6d 实证; 两节点跨机 host-gw F7/F8 环境门控 SKIP (FLANNEL_E2E_REMOTE_NODE); netpol 归 T4.4, wireguard informational F9); 长稳清扫 2026-11-26: flannel 受监督重启 + NetworkUnavailable/FlannelExited 诚实上报 + 旧 bundle 清理 + drain 10 s 上界 (C8) | T4.2 |
| T4.4 | 4 | 网络策略 (netpol 等价) | done (**Sprint 52, Q64**: upstream-1:1 `networking.k8s.io/v1` NetworkPolicy 手写类型 + discovery 注册——golden **G31 字节锁步变更**, fixture+断言+注册同 commit 原子落地 (T0.6 合并门纪律); 子集准入 (Q59): ingress/egress 隔离 + podSelector/namespaceSelector/ipBlock(cidr+except) peer + TCP/UDP 数字端口 + policyTypes k8s 默认, SCTP/命名端口/非法 peer 混排 → 422; 执行面 = agent 侧 netpol_keeper 5s 全量重生成 LIST 循环 + netpol_compile 纯函数编译 + **in-tree iptables shell** (`INIT-PRO-NPOL-FWD` FORWARD pos-1 分发链 + per-pod `INIT-PRO-NPOL-{I,E}<12hex>` 链: conntrack ACCEPT + allow + 终端 REJECT, 单次 `iptables-restore --noflush` 幂等重写 + 陈链剪枝, LIST 失败降级 WARN 停最后好程序, teardown 零残留; trafficmngr 评估后弃); Q52 builtin 节点/hostNetwork Pod 永不 policing; `--disable-network-policy` agent 默认开、server accept-noop-warn (k3s parity, t80); 证据 netpol-e2e NP0-NP4 **12/12**, all-gates gate-8) | T4.3 |
| T4.5 | 4 | 节点注册/心跳/代理隧道 | done (注册/心跳 T4.2 Scope A 已落; **Sprint 52 隧道面, Q65**: agent 主动拨号反向中继 (长轮询, JSON-only Q10 + agent Q47 bearer token)——`tunnel/register`(心跳锚) · `tunnel/next`(server park 25s, 204 空 / 200 `{id,method,path,headers,bodyB64}`) · `tunnel/responses/{id}`; `tunnel_registry` park=活性 (LongPollGuard drop unpark) + 代际守卫 + 死泊自愈, `RELAY_TIMEOUT_SLA`=10s; `kubelet_hop::call_kubelet_relayed` **直连优先**、仅 transport 错误回退中继 (HTTP 错误状态不回退, 回退失败同 502 形状, Q31 客户端透明; 单节点姿态零变化); dialer 默认开 (退避 1s→15s, 客户端轮询帽 35s>server 25s, 重注册 SLA ≤30s), `--disable-proxy-tunnel` 退出 (t81); `--node-ip` 未设改 `detect_outbound_ip` 出向探测——node2 不再广告 127.0.0.1; 证据 acceptance-2node **16/16 两轮**: T1 exec 穿 kubelet 端口 INPUT DROP 经中继 / T2 断线重连 SLA / T3 disable 回归); P-D: 隧道注册表未认证 park 不再建项 + Node 删除即遗忘 (A8); review-closeout 2026-12-01 (Q65 as-built): A8 收紧 —— Node 隧道状态仅在**确认对象已删**的 DELETE 后遗忘 (`forget_node_tunnel`; 软删 / 失败 / 中止保留), 回归 `tests/delete_tunnel_state.rs`; r1 all-gates workspace **2198/0/0** | T4.2, T1.2 |
| T4.6 | 4 | Pod 日志布局与轮转 (日期目录 + 100MB copytruncate, Q39) | done (Sprint 32) | T4.2 |
| T4.7 | 4 | 容器 env/envFrom 投射 (literal + ConfigMap/Secret ref, optional 语义; S38) | done (Sprint 38) | T4.2 |
| T4.8 | 4 | 探针补全: tcpSocket + exec (httpGet 已有; S39) | done (Sprint 39; tcpSocket connect-then-close 数字端口 + exec argv verbatim rc==0; 命名端口 IntOrString Deferred); 长稳清扫 2026-11-26 P-D: probe period/timeout/threshold 钳到 ≥1 且饱和不回绕 (K9) | T4.2 |
| T4.9 | 4 | 资源限制 → CRI linux.resources + QoS 分级 (S40) | done (Sprint 40; cpu shares/quota(-1)/period=100000 + mem limit 经 kubelet::resources 纯函数映射 upstream 惯例; status.qosClass 三级; quantity 解析 SSOT 移 common; e2e resources-e2e.sh R1-R4 容器内 cgroup 断言; capacity/eviction Deferred) | T4.2 |
| T4.10 | 4 | kubelet 卷消费扩展: hostPath + PVC (经 bound PV 解析; S45) | not-started (S45 排期) | T4.2, T6.2 |
| T4.11 | 4 | 内置容器引擎内核 P1: clone3/namespace + 单线程 engine + 帧协议 (无 runc/containerd, Q48) | done (P1 kernel+protocol; `engine-run`/`engine serve`); 长稳清扫 2026-11-26: unpack symlink 守卫 (C1), PartGuard 半写清理 (C11), engine 日志写失败降级 (C9), PDEATHSIG 重置 + 孤儿探针 (C10), engine --exit-on-stdin-eof; P-D: engine 启动失败不留活 Child, kill + 有界 reap (K5) | T4.1 |
| T4.12 | 4 | 内置引擎 kubelet 接线 P2: `EngineBackend`/exec + `--container-engine=builtin` 真实选择 (Q49 进程池 + Q50 日志/exec 流 + Q51 探针回退) | done (Sprint 41; host-rootfs Pod 生命周期闭环, 镜像/CNI 留 T4.13); P-D: boot probe 预算后等待有界 + reap 走 blocking pool (C1) | T4.11, T4.2 |
| T4.13 | 4 | 内置引擎镜像存储 + Pod 网络面 P3 (网络面 = host netns 共享 Q52; 镜像存储 = registry-v2 拉取 + 共享层解包 + per-container overlayfs Q53/Q54) | done (Sprint 42 网络面 Q52; Sprint 43 镜像存储 M1-M5; Q55 后镜像链降为 host 引擎下注解 opt-in, 代码保留); P-D: engine serve 退出路径清 socket + pause rootfs (C5); 镜像侧 staging 目录对 GC 不可见 (K1), GC/usage walk 走 blocking pool (K2), manifest 4 MiB 上限 (K3), in-flight 拉取锁表 Weak 有界 (K4) | T4.12, T4.3, T6.3 |
| T4.14 | 4 | 内置引擎宿主根文件系统 (host-rootfs 默认 `--builtin-rootfs host\|image` + `init-pro.io/host-mounts`/`init-pro.io/rootfs` 注解, Q55) | done (Sprint 44, Q55) | T4.13 |
| T4.15 | 4 | 内置引擎 host-direct 字面量 `/` 执行 (tenant-dedicated 集群内普通推理性能画像; builtin + host rootfs + Pod 注解显式选择, 宿主 `/dev` 直通, Q60) | in-progress (S47 实现+fake/本机 root 证据 HD1-HD5 落库: 严格三重选择、无镜像动作、无 pivot/NEWNET、宿主 /dev 直通; node04 真机验收与 HD 真硬件面待现场) | T4.14 |
| T5.1 | 5 | openrusty h2c 网关嵌入 (进程内库依赖, Q32) | done | T0.3 |
| T5.2 | 5 | HTTP 管线 + phase hooks (openrusty h2c gateway 承载) | done | T5.1 |
| T5.3 | 5 | 路由模型 + 上游解析 (RouteTable / reflectors / resolver) | done | T5.1, T5.2 |
| T5.4 | 5 | 内置 Router 核心 + Ingress (networking.k8s.io/v1) → 路由编译 (openrusty h2c 网关嵌入, Q32) | done (长稳清扫 2026-11-26 P-D: 连接上限 4096 + header 读超时 30 s + drain 2 s (G1), nodePort/ClusterIP bind 失败 5 s 重试 (G2)) | T5.2, T5.3, T1.1 |
| T5.5 | 5 | 热加载 / 动态配置 (T5.4 已含 openrusty `apply_config` 请求间 no-restart reload；剩余：live informer / drain / shared-dict 等价 / 动态证书 等价；S41 slice: ingress_listen CLI 接线已落——`server --ingress-listen <ADDR>` 默认关, 2026-11-25 双节点实测, 见 CHANGELOG Slice 条目) | not-started (S41 slice done) | T5.4 |
| T5.6 | 5 | ServiceLB (L4/LB 数据面) | in-progress (NodePort plane Q28/Q32 + announce/L4 数据面 Q41 done; 剩余 SNI/TLS passthrough, 依赖 T5.5) | T5.4, T4.3 |
| T5.7 | 5 | 内置 Router 作为平台配置变量 | not-started | T5.4, T4.5 |
| T6.1 | 6 | manifest 自动部署 (HelmChart auto-deploy) | not-started | T1.2, T3.1 |
| T6.2 | 6 | 标准 addon (T6.2a 内嵌 Cluster DNS S43/Q45 + T6.2b local-path S44/Q46; metrics-server 按 Q59 S49 决策**显式弃置**于前向支持子集外) | not-started | T6.1, T4.3 |
| T6.3 | 6 | 内嵌 Docker Registry v2 镜像仓库（tag 保留策略，默认最近 10 + keep-forever 不计入，Q40） | done (Sprint 33; Sprint 34 hardening); 长稳清扫 2026-11-26: docker save 流式导入 (A1, commit 13e26a2), push 客户端 deadline (B7), 残留 upload 回收 (B9); P-D: index 子镜像随父级联 GC (B1), 被引用 blob DELETE 409 BLOB_REFERENCED (B2) | T0.3 |
| T7.1 | 7 | AI Agent workload (init-pro.io/v1 `Agent` 一级资源, 原生调度绑定; Q35 重写, 原 AgentWorkload→Pod 物化废弃; extender 策略面留 T7.2) | done (Phase A Sprint 26, Q35 + Phase B 节点执行 Sprint 30, Q37); 长稳清扫 2026-11-26 P-D: Agent watch re-LIST 退避 (watch_backoff.rs, K10); follow-up 2026-11-28: 状态写回 `PatchOutcome` Applied/Deduped/Failed——仅 2xx 才确认 `Written`, 失败同 body 重发 (F4 「先记后发」债务项闭环); `RunnerMissing` 仅在成功/确认后标记 reported, 维度 `name#uid`; post-review 2026-11-29: `session_id_from_stderr` 仅接受 `[A-Za-z0-9_.-]{1,64}`, 非法即无 session id (legacy/hardened 共用, 控制字符进不了 condition message) | T3.2, T1.2 |
| T7.2 | 7 | 宿主 GPU 直调调度 (标准 `nvidia.com/gpu`/`amd.com/gpu` 扩展资源, builtin host-direct 优先, 整卡逻辑独占 + 稳定设备分配, Q61) | done (NVIDIA 真机收口 2026-12-12, commit `ff9fa1d`; AMD ROCm 仍限 fake/offline 口径): 富 GPU 拓扑标签与实时去抖遥测 (`d0a130a`/`f4c7cd8`)、统一 Pod+Llm 持久账本 v2 (`426c8e5`)、异构 arch/VRAM/BinPack 调度与防二次扣减 (`8f71470`/`ff9fa1d`)、`/dev/nvidia*` 预检与 `WaitForCacheSync` 重启租约保活 (`2530709`/`c7bf16c`)；三节点真机 (`node02` 4060Ti `sm_89` / `node03` 3×V100 `sm_70` / `node04` 2080Ti `sm_75`) GPU1–GPU6 实测全绿，报告见 `ops/gpu6-real-hardware-report-2026-12-12.md` | T4.15, T3.2 |
| T7.3 | 7 | argo-workflows 最小化整合 (Workflow/CronWorkflow 一级公民内置; engine+model 抽取为 link_repos/arust-workflow pin, Q42) | done (Scope A+B+C, Sprint 23; Q42 抽取 Sprint 36) | T1.2, T3.1 |
| T7.4 | 7 | anyhome 一级公民 + workspace 自动挂载 (内嵌 NFSv3 记忆面, Q36; S54 Q66 rebase: anyhome 实体下线, 平面换底 nfsserve 直连 + 内嵌 DirFs, 语义/用户面契约不变) | done (Sprint 27, Q36; Sprint 54 rebase Q66); 长稳清扫 2026-11-26: anyhome drain 10 s 上界 (B12); P-D: FSMap 重列 ENOENT 竞态跳过 (C3), keeper 同步走 blocking pool (C4), NFS helper exec 30 s 上界 (K8) | T7.3, T4.2 |
| T7.5 | 7 | anyhome Pod 级注解挂载 (init-pro.io/anyhome rw/ro + anyhome-mounts 多路径; apiserver 创建/SSA/replace defaulting + 碰撞消歧 + keeper 预建目录, Q43) | done (Sprint 35 + 36b hardening, Q43; Sprint 54 Q66 底座更换零触碰, e2e 原样复跑) | T7.4, T1.2 |
| T7.6 | 7 | llama.cpp-first 宿主推理 (Q62) + 内置 ORLM `Llm` 一级推理与 `openrusty` `cache_salt` 路由演进 (Q69–Q71, `plan/07b-builtin-llm-orlm.md`) | in-progress (S47 llama.cpp fake-scope 保持开放 INF6; **2026-12-12 ORLM 内置 `Llm` 主线全量闭环**: `init-pro.io/v1 Llm` + `node03` 3×V100 双模型在线 + `openrusty` `vllm-kv-scheduler` `cache_salt` 路由 + `scripts/llm-router-e2e.sh` LR1–LR8 纳入 `all-gates.sh` + `scripts/llm-real-gpu-e2e.sh` 12/12 真机全绿; 详见 `decisions-llm-and-games.md` Q69–Q72、`features/builtin-llm.md`、`docs/ops-llm-and-games-runbook.md`) | T7.2, T3.1 |
| T7.7 | 7 | Agent action interception + Linux sandbox (节点/operator default-deny 策略, 中央 tool/subagent gate, nsrun/clone3/cgroup 隔离, per-attempt provider broker, Q63) | done (as-built 摘要, 细节见 `plan/07-agent-scheduling.md` T7.7 As-built + `decisions.md` Q63 as-built 注记: S48 Stage A+B 策略/沙箱执行面 → **S49 D7** staged `agent-runner` 进程内 gated-registry 分发缝 + `--agent-require-sandbox` 强制硬化 (sandbox-e2e SA1–SA8 23/23, workspace 1375, golden 68/68) → 长稳清扫 2026-11-26 attempt 生命周期加固 (C5/C6/C7/C14 + H1–H6) → **follow-up 2026-11-28 D8 provider 桥兑现** (hardened runner 只经 per-attempt Unix broker 访问 loopback provider, 缺 broker exit 7 无回退; ELF/policy staging + `.init-pro` 加固; sandbox-e2e **SA9a–SA9h**, v4 隔离跑 37/0; 上游 loopback-only 边界不变) → **post-review 2026-11-29 hardened readiness 按 record 路由** (`agents.rs` 门 = legacy runner 或 `hardened_stack_ready`; `hardened_branch_owns` 让 `spec.sandbox`/mandating record 不再被 `RunnerMissing` 遮住: 无 runner → `SandboxUnavailable`, mandating legacy → `SandboxRequired`, malformed → `SandboxSpecInvalid`; broker 半配置只列缺失变量名告警、仍 fail-closed; harness `env -u` 清理 + a7/SA6 premise + SA5/SA9e status/server.log canary, v6 **38/0**) → **再评审 2026-11-30 attempt-token SlotGuard 无重叠租约** (`agents_slot.rs`: 槽 = (uid, AttemptToken), `SlotGuard` 租约持有贯穿 attempt teardown 与终态写; cancel 只信号不摘槽 → 同 uid rebind / delete+re-create 均不重叠; pre-spawn cancel 零 Running 写/零 runner/broker/engine; sender-gone 停驻不空转; broker 有界并发 8+8、`broker busy`、revoke 有界确认终止; 终版 all-gates sandbox-e2e 仍 **38/0**)) → **review-closeout 2026-12-01 工作区 I/O 有界隔离** (Q63 as-built: `agent_sandbox_workspace_io.rs` —— 可能卡在 wedge NFS 的工作区步骤与 per-attempt staging/teardown 各在自有 detached 线程运行 (不占 tokio 阻塞池), 超时不假装 kill 而是键隔离 (quarantine) + `Lease` 租约 (隔离键 `Busy`), 两个独立有界池 (`IoKind::Workspace` 按 mount root 键 / `Stage`) + per-key 上限, 超限等待预算后 `Saturated` 拒绝不排队, 超时 I/O 步 fail-closed 瞬态 `Pending`; **边界**: legacy 非 hardened runner 的 spawn/chdir + 内联 `/proc/self/mounts` 仍在隔离缝外; sandbox-e2e 仍 **38/0**, r1 all-gates workspace **2198/0/0**) | T7.1, T4.14 |
| T8.1 | 8 | 镜像交付信任 + registry push client (M1; certs.d 明文 HTTP 渲染 + docker save 导入, Q38/Q40) | done (Sprint 45); 长稳清扫 2026-11-26 P-E: delivery-e2e DL1–DL10 真实 server 套件纳入 battery | T6.3, T4.1 |
| T8.2 | 8 | TrafficSplit 加权一键切流 (init-pro.io/v1, 短名 ts, Q57) | done (Sprint 45, Q57); 长稳清扫 2026-11-26 P-E: delivery-e2e DL6 (split spec 往返) 纳入 battery | T5.4, T1.1 |
| T8.3 | 8 | ServicePipeline/Build 内嵌 CI/CD 控制器 (M2 core, Q56) | done (Sprint 45, Q56); 长稳清扫 2026-11-26: 宿主构建镜像保留 3 (B8) + push 传输失败可重试 5 次后 Failed (B10); P-D: executor 输出流式封顶 256 KiB (B3) + scratch 目录 24 h 清扫 (B4); P-E/F 修复: 同 tag 取最新 Build 按名字序会风暴 (~34 Build/s) → latest_build_for_tag; hold_failure 判据让 SP 卡 Building → 要求 phase Failed; soak-e2e SK1–SK7 (P-F); follow-up 2026-11-28: 每 ServicePipeline 保留最新 **10** 个终态 Build (active 不删, creationTimestamp→数值 RV→name 排序——apiserver 暂不打 creationTimestamp 时实际回退到终态写入数值 RV 再按 name; paused/deleting/abort pipeline 跳过 sweep; 每趟最多删 64, `pipeline/retention.rs`); DL11 converged 短路先于 active mirror (stray Holding Build 不再把 Promoted 回写 Building); post-review 2026-11-29: `plan::history_key` 补末位原始 RV 字符串兜底 (非数值 RV 不再退化为同键), promote/retention 共用; review blocker R1 同日: 非 converged 趟把同一个 `latest_build_for_tag` 结果作为 protected 传给 retention, 在 stale 前缀豁免 (界 retain+1=11, 不是无界; Failed 同 tag 持续保护, Succeeded promote 后下一趟恢复 newest-10; active/owner/64/错误语义与 history_key 四元组不变) — 终版 all-gates 复跑 (`/tmp/all-gates-r1-g61-final-20261129.log`, RESULT PASS): workspace **1878/0/0**, controllers 227/0 含全部 17 个 retention 测试, delivery DL1–DL11 PASS; canary 共用保护计算但无 canary 专属翻回动态证据; 既存残留「非 converged 遇未知 Build phase 仍被 active mirror 阻塞」已于 2026-11-30 再评审轮闭环 (见下); 2026-11-30 再评审轮: (a) fresh 删除基线 —— 每个 mutating pass (非空删除计划或非 converged 趟) 先 re-GET 并要求 `retention::same_deletion_basis` (uid/删除标记/spec+status 语义等价; 不同则零删除), 相等则从 fresh 对象重算; (b) 非 converged 持未知 Build phase 子对象 → fail-closed 为一次终态稳定 `Failed/InvalidBuildPhase` (`hold_invalid_child`, 不 promote/mint/改写子对象, 不计入终态 retention); (c) `BuildFailed` 报告门控 = phase Failed ∧ `lastBuild.name` 同 ∧ `Ready=False/BuildFailed` 条件 (幂等); retention 目录测试 17→27 (stale 5 + unknown_phase 5) + plan/tests 1, 三项**无 e2e**; 终版 all-gates (`/tmp/all-gates-review-fixes-final-20261130.log`, RESULT PASS): workspace **1984/0/0**, delivery DL1–DL11 PASS; 清洁 10800 s 常速 soak r4 2026-12-01 (PASS 7/7, 零外部负载): SK2 574 bumps → 10 Build children / 无同 tag 重复, SK7 重启后 keeper + keep-tag b1 + observedTag=b8596 存活 (retention/registry 长跑证据; 见 2026-12-01 条目 —— 属 review-closeout 修改前代码面); review-closeout 2026-12-01: retention 每个 candidate 的 fresh GET 守卫 = **uid 同一对象 + owner 归属 + 仍终态 + 非当前 tag 引用**, 删除以 fresh GET 返回的 RV 作 compare-and-delete (丢 CAS 重读有界 3 次, NotFound 幂等; `same_deletion_basis` 对 pipeline 自身比 uid/删除标记/spec+status 语义); pending promotion 在 `spec.image.tag` 被操作员翻走后**不再应用** (`promotion_matches_spec`), 弃置发布经同一提交点 `supersede_release` 一次性回收 (见 T8.5); 终版 all-gates (`/tmp/all-gates-review-closeout-r1.log`) workspace **2198/0/0**, delivery DL1–DL11 PASS, **无翻回动态 e2e**; review-fix r2 (2026-12-01c): ServicePipeline 带 `init-pro.io/canary-cleanup` finalizer 时 DELETE 为 `Terminating` 等待 (提交清理期间保持 Terminating, 见 T8.5), 外部 finalizer 原样保留, 终态删除 RV-CAS 不再无条件删; 面关闭 (`--disable-pipeline`) 下带 finalizer 的被删 pipeline 保持 Terminating 直到重新启用或操作员摘 finalizer (无人重置 TrafficSplit 权重); 实现落盘, r2 面已提交 (24a79ee); 试用面证据见 2026-12-02 条目, r1 2198/0/0 与 soak r1 属旧代码面历史 | T8.1, T6.3, T1.2, T3.1 |
| T8.4 | 8 | pipeline 面收尾: CLI flags + 进程内 e2e (M2, Q56) | done (Sprint 45, Q56); 长稳清扫 2026-11-26 P-E: delivery-e2e DL1–DL10 纳入 battery + e2e/cases.toml 登记 | T8.3 |
| T8.5 | 8 | canary 发布控制器 (M3, Q58) | done (Sprint 46, Q58); 长稳清扫 2026-11-26 P-E: delivery-e2e DL7–DL9 (promote/abort/invalid) 纳入 battery; canary 失败 status 写入判据随 hold_failure 修正; review-closeout 2026-12-01 (Q58 as-built): 发布身份钉在 `status.rollout` (`pipeline/canary/identity.rs`), roll / abort / rollback / supersede 只用钉住身份、不用可能改名的 live `spec.release`; wind-down 无名字时 pending marker → 唯一 owned pair (identity 标签 + ownerReference, 优先于改名 spec) → spec 恢复 + identity sweep; 无法归属 → `Failed/ReleaseIdentityAmbiguous` fail-closed 永不按裸名删; `spec.release` 移除 → `abandon_release` 直接提升; 提交点 `commit.rs`/`repair.rs` 先 CAS `status.pending` marker 再副作用, 崩溃 `resume_pending` 续做; 翻回/过渡动态 e2e 已落地 (2026-12-02 trial-closure: DL12/DL13 + `canary/{flipback,transition}.rs`; 删除 e2e 仍无); r1 all-gates workspace **2198/0/0**; review-fix r2 (2026-12-01c, 删除缺陷): `roll` 在首个 canary 子对象存在**之前**给 pipeline 加 `init-pro.io/canary-cleanup` finalizer (`pipeline/finalizer.rs`), DELETE 变为 `Terminating` 等待而非带走 split 记录的硬删; `canary::cleanup_on_delete` (`canary/teardown.rs`) 以 fresh 对象为基: 先续做已提交的 `status.pending`, 仍有 owned child / split 未回 stable 则 CAS 提交 `Aborted` + rollback marker → 应用 → 清 marker (提交清理期间保持 Terminating); `finalize` 只摘自己的 finalizer, **外部 finalizer 保留** (仅其持有者可完成删除), 终态删除 = RV-CAS `delete_if_revision` (Conflict 重排队 / NotFound 幂等 / 重加的 finalizer 不被更新版本上删除), 摘除后崩溃下一趟续做终态删除; 面关闭时保持 Terminating 到重新启用 / 操作员处置; **在飞发布上的 tag 过渡先经 abort 提交点回滚** (`transition_needed` / `rollback_transition`: Rolling 记录引用指向另一 tag 或 `Failed` 残留钉住的 rollout → 先回收子对象 / split 回 stable, `RolledBack` 条件, spec 的 tag 不记为 observed, 新 tag 下一趟从干净状态构建; 回归 `transition_tests` 4); r2 面已提交 (24a79ee, 声明 2305/0 无留存日志); 试用面证据见 2026-12-02 条目 | T8.2, T8.3, T8.4 |

**Counts:** 54 TODOs · **53 可收口** (T3.4 abandoned by user
adjudication, Q67 2026-12-02 — 试用口径 `v0.3.0-trial`) · 43 done
(S52 起 T4.4/T4.5/Q64/Q65 网络链 II 收口, Layer 4 TODO 清零, Phase 4
计划 `phase-4-closure.md`) · 4 in-progress (T4.15/T7.2/T7.6
fake/offline 证据已落库、真硬件 closure 未满足; T5.6 剩余 SNI/TLS
passthrough 依赖 T5.5) · 6 not-started (原 7, T3.4 转 abandoned) ·
Layer0=7 · Layer1=3 · Layer2=3 · Layer3=4 · Layer4=15 · Layer5=7 ·
Layer6=3 · Layer7=7 · Layer8=5.

---

## DAG (critical path)

```
T0.1 ─┬─> T0.2 ─┬─> T2.1 ─> T2.2 ─┬─> T1.2 ─┬─> T3.1 ─> T6.1 ─> T6.2
      │         │                 │          ├─> T3.2 ─> T7.1
      ├─> T0.3 ─┤                 │          ├─> T3.3 ─> T3.4 (abandoned, Q67)
      │         └─> T4.1 ─> T4.2 ─┼─> T4.3 ─> T4.4
      ├─> T0.4                      │          └─> T4.5
      ├─> T7.3 <─ T3.1 <─ T1.2      │   (argo-workflows first-class)
      └─> T4.6 (off T4.2: log date dirs + 100MB copytruncate, Q39)
      └─> T6.3 (off T0.3: embedded registry v2 image plane, Q40)
      └─> T4.11 (off T4.1: built-in engine P1, Q48) ─> T4.12 ─> T4.13 ─> T4.14
                                                                  ├─> T4.15 ─> T7.2 ─> T7.6
                                                                  │    (Q60 host-direct → Q61 GPU → Q62 inference)
      T7.1 (done, Q35/Q37) ───────────────────────────────────────┴─> T7.7 (done, Q63)
                                                                       (Agent action sandbox; independent of inference)
      └─> T6.3 ─> T8.1 ─> T8.3 ─> T8.4; T5.4 ─> T8.2 ─> T8.5 (Layer 8 delivery
                plane, T8.3/T8.4 also feed T8.5)
      └─> T0.6 (golden gate,        │
                every TODO must     T1.1 ─┬─> T1.3
                keep it green)      T2.3 <─┘
                                         T5.1 ─> T5.2 ─┐
                                         T5.3 <───────┘─> T5.4 ─┬─> T5.5
                                                                  ├─> T5.6
                                                                  └─> T5.7
```

- **Critical path (platform):** T0.1 → T0.2 → T2.1 → T2.2 → T1.2 → T3.1/T3.2
  → T4.2 → end-to-end cluster (M3).
- **De-risk path (Q5):** T0.1 → T0.3 → T5.1 → T5.2 → T5.4 (M1 spike).
- **T0.6** is a gate, not a node: any TODO merging must keep it green.
- **Next critical path — Phase 3 sandbox + host-native AI (Q59–Q63, active):**
  Q59 keeps the forward compatibility target discovery-published and
  golden-tested without weakening supported-resource semantics or Q10.
  k3as is a multi-tenant Agent sandbox platform deployed **one tenant per
  cluster**, with nodes dedicated to that tenant; Kubernetes Namespaces are
  not tenant security boundaries. **P0 T7.7 (Q63)** extends done **T7.1 +
  T4.14** with Agent action interception and Linux containment; it has no
  dependency on T4.15/T7.2/T7.6. The independent inference track is **P1
  T4.14 (done) → T4.15 (Q60 host-direct) → P2 T7.2 (Q61 whole-GPU scheduling;
  also depends on done T3.2) → P3 T7.6 (Q62 llama.cpp inference; also depends
  on done T3.1)**. Q60 is an ordinary-inference performance profile inside a
  tenant-dedicated cluster, not Agent action containment or a cross-tenant
  boundary; Agent workloads use Q63. The inference slice explicitly selects
  builtin, while containerd remains the global default (Q51). Forward
  execution detail lives in `phase-3-host-ai.md`.
- **Follow-up 2026-12-01b (非 sprint; review-closeout 评审收口; counts 不变 43/4/7; 实现落盘 +
  all-gates r1 PASS = 正确性证据 + 本代码面清洁 10800 s soak r1 PASS 7/7 = 长稳验收证据; 代码未提交;
  **2026-12-01c 起 (下方 review-fix r2 条目) 本条的 all-gates r1 / soak r1 一律降为旧代码面历史证据, 不是当前二进制证据**)**
  — 对
  11-30 再评审修复 III 代码面 (phase-4-closure §17) 与其清洁 r4 soak (§18) 的评审收口 (不新增 Q;
  decisions 仅在 Q20/Q56/Q58/Q59/Q63/Q65 末尾追加 as-built 注记; soak r1 落库时另在 Q33 末尾追加注记 + Q56
  注记加一行指针)。**下方 2026-12-01 清洁 r4
  PASS 7/7 与 11-30 的 1984 测试 all-gates 均为本轮修改前的旧代码面历史证据, 不是本代码面的
  清洁/长稳证据; 本 (r1) 代码面的清洁 10800 s 常速 soak 已跑 —— r1 PASS 7/7 (见本条「清洁 10800 s 常速 soak r1」),
  该 r1 代码面 SK3/RSS 验收关闭 (仅验收, 非 heap 根因修复; 不迁移到 r2 代码面)。**
  **(1) GC (T3.1b/Q20)** — claim 表 (`gc_claims.rs`: 授权删除登记 → 覆盖其 owner 的 Orphan 登记即
  撤销; `seq` 代 + uid-strict owner 身份; claim 随 owner intent 终止, 新 leadership term 清表;
  post-CAS 答 `Revoked` 则本趟失败不 prune) + Orphan 任务进 leadership 持有注册表 (`gc_tasks.rs`,
  `abort_set` 连带中止, 不再 detached)。边界: 意图/claim/任务表进程内内存无崩溃安全; synthetic
  DELETE (`prev: None`) 无法登记意图; OwnerDeleted 逐 owner 事件入队无合并 (规模未实测)。
  **(2) pipeline (T8.3/Q56 + T8.5/Q58)** — tag 翻回: pending promotion 在 spec tag 被翻走后不再
  应用 (`promotion_matches_spec` → `supersede_release` 一次性回收弃置发布); retention fresh GET
  uid/RV 守卫 (同一对象 + owner + 仍终态 + 非当前 tag 引用, 以 fresh RV compare-and-delete, 有界
  3 次); canary 发布身份钉在 `status.rollout` (`identity.rs`), wind-down 从 marker → owned pair →
  spec 恢复 + identity sweep, 无法归属 `Failed/ReleaseIdentityAmbiguous` fail-closed; 提交点
  `status.pending` 先 CAS 后副作用。翻回动态 e2e 已落地 (2026-12-02 trial-closure: delivery DL12 翻回 / DL13 过渡 supersede + `controllers/tests/canary/{flipback,transition}.rs` 动态证据)。
  **(3) apiserver (T1.2/Q59)** — 所有 DELETE 走 CAS (无 RV 时 fresh 读 revision 作 CAS + 丢 CAS 重读
  重判, 有界 3, **不再有无条件删除** —— 下方 11-30 条目「省略/空串仍无条件删除」为当时口径;
  显式 RV 仍严格; `rv=0` 仍 409); `v1.DeleteOptions` body (uid/RV/propagationPolicy/dryRun 与
  query 合并, 畸形 400 先于读写, 冲突 400); deletionTimestamp 服务端拥有 (每条写路由: 加戳 400 /
  清改戳 409 / 终止中加 finalizer 409 / 省略或 null 无意见); Orphan marker 服务端拥有 (植入/剥离
  拒绝, 丢 CAS 回滚, 写后校验); UID/RV 围栏含无 RV PUT; 畸形写 fail closed; 非 DELETE
  `dryRun=All` → 400 Unsupported (原为静默真写), DELETE 真投影零写; SSA create RV 须空。
  **(4) kubelet 探针 (T4.2/T4.8)** — 声明 tri-state (`ProbeHandler::Invalid` 保持 NotReady +
  Warning, 不再静默回退 80) + 有界公平并发 dispatch (`probe_dispatch.rs`) + tracker 按 pod
  incarnation (`ns/name#uid`) 隔离。**(5) 工作区 I/O (T7.7/Q63)** — 隔离线程 + 键隔离
  (quarantine) + 租约 + 两个有界池 (Workspace 按 mount root / Stage) + 超时 → fail-closed 瞬态
  Pending; legacy 非 hardened runner spawn/chdir + 内联 `/proc/self/mounts` 仍在缝外。
  **(6) golden 登记册 (T0.6)** — G60–G63 = `golden:workloads`, G64–G66 = `golden:cronworkflows`;
  计数口径订正: **46 suites / 321 total cases** (2026-12-02 trial-closure: DL12/DL13 入册), golden G id = 84 shard + 5 harness = **89**,
  registry-wide **96** G 前缀 id 仅在计入 agent-exec G1–G7 时成立, 97 为 OK 断言行 (≠ id 数)。
  **证据 (all-gates r1)**: `/tmp/all-gates-review-closeout-r1.log` (rc=0), gate 目录
  `/tmp/init-pro-all-gates.uBfFFd`, 2026-12-01 06:55:35 → 07:19:58 +08, `RESULT: PASS` — gates=11
  rows=33 fails=0 skips=0 (gate 行; gate 11 = manual N/A); workspace **2198/0/0**, clippy -D warnings
  PASS, golden **97/0**, battery **22/22** (registry 7/0/1 = SKIP R7, flannel 10/0 = SKIP F7/F8,
  `SKIP g24 sandbox smoke` 仍为未登记 best-effort; sandbox 38/0, agent-exec 9/0, netpol 13/0,
  inference-fake 11/0 fake scope, soak 仅 45 s 门禁烟测 7/7: 37 轮 ERRS=0, RSS 59/63/63M, fds
  26→26, threads 49→49, observedTag=b31), coverage 门禁 9 PASS (46 suites / 319 cases; 35 covered
  / 2 weak / 6 exempt / 0 uncovered; 35 套件日志核对 = 15 golden shard 对同一份 gate 7 golden 日志并集核对
  + 22 battery − 2 个 `cases = []` 套件, gate / ci / manual / tool 行 (含 golden-conformance gate 行的 G01–G05) 不做日志核对,
  0 skipped suite), parity 32/0; 源码指纹前后
  `c20877203d0357b751f3d80f510281494c400e4011fa8e7b7086437f4dfe7fa7` 一致 (before 06:55:31 /
  after 07:20:13; 仅描述测试窗口内被测代码, 其后的文档编辑不在内; 被测二进制为 gate 2
  `cargo build --locked` 重建产物)。**清洁性**: 独立宿主监控 **49 窗口 `external_heavy_io=none`**
  (无外部编译/重 IO); 跑后宿主 `cni0` / 默认路由不变, iptables 仅 save 时间戳差异。**定性**:
  正确性证据 + 该窗口清洁; **不是** 10800 s 长稳证据 (长稳见本条末 soak r1)。case-level SKIP 不因 gate skips=0 消失:
  g24 sandbox smoke、battery R7、F7/F8。**清洁 10800 s 常速 soak r1 (本代码面, 2026-12-01; 仅证据, 无代码/状态变化)** —
  `scripts/soak-e2e.sh` (`script=da0da2a` = HEAD 未改、无脏改), `SOAK_SECONDS=10800`, 30 s 采样, `SOAK_WATCH=1`,
  pacing `SOAK_ITER_SLEEP=1`, 默认 allocator (`MALLOC_ARENA_MAX` 未设), `SOAK_RSS_BOUND_MB=160`; 同 r4 的完整
  net/mount/PID ns + 双信号复位 (非宿主网络)。日志 `/tmp/soak-review-closeout-clean-10800-r1.log`: 2026-12-01
  07:56:46 → 10:56:46 (+08:00), rc=0, **`PASS soak-e2e (7 checks, 10800s)`**。溯源: 独立二进制
  `/tmp/init-pro-soak-review-closeout-clean-10800-r1` 与 `target/debug/init-pro` sha256 跑前/跑后同为
  `ec9cd211e7b1c18b903cf3890e71c40f12dc07ba5362ea6808b355875efacfac` (= all-gates r1 gate 2 构建产物);
  源码指纹前后 `1351559784cfbb9ba42b2d63d75f645c704d41b6565e9ef19ac4f7decef0d9ae` 一致 —— 与 all-gates 的
  `c2087720…` 不同是因为本指纹取于同批 docs 锁步之后 (指纹含文档文件, 差异仅文档编辑), 被测二进制哈希相同;
  all-gates 的 `c208…` 与 2198/0 / golden 97/0 / battery 22/22 口径原样保留, 两指纹分属不同窗口。结果: SK1
  boot OK (rdb:// + registry /v2/ + servicepipelines CRD); SK2 **8516 轮 (界 5400) ERRS=0**, 568 次 bump →
  **10 个 Build children**, 无同 tag 多 child, last = observed = **b8506**; SK3 RSS **49M 首 / 136M 峰 / 115M 末**
  (359 样本; 界 首+160 = 209M, 峰值在界内); SK4 fds 26 → 28 (界 +32); SK5 threads 52 → 52 (界 +16); SK6
  SIGTERM → exit 0 in 0 s (界 20 s); SK7 重启后 soak-keeper 保留、registry newest-10 标签 + keep b1、
  `observedTag=b8506` == last bump。清洁性: 独立宿主监控 **359 窗口 = 359 `none` / 0 `seen`** (无外部 cargo/
  rustc/sqlite/fio/dd/rsync), 无污染/ABORT; 跑后宿主 cni0/默认路由完全相同, iptables 仅 save 时间戳差异;
  server 2 次 draining 完成、0 ERROR / 0 WARN; 无残留 soak 进程/挂载。**定性**: 本 PASS 关闭**本代码面**的
  清洁 10800 s SK3/RSS **验收阻塞** —— 仅验收证据, **不是** heap 根因修复 (2026-11-28 慢增长机制仍待 heap
  profile), 也不是对未来代码面的保证; §18 r4 / 11-30 的 1984 仍是旧代码面历史证据。**不随本条变化**: 本代码面
  清洁 10800 s soak 已 PASS 7/7 (r1, 上段; 仅验收, 非 heap 根因修复, 非对未来代码面保证);
  GC 内存表无崩溃安全 / synthetic DELETE / OwnerDeleted 规模; legacy I/O 缝外; 无法归属的旧发布
  需操作员处置; canary 翻回动态 e2e 无; 无真实 R7 / 两节点 F7/F8 / acceptance-2node 16 项 manual /
  真 GPU / INF6 (inference-fake 仅 fake scope); user-owned README/CLI-about 前置 Q32 文案漂移不动;
  代码未提交; plan/*.md 与 CHANGELOG/features (changelog / controllers / kubelet) 为同批
  独立编辑锁步 (以各自条目为凭, 与 phase-4-closure §19 docs 锁步条目一致)。**soak r1 证据落库 (同日稍后)
  仅动 index (本条 + 下方 r4 条目指针 + T2.3 行) / decisions Q33 新注记 + Q56 一行指针 / phase-4-closure §19 证据
  + §18 指针**; CHANGELOG / features / e2e README 中的「review-closeout 代码面 soak PENDING」口径已同批锁步改写为 **soak r1 PASS 7/7**
  登记 (CHANGELOG 顶部 review-closeout 条目 + 其下独立 soak r1 条目 / features/changelog 顶部 soak 条 + features/kubelet 卡 / e2e README soak 节; 以各自条目为凭)。全文 phase-4-closure §19 / decisions Q20/Q56/Q58/Q59/Q63/Q65 注记 + Q33 soak r1 注记。
- **Follow-up 2026-12-01c (非 sprint; review-fix r2 = review-closeout 评审修复第二轮; counts 不变 43/4/7; 实现落盘, 代码未提交;
  **all-gates r2 与新清洁 10800 s soak 均 PENDING** —— 上条 r1 all-gates 2198/0/0 / 指纹 `c2087720…` / 二进制 `ec9cd211…` / soak r1 PASS 7/7
  一律降为**旧代码面历史证据**, 不是当前二进制证据; 本条不宣称任何 r2 gate / soak PASS, 证据由父 agent 跑完后补登)** —
  (1) **pipeline finalizer (T8.5/Q58 + T8.3/Q56)**: `roll` 在首个 canary 子对象存在**之前**给 ServicePipeline 加 `init-pro.io/canary-cleanup`
  (`pipeline/finalizer.rs`, `commit::CANARY_FINALIZER`); 带该 finalizer 的 DELETE 变为 `Terminating` 等待而非硬删 (此前删除会带走 split 记录, 让操作员的
  TrafficSplit 指向即将被 GC 级联删掉的 Service)。`canary::cleanup_on_delete` (`canary/teardown.rs`) 以 fresh 对象为决策基: 先续做完 earlier pass 已提交的
  `status.pending`, 仍有 owned child / split 未回 stable 时 CAS 提交 `Aborted` + rollback marker → 应用 → 清 marker, **提交清理期间对象保持
  Terminating**; 最后 `finalize`: 只摘**自己的** finalizer, **外部 finalizer 原样保留** (只有其持有者能完成删除); 终态删除是 RV-CAS
  (`Client::delete_if_revision`, 对摘除 / 重读返回的 revision; Conflict 重排队, NotFound 幂等, 永不无条件删 —— 重加的 finalizer 不会被更新版本上删除);
  摘除后崩溃的下一趟续做终态删除 (不再搁浅)。**面关闭** (`--disable-pipeline`, Q56): 无 worker, 带 finalizer 的被删 pipeline 保持 `Terminating` 直到重新启用平面
  (reconcile 收口) 或操作员手动摘 finalizer (apiserver 完成扫描硬删, canary 子对象走 ownerReference GC, **但无人重置 TrafficSplit 权重** —— 操作员需自行恢复 `stable 100`)。
  回归 (真实 `EmbeddedStorage`): `repair/tests/delete_tests` 7 / `finalize_tests` 4 / `zero_tests` 的 `roll_holds_the_canary_finalizer_before_the_first_child_exists` + `finalizer.rs` 纯函数 2。
  (2) **在飞发布上的 tag 过渡先回滚 (T8.5/Q58, review defect 1; `canary/teardown.rs` `transition_needed` / `rollback_transition`)**: 此前 `converge` 对 `Rolling` 状态
  直接裁决操作员的**新** tag —— 镜像 / `create_build` / `promote` 清掉钉住的 `rollout` 而 canary 子对象停在末次权重, 翻到已构建的 tag 甚至在 50/50 split 下 patch 了 stable Deployment;
  现在 `converge` **最前**判定 (Rolling 且记录引用 `status.rollout.revision` / `lastBuild.image` 指向**另一个** tag, 或非 rolling 状态上残留 `Failed` 发布钉住的 rollout) →
  经与 abort 相同的提交点 + 身份协议 (`identity::resolve_from`) 先回滚 (rollback marker 连同真实 status CAS 到 fresh 对象 → `still_current` → 幂等 `apply_rollback` → 清 marker),
  **spec 的 tag 不记为 observed**, 下一趟从干净状态构建 / 发布新 tag; status: 在飞 → 曾 promote 过则 `Promoted` + 不变 `observedTag`, 首次发布则 `Aborted`, 均带 `RolledBack` 条件;
  非 rolling 残留 → `Failed` 报告保留, 只回收其钉住的 rollout / marker / 子对象 / 权重; `Rolling` 但无记录引用 = 当前 tag 的半启动发布, 由 `roll` 续做。
  回归 `repair/tests/transition_tests` 4。同批补记此前 SSOT 未登记、工作树已含的 `splitReset` marker (review defect 2, `commit::PENDING_SPLIT_RESET`: `roll` 开新 revision 时在先于
  子对象 upsert 的同一 status 写中提交, 应用于 canary Deployment 重镜像之前; `zero_tests` 2)。canary 专属翻回 / 过渡动态 e2e 已落地 (2026-12-02 trial-closure: DL12 翻回 + DL13 过渡; `canary/{flipback,transition}.rs` 6/6; delivery-e2e DL1–DL13)。
  (3) **SSA 子资源身份 (T1.2/Q59, T1.2c)**: `ManagedFieldEntry` 增可选线上字段 `subresource` (缺省/空 = 主资源, 主资源条目不出现该字段); 归属 / 冲突 / prune 按
  `(manager, operation, subresource)` 三元组键控 —— 同一 field manager 在主资源与 `status` 子资源上独立持有 fieldsV1, 互不冲突也互不 prune
  (`api/apply/mod.rs`; 现由 `nodes/status` 的 PATCH apply 路由传 `ApplyOptions::subresource = Some("status")` (`apiserver/node_status.rs`), 主资源 apply (`apiserver/apply.rs`) 恒 `None`,
  `pods/status` 目前只有 PUT、无 apply 路由; 修前 kubelet 同一 manager 名 main→status→main 会替换其主资源条目并 prune 掉 status —— 数据丢失序列)。回归 `api/tests/apply.rs` +3 (11),
  `apiserver/tests/node_status_apply_ownership.rs` 2。
  (4) **文档口径订正 (T0.6)**: golden 全量 OK 断言行 = g24 registry pull best-effort SKIP 时 **97**、实跑通过时 **98** (同一 G24 id, 不是新 case, id 数仍 89);
  gate 9 `--logs` 只核对 battery / golden 行 —— 15 个 golden shard 对同一份 gate 7 golden 日志做并集核对, battery 各对自己的 `e2e-<script>.sh.log`;
  gate / ci / manual / tool 行 (含 golden-conformance gate 行的 G01–G05) **不做日志核对**, `cases = []` 套件不计入 → `35 = 15 + 22 − 2`。
  锁步: decisions Q56/Q58/Q59 (等行替换) / plan/01-api T1.2 / plan/08-delivery T8.3+T8.5 / phase-4-closure §19 / CHANGELOG 顶部条目折叠 r2 注记 /
  golden README + e2e README (r1 CURRENT 口径降为历史) + `scripts/e2e-coverage.sh` 头注释 (仅注释)。
- **Follow-up 2026-11-28 (非 sprint; counts 不变 43/4/7) — Q63 D8 provider 桥 +
  apiserver PATCH 重放 + controllers 权威/锚点 + T8.3 Build 保留 + Agent 状态
  写回 + e2e 加固。** hardened `agent-runner` 唯一经 per-attempt Unix broker
  访问 loopback provider (缺 broker 在 `Config::load` 前 exit 7, 无直连回退;
  operator allowlist 只能被 AgentSpec 收窄; 上游 loopback-only; socket 名保 uid
  尾缀; legacy Agent 不继承 broker env) + sandbox staging 仅 ELF runner 与
  loader/`DT_NEEDED` 闭包 (`.init-pro` `O_NOFOLLOW`/`create_new`/fd `fchmod`,
  root-squash UID, attempt 私有 policy 0444), sandbox-e2e SA9a–SA9h 37/0;
  apiserver 无前置条件 PATCH 在 CAS Conflict 后 GET 重放 (上限 5; 显式 RV/SSA/
  不可重放语义 CAS Conflict 时直接 409、不自动重放; JSON Patch test 对投影 RV,
  非法 RV 400); controllers informer 起点
  `max(max_rev, cluster_rev+1)` + per-owner-kind GC 权威 (`--disable-pipeline`
  不误删 Build/canary, Embedded/RDB 重开回归); T8.3 每 pipeline 保留最新 10 个
  终态 Build + DL11 converged 短路; Agent 状态 `PatchOutcome` 仅 2xx 记
  `Written`、`RunnerMissing` 确认后才 reported。证据: 隔离 all-gates v4
  (`/tmp/all-gates-final-isolated-v4.log`, gate 目录
  `/tmp/init-pro-all-gates.iROhh1`) `RESULT: PASS` — gates=11 rows=33 fails=0
  skips=0 (gate 11 = manual N/A), workspace **1859/0/0**, 22 项 domain battery
  全 PASS, netpol 13/0, agent-exec 9/0, sandbox 37/0, golden 97 条 OK 断言行
  (89 个 distinct G id); 登记册 46 suites / 319 case id = 300 个登记 case id
  有 OK 证据 (battery 211 = 214 − R7/F7/F8 三个 SKIP, + golden shard 84 +
  gate G01–G05 5; 按 case id 计) + 3 SKIP (R7、F7/F8) + 16 acceptance-2node
  manual 未执行。**最终代码 1200 s 高强度 soak** (`SOAK_ITER_SLEEP=0.02`,
  `SOAK_WATCH=1`, 与 v4 同款隔离; `/tmp/soak-final-code-1200.log`) **PASS
  7/7, 1203 s**: 3761 轮 ERRS=0, RSS 67/140/140M (首/峰/末, 界 +160M), fd
  26→26, threads 52→52, 重启存活 (observedTag=b3751); 诊断档, **不是**
  10800 s 常速证据, 10800 s RSS 缺陷**当时**仍 OPEN (当时口径; 其验收阻塞已由
  上方 2026-12-01 清洁 r4 PASS 7/7 在后续代码面关闭——仅验收, 非 heap 根因修复;
  当时登记需 10800 s 复验 + heap profile; 全文 CHANGELOG 同日条目)。
- **Follow-up 2026-12-01 (非 sprint; 清洁 10800 s 常速 soak r4 PASS 7/7; 仅证据,
  无代码/状态变化; counts 不变 43/4/7)** — 对 11-30 再评审修复 III 代码面的
  **清洁**全长常速 soak (此前 r1/r2 主动中止、r3 受污染 FAIL 仅诊断; 历史
  `/tmp/soak10800.log` 清洁跑 6/7 SK3 FAIL 属 2026-11-28 代码面, 记录原样保留):
  `scripts/soak-e2e.sh` (`script=da0da2a` = HEAD 未改), `SOAK_SECONDS=10800
  SOAK_ITER_SLEEP=1 SOAK_WATCH=1`, 默认 allocator, `SOAK_RSS_BOUND_MB=160`,
  30 s 采样; 完整 net/mount/PID ns (`unshare --net --mount --pid --fork
  --mount-proc`, lo + dummy0) + 双信号复位 (`env --default-signal`), 非宿主网络。
  日志 `/tmp/soak-review-fixes-clean-10800-r4.log`: 2026-11-30 23:53:40 →
  2026-12-01 02:53:55 (+08:00), rc=0, **`PASS soak-e2e (7 checks, 10801s)`**。
  溯源: 独立二进制 `/tmp/init-pro-soak-review-fixes-clean-10800-r4` sha256
  `48cbc52390f749172afc2b10654389ab2a8c14cd5f8d4024c68c4fd88dd7e968` 与
  `target/debug/init-pro` 前后相等; 源码指纹前后
  `1d07225b6132ba4e485b39b99db3d370ac318375e6db91cd3eb8bcb1ad5b3bb8` 一致 (仅
  描述测试窗口内的被测代码; 与 phase-4-closure §17 all-gates 的 `57a3462e…`
  分属不同窗口, 不做等同声明)。结果: SK1 boot OK (docker 不可达 = archive 构建);
  **SK2 8606 轮 (界 5400) ERRS=0**, 574 次 bump → **10 个 Build children、无同 tag
  多 child**, last = observed = b8596; **SK3 RSS 50M 首 / 136M 峰 / 102M 末** (359
  样本; 界 首+160 = 210M, 峰值在界内); SK4 fds 26 → 28 (界 +32); SK5 threads
  50 → 50 (界 +16); SK6 SIGTERM → exit 0 in 1 s (界 20 s; r3 的 drain 超时未复现);
  SK7 重启后 soak-keeper 保留、registry newest-10 标签 + keep b1、
  `observedTag=b8596` == last bump。清洁性: 独立宿主监控 360 窗口**零** cargo/
  rustc/sqlite/libsql/fio/dd/rsync 命中, 无污染/ABORT, 无持续 CPU/IO 压力;
  跑后宿主 cni0/默认路由/iptables 不变, 无残留 soak 进程/挂载, 既有 node04
  未触碰。**定性**: 本 PASS 关闭「清洁 10800 s SK3/RSS **验收阻塞**」—— 仅对
  **本测试代码面**; **不是** heap 根因修复 (机制仍待 heap profile), 也不是对
  未来代码面的保证; 历史 6/7 与 r3 FAIL 记录原样保留。**不随本条变化**: 无真实
  R7 / 两节点 F7/F8 / acceptance-2node 16 项 manual / 真 GPU / INF6 / canary
  翻回动态证据 (fake inference 仅 fake scope); GC orphan 意图进程内、无崩溃安全,
  synthetic Delete `prev: None` 无法登记意图; 代码未提交。下方 11-30 条目的
  「清洁 soak 未跑 / RSS OPEN」与 11-29b / 11-29 条目的「当前树 / 终版 / 未修」
  措辞均属**各自代码面当时口径**; RSS/清洁 soak 口径: 本条是 11-30 再评审代码面
  (§17) 的验收证据; **2026-12-01b review-closeout 代码面**的清洁 10800 s soak 已另有 **r1 PASS 7/7**
  (2026-12-01 07:56:46 → 10:56:46 +08, 见该条; 当时口径为「PENDING (未跑)」), 本条对其只是旧代码面历史证据
  —— 清洁 soak 口径以 2026-12-01b 条为最新。全文:
  phase-4-closure §18 / plan/01-api T1.2 / plan/08 T8.3 / decisions Q33 注记。
- **Follow-up 2026-11-30 (非 sprint; 再评审修复 III; counts 不变 43/4/7; 实现落盘 +
  终版 all-gates PASS = 正确性证据; 代码未提交, 非清洁性能/长稳证据)** — 对 11-29
  两批的再评审修复 (不新增 Q; decisions 仅 Q20/Q56/Q59/Q63 末尾追加 as-built 注记):
  **(1) Agent 无重叠租约 (T7.7)** — 旧 `killers` 槽按 key 存放且 DELETED/unbind 直接
  remove, 旧 attempt 延迟的 `SlotGuard::drop` 会删掉同键**新** attempt 的槽 → 重复
  进程; 同 uid unbind→rebind 与 delete+re-create 可重叠。修复 `agents_slot.rs`: 槽 =
  (uid, `AttemptToken`), 租约由 `SlotGuard` 持有贯穿 `run_attempt` (含 teardown:
  进程组 kill / broker revoke / 目录清理) 与终态写; cancel (`cancel_slot`) 只**信号**
  活动 attempt、从不摘槽; `acquire` 结构性拒绝占用键 → 同实例/新实例的替换 attempt
  都不起进程、不写状态直到旧租约释放。pre-spawn cancel (`attempt_alive`) → 零 Running
  写、零 runner/broker/engine; hardened 路径同。sender-gone: `wait_verdict` 在
  `changed()` 永久 Err 后不再轮询该分支, 停驻于 stream + deadline (修 busy-spin,
  语义不变)。broker 有界生命周期 (`agent_broker_server.rs`): `Semaphore(8)` 并发 +
  8 排队 (超出立即 `broker busy`, 排队最多 5 s); `revoke`/`Drop` 中止 accept 与全部
  in-flight/排队连接并在有界等待内确认终止。
  **(2) pipeline 三项 (T8.3)** — fresh 删除基线 (`same_deletion_basis`, 不同则零
  删除) / 非 converged 未知 Build phase fail-closed 为一次 `Failed/InvalidBuildPhase`
  (11-29 残留 b 闭环) / `BuildFailed` 报告门控 phase+lastBuild+Ready 条件。
  **(3) GC (T3.1b/Q20)** — sweep 删除 = 对本趟 LIST RV 的 compare-and-delete
  (`delete_if_revision`; 无 RV 保留, 永不盲删, per-dependent 隔离); Orphan 意图前移到
  informer 同步 **pre-apply** hook (`run_with_pre_apply`), 两阶段 `Pending` (owner 仍在
  缓存, 豁免 `prune_stale`) → post-apply `Applied`; uid-strict 匹配。**显式 OPEN 边界**:
  意图表进程内内存、**无崩溃安全** (owner DELETE 与最后一个 dependent patch 之间崩溃
  会丢意图); relist 才发现的删除 (synthetic DELETE, `prev: None`) 无 owner 对象,
  **永远无法登记意图** (v1 无 uid tombstone)。
  **(4) apiserver (T1.2)** — Node `/status` PATCH 与通用 `item::do_patch` 同一
  `replay_patch` 状态机 (无 RV 前置条件 → fresh 重读重放 ≤5; 显式 RV → 单次; json-patch
  `test` 对投影 `mod_revision`; 非法 RV → 400 先于任何读写; 仅写回 `.status`), 真实
  status 路由回归 `tests/node_status_patch_conflict.rs` (真实 axum handler + 故障注入
  backend)。DELETE `?resourceVersion=` 严格解析: 非法值 → **400 Invalid 且先于任何
  读写** (原 `.ok()` 吞掉 = 静默无条件删除); 省略/空串仍无条件删除 (当时口径; 2026-12-01b review-closeout 轮起 fresh-read CAS, 见上方条目); `rv=0` 维持既有
  409 契约; `tests/delete_rv_precondition.rs`。**11-29 残留 a 闭环** (Q59 注记)。
  **(5) G61 (T0.6/T3.1b)** — latch 之外补全读纪律: 每次观测读取严格 (curl/HTTP/JSON
  失败打印 `READ-FAIL`, 绝不退化为空列表 = 「无 pods」), 窗口内任一读失败 (latch 前或
  后) → inconclusive FAIL, 删除前再做一次终检 (ord0 Running False ∧ 无 ordinal 1);
  PASS = POST 201 ∧ ord0 ∧ latch ∧ 无 breach ∧ 无 read-fail ∧ 终检全成立; 门/预算/case id
  不变。终版 golden **97/0**, `OK G61 orderedready: ordinal 1 withheld across the 20s
  never-ready window + the final pre-delete read`。
  **终版证据 (本轮代码面)**: `/tmp/all-gates-review-fixes-final-20261130.log` (gate 目录
  `/tmp/init-pro-all-gates.SYUHyp`, 22:52:55 → 23:16:20 rc=0) `RESULT: PASS` — gates=11
  rows=33 fails=0 skips=0 (gate 行; gate 11 = manual N/A); workspace **1984/0/0**, clippy
  -D warnings 0, golden 97/0, battery 22/22 (registry 7/0/1 = R7 SKIP, delivery DL1–DL11,
  sandbox **38/0**, agent-exec **9/0**, netpol **13/0**, inference-fake **11/0** (fake
  scope), flannel 10/0 = SKIP F7/F8), coverage 46 suites / 319 cases (35 covered / 2 weak /
  6 exempt / 0 uncovered), parity 32/0; 源码指纹前后
  `57a3462e15261203f7f40e1e859d80485710ceccca7681a5e89f86f2cc6ce3d4` 一致 (仅描述测试
  窗口内被测代码; 其后的文档编辑不在内)。**非清洁窗口**: 独立宿主监控 47 窗口中 1 个
  (22:58:26) 记到外部 cargo/rustc (`/tmp/oc-acc-wt`), 其余 46 窗口无外部编译器; 外部
  sqlite 条目全程存在 → **正确性证据, 不是清洁性能声明**; soak 仅 45 s 门禁烟测
  (7/7: 37 轮 ERRS=0, RSS 67/71/71M, fds 26→26, threads 51→51)。case-level SKIP 不因
  gate skips=0 消失: g24 sandbox smoke、battery R7、F7/F8。**不随本条变化 (当时口径)**:
  10800 s 清洁 soak 本轮**未跑**, 历史 SK3 RSS 当时仍 OPEN (**已于 2026-12-01 清洁
  r4 PASS 7/7 在本代码面关闭验收阻塞, 见上方条目**); 无真实 R7 / 两节点 F7/F8 /
  acceptance-2node / 真 GPU / INF6 / canary 翻回动态证据; inference fake 仅 fake
  scope; GC 意图无崩溃安全 (见上); 代码未提交。下方 11-29b / 11-29 条目的「当前树 /
  终版 / 未修」措辞均属**各自代码面**; 正确性口径以本条终版 all-gates 为准,
  RSS/清洁 soak 口径以 2026-12-01b review-closeout 条 (本代码面 soak r1 PASS 7/7) 为最新; 2026-12-01 清洁 r4 条为旧代码面历史。全文 CHANGELOG 同日「再评审修复 III」条目。
- **Follow-up 2026-11-29b (非 sprint; review blockers R1 + G61; counts 不变 43/4/7;
  实现落盘 + 终版 all-gates 复跑 PASS (正确性证据); 代码未提交, 非清洁长稳证据)** —
  **R1** (T8.3, 本批评审新发现的 retention 缺陷): sweep 后 promote/hold 仍从 sweep 前的列表选
  当前 tag 的 Build, 翻回跌出 newest-10 的旧 tag 时 `Succeeded` 被提升为悬空
  `lastBuild`、`Failed` 下一趟误重建 → `pipeline/mod.rs` 非 converged 时把同一个
  `latest_build_for_tag` 结果作为 `protected` 传给 `retention::sweep`, stale 前缀
  豁免; 界 retain+1=11 (有界); Failed 同 tag 持续保护、换 tag 释放; Succeeded
  promote 后下一趟恢复 newest-10 (非永久); active/owner/64/错误语义与
  `history_key` 不变; canary 共用保护计算但无新增 canary 实跑 (终版复跑亦无 canary
  专属翻回动态证据)。新测试代码 `retention/tests/plan_tests.rs` (内/外/中部、身份、
  Failed 持续; 修正 15/16 计数) + `flip_tests.rs` (214 行, 真实 EmbeddedStorage +
  reconcile 翻回两例): 定向跑 `/tmp/r1-retention-tests-20261129.log` 17/17, 但早于
  一处 unused 变量的一行 clippy 修复 → **R1 轮代码面验证 = 其终版 all-gates 的
  controllers 227/0 (含全部 17 个 retention 测试)**。**G61** (T0.6/T3.1b):
  `workloads.sh` 新增 `WL61_NEVER_READY` latch, PASS 需曾观测
  `g61-sts-0 Running False ` (Pending 空通过为既存条件, 本次闭环); POST/status
  GET/DELETE `--max-time 10`, POST `|| true`; 20 s 窗口与 breach 断言不放宽;
  `git diff --check` + `bash -n` 过, 终版 golden **97/0, G61 OK (latch 已武装)**。
  **终版证据 (R1/G61 轮代码面, 2026-11-30 再评审轮之前的「当前树」)**: `/tmp/all-gates-r1-g61-final-20261129.log` (gate 目录
  `/tmp/init-pro-all-gates.tIwMiG`, 19:18:53 → 19:42:58 rc=0) `RESULT: PASS` —
  gates=11 rows=33 fails=0 skips=0 (gate 行; 此前同日首轮全门禁仅 clippy FAIL,
  不计 PASS); workspace **1878/0/0**, clippy -D warnings PASS, golden 97/0,
  battery 22/22, sandbox 38/0, delivery DL1–DL11 PASS, coverage 46 suites /
  319 case id (35 covered / 2 weak-only / 6 exempt / 0 uncovered), parity 32/0;
  源码指纹前后 `6aa838f734211b76daf5671d9246aa1d15c0284c10a7c56bbf48246eb54349cd`
  一致 (仅描述测试窗口内的树; 其后的文档锁步编辑不在指纹声明内)。宿主
  `/root/opencoder` 外部 cargo/rustc 在窗口大部分时间存在 → **正确性**证据,
  **不是**清洁性能/长稳证据; soak 仅 45 s 门禁烟测 (7 项 PASS, RSS 58/62/62M,
  32 轮 ERRS=0)。case-level SKIP 不因 gate skips=0 而消失: g24 sandbox smoke
  (registry 不可达)、battery R7 (containerd pull 关闭; registry 7/0/1)、F7/F8
  (无远端节点; flannel 10/0); 独立 R7 8/0/0 仍是 R1/G61 **修改前**历史证据,
  该代码面无真实 R7、无真两节点 F7/F8/acceptance-2node、无真 GPU/INF6 (fake
  inference 仅 fake scope)。**既存残留单独登记 (本轮未修; 两项均已在 2026-11-30
  再评审轮闭环, 见上条)**: plan/01-api 通用
  `item::do_patch` 重放不覆盖 `node_status.rs` 单次 CAS 专用路由 (终版 all-gates
  不构成该专用路由冲突重放的证明); plan/08 非 converged 遇未知 Build phase 仍被
  active mirror 阻塞 (DL11 只修 converged)。下一条的 v6/R7/r3 为本轮**修改前**
  代码面。RSS OPEN / 清洁 10800 s 未取得 / r3 污染诊断等边界不变 (当时口径; RSS
  验收阻塞见 2026-12-01 条)。全文 CHANGELOG
  同日「review blockers R1 + G61」条目; 代码未提交。
- **Follow-up 2026-11-29 (非 sprint post-review as-built; counts 不变 43/4/7) —
  Q63 hardened readiness 按 record 路由 + session id 校验 + broker 半配置告警 +
  Q56 history_key 兜底 + 夹具加固。** `agents.rs` run-loop 门改为 legacy runner
  **或** `hardened_stack_ready`, `RunnerMissing` 快捷路径按 record 判定
  (`hardened_branch_owns`: 非空 `spec.sandbox` (malformed 亦算) 或 mandating
  节点) —— 无 runner 的 `spec.sandbox` Agent `Pending/SandboxUnavailable`、
  mandating 节点的 legacy Agent `Pending/SandboxRequired`、malformed sandbox
  `SandboxSpecInvalid`、普通 legacy 不变; `session_id_from_stderr` 仅接受
  `[A-Za-z0-9_.-]{1,64}`, 非法即无 session id; `INIT_PRO_AGENT_BROKER_*` 部分
  配置仍 fail-closed 但 warn 一次、只列缺失变量名不记值; sandbox-e2e harness
  定向 `env -u` 清理整族 `INIT_PRO_AGENT_*` + 新节点 a7 承载 SA6 premise +
  SA5/SA9e canary 扩到 Agent status/server.log (**38/0**, 登记 case id 不变);
  `plan::history_key` 四元组 (creationTimestamp → 数值 RV → name → 原始 RV
  字符串兜底), promote/retention 共用; `nfs_mount.rs` 仅测试夹具原子
  `create_dir` + preexisting candidate 跳过; golden G23/G30 收尾有界 SIGKILL +
  wait, 断言/超时不放宽。证据 (2026-11-28 批修复后代码面 —— 相对上方 R1/G61 轮
  仍是修改前代码面; 上一条的 v4 与 1200 s soak 是修复前代码面): 隔离 all-gates **v6**
  (`/tmp/all-gates-post-review-final-v6.log`, gate 目录
  `/tmp/init-pro-all-gates.wIEcQ4/`, 07:49:48 → 08:12:29 rc=0/r7rc=0)
  `RESULT: PASS` — gates=11 rows=33 fails=0 skips=0, workspace **1872/0/0**,
  golden 97 条 OK 断言行, sandbox 38/0, coverage 46 suites / 319 case id
  (35 covered / 2 weak-only / 6 exempt / 0 uncovered); 源码指纹前后
  `eeb5636e…` 一致; 宿主监控 08:09:50 一个窗口有外部 `cargo check` → 非全程
  清洁长稳证明; case-level SKIP 不变 (g24 best-effort、battery R7、F7/F8)。
  **独立 R7** (`/tmp/registry-e2e-r7-final.log`) 8/0/0, 真实
  `crictl pull 127.0.0.1:59555/e2e/demo:v3` 走系统 containerd socket (单次;
  battery 内 R7 仍 SKIP)。**10800 s 常速 soak r3**
  (`/tmp/soak-post-review-10800-r3.log`, 10:05:43 → 13:06:45, rc=1, 10861 s)
  跑满但**受污染且整体 FAIL, 仅诊断**: 外部编译贯穿 (327 窗口 139 有
  cargo/rustc, 结束 load 84.50/117.74/167.02), SK2 FAIL 6369 轮/ERRS=208
  (000 与级联 404, 不在污染下归因), SK3 PASS 49/113/88M 但不关闭 RSS,
  SK6 FAIL exit=-1 after 21 s (首实例 13:06:04 SIGTERM 未见 drain 完成),
  SK7 PASS (observedTag=b6361); r1/r2 主动中止仅诊断; 历史清洁
  `/tmp/soak10800.log` 仍 6/7 SK3 FAIL (53/217/200M) —— **RSS 缺陷 OPEN,
  清洁 10800 s 验收仍阻塞** (当时口径; 2026-12-01 清洁 r4 已在再评审修复 III
  代码面关闭该验收阻塞, 见上方条目)。全文 CHANGELOG 同日条目。
- **语义补齐迭代 (S38–S48, 规划落库 2026-11-15):** T4.7 env/envFrom (S38) → T4.8 探针补全 (S39) → T4.9 资源限制+QoS (S40) 并行 T5.5 slice ingress_listen (S41)；T4.3 Scope C ClusterIP+L4 数据面 (S42, Q44) → T6.2a 内嵌 Cluster DNS (S43, Q45)；T6.2b local-path (S44, Q46) → T4.10 hostPath/PVC 卷消费 (S45)；T1.3a TLS+静态 token (S46, Q47) → T1.3b RBAC (S47, 经批准顺延 S49)；S48 审计收口 (差距清单 C 类零无主项 + backlog 归档, 顺延 S49)——S48 实际按 phase-3 计划执行 **T7.7 Stage A+B** (Q63, P0 先行; 状态记录同 S47 型, 见 T7.7 行 + counts)。**S49 (2026-11-21)**: T7.7 D7 收口(agent-runner 进程内分发缝 + --agent-require-sandbox 强制硬化 + Q63 逐条款复核) + S48 审计承接(C 类零无主项、backlog 归档 phase-4 §6、metrics-server 按 Q59 显式弃置) + Q47 定稿 LOCKED(rustls 直依赖); T1.3a 按风险裁决顺延 S50——Phase 4 闭环计划落库 `phase-4-closure.md`。**S50 (2026-11-21)**: 认证链 I 收口 **T1.3 done**——T1.3a (rcgen 自签 CA/serving cert + `--tls-san` opt-in TLS + kubeadm CSV `--token-file` 静态 token authn + kubectl kubeconfig(server/CA/token 三字段) + https 单 rustls 栈) + T1.3b (RBAC supported-subset: 四 wire 类型 + 授权中间件 + cluster-admin/system:node bootstrap + auth-armed discovery 条件注册 G02/G03 字节 pin 保活) + P3 节点侧 token 透传 (kubelet `--token` → HttpJson/Agent 循环/flanneld kubeconfig 注入/keeper)。**S51 (2026-11-22)**: T4.3 Scope C 自 S42 顺延至 S51 实际交付 (Q44 LOCKED; ClusterIP 分配面 + Router VIP 承载面 + flannel host-gw F6-F9 证据; `router/servicelb.rs` 死文件更正——从未接入 lib.rs, L4 实际由 NodePort 面承载), counts 41/4/9。**S52 (2026-11-22)**: 网络链 II 收口 **T4.4+T4.5 done** (Q64/Q65 LOCKED 定稿即交付; netpol 上游 1:1 类型 + agent 侧 in-tree iptables 执行面, golden G31 字节锁步变更; agent-dialed 反向中继隧道直连优先回退, Q31 单请求语义不重开; 顺带 D0 Service 写路径校验 Q44 后续 + S51 审查债 drain 顺序更正), counts 43/4/7——T5.7 的 TODO 依赖全满足, 仅余 T5.5 线排程序。**S53 (2026-11-25)**: 评审修复批 I (Q64/Q65 面加固, P1-①②⑤⑥)——do_patch 补跑 api::validate::admit 封四写路径 (create/put/patch/apply) 准入缺口 (SCTP merge-patch→422, netpol-e2e NP1 增 PATCH 门) + netpol 编译器未知 protocol fail-closed skip + 隧道 PendingGuard 取消清理 + iptables exec 5s/keeper drain 10s 有界 + phase-4-closure §2/§6 对账; counts 43/4/7 不变 (纯加固批, tests 1491/0, golden 75/0+6 行环境 SKIP——在役 node04 租户 agent 占用 cni0 与 INIT-PRO-NPOL-* 命名空间, netpol-e2e 领域电池留干净宿主补跑); P1-③ park 身份绑定 + P1-④ nodePort:0 **主体批同日落地**（41435ea Q65 决策修订先行 → f63be2e: register ack 轮换 parkToken + next/responses 锁内原子验证 401 fail-closed, +14 测试; 5cade90: nodePort:0=unspecified k8s 对齐, Q44 补记, +4 测试; tests 1509/0）; 批次 3 P2 寄存器为唯一遗留, ①③ 过门后聚焦外部审计（隧道中继面 + netpol 准入面）可排期。**S54 (2026-11-25)**: anyhome 实体下线 (Q66)——用户指令「集群内部存储用内置 rdb + 完全下线 anyhome, 用 link_repos 下的 nfs 做内置存储能力」; 工作区 NFS 平面换底 nfsserve 直连 + 内嵌 DirFs (mirrorfs 移植, `anyhome_vfs`/`anyhome_dirfs`/`anyhome` 三文件), any-home/libsql pin 删除 (7→6, 嵌套 pin/also_link/词法恒等教义退役), 用户面契约 100% 保留 (flags/annotations/volume 名/盘上布局/keeper/Q43 注入链零改动, anyhome-e2e 7/0 + agent-exec-e2e 9/0 原样复跑, tests 1511/0), NOTICE + LICENSES/BSD-3-Clause.txt 归属落档; T7.4/T7.5 保持 done (counts 43/4/7 不变)。每 sprint DoD 由 scripts/all-gates.sh 一键承载 (fmt/build/test 计数/clippy/golden/领域 e2e/parity 快照；SSOT lock-step 为人工行)。
- **Sprint 38b — T4.11 内置容器引擎 P1: kiri clone3/namespace 内核移植 + 单线程 engine + 帧协议 (Q48).**
  4 个新 crate: `nsrun` (唯一 unsafe island；clone3 六 namespace + CLONE_INTO_CGROUP、child 挂载/pivot_root/cap-bounding/no_new_privs/setuid、parent start gate + waitpid、`128+WTERMSIG` + 126/127/255)、`engine-proto` (u32 LE len|kind|payload 帧 + ContainerSpec)、`engine` (`engine-run` 单发 + `engine serve` 单线程 accept loop)、`engine-client` (tokio 事件泵)。`init-pro engine`/`engine-run` pre-clap 派发 + multicall 别名；`--container-engine` 仅接受+告警 (P2/T4.12 接线)。两处根因修复: ① `pivot_root(".", ".")` EBUSY → 先绝对路径 bind 再 chdir；② ro bind 的 `<proc-fd>` remount EINVAL → `mount_setattr(2)` (AT_EMPTY_PATH|AT_RECURSIVE, RDONLY|NOSUID|NODEV|NOEXEC)，并把 mount_setattr 支持纳入 preflight。门禁: `scripts/unsafe-audit.sh` + `scripts/engine-singlethread-check.sh` + `scripts/engine-selftest.sh` E1–E8 (22 断言) + `scripts/builtin-runtime-e2e.sh` B1–B7。S38c 收尾复跑: engine 栈 tests 41/0 (nsrun 22 / engine 12 / engine-proto 5 / engine-client 2)，workspace 1050/0。来源 kiri @ 7846fe0 Apache-2.0，`guest/kernel` GPL 不触碰；`NOTICE` + `LICENSES/Apache-2.0.txt` 落档。
- **Sprint 36 — workflow 抽取独立仓库 arust-workflow (link_repos 第 8 pin, Q42) + router 热重载真 bug 修复.**
  `github.com/MoSunDay/arust-workflow` @ `687ed325`（Q38 bootstrap 收编, 与 openrusty/rdb 同型）: 双 crate —— `workflow-model`
  (argoproj.io/v1alpha1 全字段类型, 自 k3as `crates/api/src/argoproj/` 17 模块原样平移, 30 fidelity 单测) + `workflow-engine`
  (plan/dag/phase/status/pod/agent/cron_expr + Workflow/CronWorkflow reconciler, 纯函数 + `Kube` trait 接缝, 49 单测; forbid(unsafe),
  clippy -D warnings 干净)。k3as 侧: `crates/api/src/argoproj.rs` 收敛为单文件 re-export shim（`register()`/GROUP/VERSION 保留,
  fidelity fixtures 不变）; `controllers/workflow_bridge.rs`（NEW）以 `EngineClient` 实现 `Kube`（HTTP Client + 双向错误映射 +
  workspace/time 契约漂移测试）, `workflow.rs`/`cronworkflow.rs` 变薄适配器, runner/informer 接线不动。同 sprint 修复:
  ① router `plugins_noop()` 指向不存在目录 —— openrusty reload `discover` 对缺失目录返回硬 Io 错误（仅 bootstrap 容忍）,
  导致全新主机上每次 Ingress 热重编译失败（`ingress_gateway` 2 用例红, 父提交即红）; 改为按需 `create_dir_all` 该专用空目录。
  ② a9a61db 遗留编译破损接线: `ServiceView.ingress_ip`（`status.loadBalancer.ingress[0].ip`, 空串过滤）+ `disable_servicelb`
  → `ManagerConfig`。③ link_repos.lock: any-home 上游历史重写旧 pin 不可达 → 重钉可达 main tip `42b8d8e`（rdb 先例）。
  Tests: workspace **984 passed / 0 failed**; clippy 0; golden 73/73。

- **Sprint 29 — 21 类 served 资源全量 e2e 真实回归 + 2 个真 bug 根因修复 (T0.6 扩容; DRAIN_KINDS/Q20, T3.1b OrderedReady).**
  golden 39 → **73 checks**(评审后 72→73): G32-G46 资源面全类 CRUD/CAS/patch/generateName(含 ControllerRevision 直连 CRUD)+ watch ADDED/DELETED/replay + SSA 组代表(含首个 cluster-scoped
  IngressClass wire 路径); G50-G55 负面面(eviction 404 / deletecollection 405 / labelSelector 无过滤 / Q21 https 拒绝 / Q33 sqlite:// Unsupported /
  重复 binding 409); G60-G66 真实工作负载(STS 真沙箱+序号 PVC、DS 每节点+删 Node 跟随、CronWorkflow 真 tick 子 Workflow Succeeded); G70-G72 钉住
  Ingress host 路由监听未服务(T5.6 剩余范围的可执行证据, 空后端 503 门); G80-G82 ns 终删级联真集群证明(2 Running pod → 0 容器, crictl 交叉验证)。
  修复①: `namespace.rs` DRAIN_KINDS 12→18 — events/workflows/cronworkflows/agents/luarouters/ingresses 曾在 ns 终删后泄漏为孤儿(gc.rs 红→绿回归)。
  修复②: `statefulset.rs` OrderedReady 真门控 — 新建 pod 曾 prev_ready=true 一次 reconcile 建满序号; 新 `pod_gate_ready` 严格门(Ready 条件在且 True),
  `pod_is_ready` 计数语义不变; G61 真实栈抓到活证, tests/statefulset.rs 新文件含 red-checked 回归。文档漂移修正: DaemonSet "schema-only" 注释、
  G31 注释(ST 只证 nodePort 平面)。Tests: 940 → 945; golden ×3 72/0(1× 4×nice-19 压负载)。
  评审后加固: G26c 断言 `bc==3` → 数值安全 `bc>=3`(压负载下 liveness 可多一次合法重启, 实测 ≥2 红/~6 次 ≈30% 基率——
  精确匹配的时敏断言进了合并门禁, 升级为 P2 门禁完整性项, 以放宽到持久语义"计数跨重启递增且 /data 存活"根修, 非重跑);
  resources.sh 增 ControllerRevision 直连 REST CRUD **G46**(A1 行 + A2 watch 行, 封掉最后一个仅由 STS 控制器间接写入、
  无直连 wire CRUD 的 served kind); golden ×5 73/0 全绿(72→73, 新增 G46 复合检查; 唯一 SKIP 为既有无 registry 的 g24)。
- **Sprint 28 — supervisor 关停顺序根因修复: CRI 清零前不停 containerd (T4.1 后续项 closed, Q24-Q26 域).**
  kubelet shutdown 新增 `sync::drain_sandboxes`(15s 预算逐 sweep: 容器 task 先 stop/rm、再 stopp/rmp, 瞬态拒绝重试);
  supervisor 改用独立 Shutdown token, cli drain 顺序 kubelet join → `wait_sandboxes_gone`(5s) → 停 containerd;
  golden harness `purge_run_shims` 退化为 `assert_no_run_shims` 断言。压负载 3× golden 39/0 全绿、零 shim 残留、
  无 purge 兜底; 微 e2e 实测 `teardown done → CRI drained(13ms) → containerd drained` 后 shims=0 mounts=0。
  Tests: 935 → 940 (NEW tests/sync_drain.rs 5 例)。
- **Sprint 27 — anyhome 一级公民 + workspace 自动挂载 (T7.4 done, Q36).**
  `link_repos/any-home`(nfsserve 单端口 NFS/MOUNT/portmap 复用)作为 path-dep 内嵌, `server` 默认自启(`--disable-anyhome`/`--anyhome-addr`,
  env `INIT_PRO_ANYHOME_ADDR`/`INIT_PRO_DISABLE_ANYHOME`); workspace 路径 SSOT 收敛到 `common::workspace`(`MOUNT_TARGET=/workspace`,
  `/agent/{id}`、`/workflow/{id}`, D1 约束: 不得依赖 `agent`——libsql 双份符号冲突);
  Workflow step Pod 自动注入 `/workspace`→`/workflow/<name>` NFS 卷(用户显式声明优先), Agent 子对象带 `init-pro.io/workspace`
  契约 annotation; kubelet 新增 `nfs` 卷类型(mount.nfs vers=3 单端口, umount-before-rm)。e2e `scripts/anyhome-e2e.sh` A1/P2/K1
  全绿(P2 证实子路径挂载可用, A2 无需上游协同); Agent 实际执行仍留 Phase B (Q35 不变)。
- **Sprint 26 — 原生 Agent: init-pro.io/v1 一级资源 + 调度器同循环绑定 + Workflow template.agent + opencoder 库收编 (T7.1 Phase A done, Q35).**
  `Agent`(Namespaced/`agents`/shortName `ag`) spec 携带与 Pod 对齐的调度字段(nodeName/nodeSelector/tolerations/affinity/schedulerName/resources, camelCase)
  + opencoder 载荷(agent/prompt/model/provider, 无凭证——密钥只在 opencoder 内经 env 解析)。scheduler 以同一 filter/score/CAS 循环绑定
  (`is_agent_pending` + `bind_agent`/`mark_agent_unschedulable` 写 spec.nodeName + Scheduled 条件, write-if-changed 不变; agents Phase A 不占节点容量);
  Workflow `template.agent` 直接创建 Agent 子对象(Workflow ownerReference, GC 级联), 不再物化 Pod。opencoder 四 crate(core/llm/store/session)
  以 `link_repos/opencoder` path-dep 收编(store 牵 libsql 捆绑 C 构建——接受, 同 rdb 先例), `crates/agent` 为纯 seam(AgentSpec→`opencoder_core::Config`)。
  kubectl 白名单扩 agent→init-pro.io/v1。golden G04 fixture 再生成(仅增 agents 项), conformance 39/39; tests 852→882。
- **Sprint 25 — link_repos wave: Router 换底 openrusty + datastore 换底 rdb/RocksDB + CNI 换底 flannel-rust (T2.3 重写 done, T4.3 Scope A → in-progress, T5.1–T5.4 重写 done, Q32/Q33/Q34).**
  三个上游 Rust 仓库以 path dependency 收编（`link_repos/{openrusty,rdb,flannel-rust}`
  symlink, git-ignore; 根 `Cargo.toml` `exclude = ["link_repos"]`）。wave 0 上游改造:
  openrusty 增加 lib target（openrusty-core/openrusty-server 可作为库）+
  `state::from_config` + `reload::apply_config` + `RouteConfig.host`（上游 203 tests）;
  rdb 增加 `store` feature gate（981 tests）; flanneld `Options` 增加
  `install_signal_handlers`（init-pro 置 false, SIGTERM 经自身 infra::Shutdown
  的 CancellationToken 桥接, 350 tests）。
  **Wave A (Q32) Router 重写:** mlua/Lua 数据面整体删除（resty.* shim、ngx.*、
  cosocket、coroutine phase pipeline、`scripts/router-coroutine-selftest.sh`）,
  `crates/router` 内嵌 openrusty h2c gateway; `networking.k8s.io/v1` Ingress
  成为一级 ingress 资源（`crates/api`: Ingress/IngressClass 模型 + schema-registry
  + discovery 注册）; `crates/apiserver/src/node_status.rs` 新增
  `PUT/PATCH /api/v1/nodes/{name}/status` 子资源（flannel F2 依赖）; 空Endpoints
  503 门（ST5）与 NodePort ServiceLB 面（Q28）平移到 openrusty 面;
  `nodeport.rs` `NodePortConfig.ingress_listen: Option<SocketAddr>`（默认 None,
  CLI flag 未接线 = 记账债务）。
  **Wave B (Q33) datastore 换底:** 新 `crates/storage/src/rdb_backend/`
  （mod/keys/watch）— `RdbStorage` 跑在 rdb crate（RocksDB）`store` feature 上,
  key 布局 `meta/revision`、`meta/compact`、`obj/<key>`、`log/<rev 大端>`,
  WriteBatch + fsync 写路径, etcd revision/CAS/watch 历史回放/compaction 语义
  复刻自原 sqlite 写路径; `RdbStorage::open(&Path)` 为 async。DSN 变为
  `rdb://<path>`, `sqlite://` 返回 Unsupported（破坏性 DSN 变更）;
  删除 `crates/storage/src/sqlite/` + `tests/sqlite_storage.rs`, libsql 与 mlua
  从根/storage Cargo.toml 移除; 新 `tests/rdb_storage.rs`（26 contract + 4
  durability + 双开）; `cli::runtime` 按 `Dsn::Rdb` 分类, 日志行含
  "rdb datastore (rocksdb) — T2.3/Q33"; `local-up.sh` 用
  `--datastore-endpoint rdb://$DD/server/state.rdb` + `--cluster-cidr 10.42.0.0/16`。
  **Wave C (Q34, T4.3 Scope A) CNI 换底:** 新 `crates/cli/src/flannel.rs` —
  内嵌 flanneld（默认 vxlan backend）随 agent 进程运行; multicall 别名
  `flannel` → `flannel_cni::skel::run()`（CNI meta-plugin, 由 containerd 经
  `<runtime>/aux/flannel` symlink 调用）; 新 `crates/cli/src/flannel_keeper.rs` —
  5s 循环维持 Node `NetworkUnavailable=False`（债务: apiserver status patch 缺
  status/conditions merge key, 一次性条件写入尚不可行, 记为 debt）;
  `crates/controllers` 新 node-cidr reconciler 按 `--cluster-cidr`（默认
  10.42.0.0/16）分配 node podCIDR; `runtime::stage` 新增 `10-flannel.conflist` +
  flannel 二进制 aux staging + aux/flannel symlink; C 侧修复: delegate 去掉
  isDefaultGateway（双默认路由）、钉住 `iptables_forward_rules: true`
  （FORWARD-DROP 杀 pod↔pod）; 新 CLI flag `--flannel-backend`、`--cluster-cidr`;
  新 `scripts/flannel-e2e.sh`（F1 podCIDR 分配 / F2 flannel 注解 +
  NetworkUnavailable=False / F3 podIP 落在 node podCIDR / F4 flannel 织物上
  pod↔pod / F5 上游 conformance 范围说明）。
  CI: `router-coroutine` step 换为 `service-traffic-e2e`。
  门禁全绿: workspace **852 通过 / 0 失败**（64 targets）; clippy -D warnings 0;
  golden **39/39**（新 G31 networking discovery, 盘点 G01-G31 / 39 PASS sites）;
  durability D1-D4 4/4（rdb:// 上: D3 重启后 resourceVersion 全同, D4 revision
  计数 15→16 续走 + watch 回放）; service-traffic ST1-ST6 6/6; flannel-e2e
  F1-F5 5/5（F5 信息性）; multicall selftest 9 别名（含 flannel）+ 未知→help;
  flag parity 18/18; graceful-shutdown OK; discovery parity ALL（含
  networking.k8s.io）; local-up 起 server+agent 并干净收尾。
- **Sprint 24 — T4.2 Scope C: `kubectl logs/exec` 走通数据面上游形状，kubelet 局部监听器 + apiserver 中继 (→ done Scope A+B+C, **Q31**).**
  三段链路 kubectl → apiserver 中继 (`crates/apiserver/src/pod_io.rs` 280 行 +
  `kubelet_hop.rs` 253 行；路由 `/api/v1/namespaces/{ns}/pods/{name}/log|exec`；
  寻址链 Pod→nodeName→Node.`status.addresses[InternalIP]` + 注解
  `init-pro.io/kubelet-port`（缺省回退 10250）→ hop 失败映射 404/502) →
  kubelet 本地监听器 (`crates/kubelet/src/server.rs` 364 行, axum dev-dep 升正依赖,
  graceful drain) → crictl 子进程 (`runtime::CriCtl::exec_container`, 非 0 rc 安全,
  顺带修复 `--timeout` 需为裸秒数)。线协议冻结：普通 HTTP `<node-ip>:<kubelet-port>`
  （默认 127.0.0.1:10250）；`GET|POST /pods/{uid}/containers/{container}/log|exec`,
  `{container}`=`-` 自动选字典序最小容器; 错误封装精确 k8s Status JSON;
  exec 体 `{"command":[…]}` → 200 `{"exitCode":N,"output":"…"}`（非 0 rc 是正常 200,
  基础设施故障才 502）。kubectl 新动词 `logs [-f|--tail] [-c]`（`-f` = 客户端 250ms
  轮询，仅首个 poll 带 tail —— 记录在案的有意偏差）、`exec POD -- CMD…`；全部动词支持
  `INIT_PRO_SERVER` env 回退。缺陷修复：三处写入接缝（apiserver create、SSA apply 创建分支、
  controllers StorageClient.create）统一注入 `metadata.uid`（此前无人分配，relay/kubelet 日志目录都依赖它）。
  golden **G30** 四断言（logs 中继字节、exec rc0 输出透传、follow 增长、rc1 传播；
  vendor+cc 门控；随机 API+kubelet 端口证明注解寻址）→ **38/38 全绿**。
  `scripts/local-up.sh` 升级为正式单机 UX：等 containerd healthy 再导镜像、REST 一键 demo
  （`demo.sh`: POST Deployment + 等 Running+Ready + 打印 verbs；因 kubectl apply/get
  现仅支持 argoproj.io v1alpha1, T7.3 Scope A）、`LOCAL_UP_DATA_DIR` 持久化模式。
  测试：workspace 903 通过 / 0 失败（uid 注入使 kubelet 卷集成测试的真实 uid 根路径
  断言更新）；clippy -D warnings 0；flag parity 16/16; discovery parity ALL。
- **Sprint 23 — T7.3 Scope C: CronWorkflow 控制器，schedules 真正按期触发子 Workflow (→ done Scope A+B+C, Q30 + Scope C addendum).** 纯函数 Vixie-cron 引擎 `crates/controllers/src/controllers/cron_expr.rs` (393 行, NEW)：5 字段表达式（`*`、lists、ranges、steps）、dom/dow 同时受限时 EITHER 语义、dow 7==Sunday、别名 `@hourly/@daily/@midnight/@weekly/@monthly/@yearly/@annually`、`@every <duration>`（复合 `s`/`m`/`h`/`d` 组合，如 `1m30s`）；`next_after()` 严格之后、分钟粒度、366 天 horizon 上限；9 个单测。`cronworkflow.rs` (353 行, NEW)：在 raw `Value` 上 reconcile — schedule 源 `spec.schedules`（v4 数组）优先，否则 `spec.schedule`（v3）；`suspend` 短路；非法 schedule → upsert `SubmissionError` condition；due = 任一 expr 的 next_after(lastScheduledTime 否则 creationTimestamp) <= now；concurrencyPolicy Allow(默认)/Forbid(跳过 tick 但不推进 lastScheduledTime — upstream 对齐)/Replace(先删 active children 再触发)；触发子 Workflow `<cwf-name>-<unix_ts>`，`spec.workflowSpec` 原样克隆 + `workflowMetadata.labels` overlay，label `workflows.argoproj.io/cron-workflow`，ownerReference `CronWorkflow/argoproj.io/v1alpha1`；status `active`（ObjectReference 列表）+ `lastScheduledTime`（仅在确有 child 创建时写入），semantic_eq + CAS write-if-changed。Wiring：`runner.rs` (639 行 — Kind::CronWorkflow queue + informer + 2 workers + 5s resync + Workflow 事件 `enqueue_owner` 进 cron 队列)、`controllers/mod.rs` (`Caches.cronworkflows`)、`gc.rs`（CronWorkflow 入 MANAGED_OWNER_KINDS(7) + workflows 入 DEPENDENT_KINDS(6) — 子对象级联删除）。集成测试 `crates/controllers/tests/cronworkflow.rs` (4: 触发子 Workflow / Forbid 阻塞 + 终态 CAS 后放行 / Replace 删除 active / suspend 永不触发)，controllers 111 → 124。**记录在案的简化/偏差**：无 on-disk anchor → 首次 eager fire（此后 anchor 持久化在 lastScheduledTime）；每个 due tick 只触发一个 child（无论 schedule 数量）；`spec.timezone` 忽略（UTC naive）；successful/failedJobsHistoryLimit、stopStrategy、succeeded/failed/phase 状态计数器未实现。**T7.3 关闭**：plan/07 的 "Remaining (Scope C+)" 仅列 CronWorkflow 控制器 — 落地后该 TODO 的最小整合范围（types + routes + kubectl verbs + Workflow controller + CronWorkflow controller + golden G27-G29）齐备；后续增强（executor 语义、`{{...}}` 参数、suspend/http/resource templates、argo CLI 广度、timezone/history limits）转为 "future enhancements" 备注，非开放卡点。门禁（final）：`cargo build --workspace --locked` ok；`cargo fmt --all --check` clean；clippy `--workspace --all-targets --locked -- -D warnings` 0；workspace tests **854 passed / 0 failed** (841 → 854, +13 controllers)；`scripts/golden-conformance.sh` 34/34（G28 CWF 生命周期未受影响 — 本 session 实测；G29 绿）；`scripts/cli-flag-parity-test.sh` 16/16；`scripts/apiserver-discovery-parity-test.sh` ALL passed。新文件均 ≤400 行，迭代文件 (runner/mod/gc) ≤800。
- **Sprint 22 — T7.3 Scope B: 内置 Workflow 控制器，Workflow specs 真正 reconcile 成 pods (→ in-progress Scope A+B done, Q30).** Workflow controller runs **in-process** inside `ControllerManager` (Q19 模式：informer/workqueue over `StorageClient`，无 HTTP client) — `crates/controllers/src/controllers/` 新增 `workflow.rs` (308 行, reconcile loop) / `workflow_plan.rs` (290, steps/Pod-entrypoint plan 编译) / `workflow_dag.rs` (157, Kahn 拓扑分层，解析 `dependencies`/simple `depends` — `&&`-split names、`.Succeeded`-style 后缀容忍) / `workflow_pod.rs` (206, pod JSON 组装：template-over-workflow overlay、restartPolicy Never、labels `workflows.argoproj.io/workflow`+`/template`、annotation `workflows.argoproj.io/node-name`、controller ownerReference) / `workflow_status.rs` (171, node-tree builders) / `workflow_phase.rs` (112, 纯命名/phase 数学)；wiring：`runner.rs` (594 行 — Kind::Workflow queue + informer + pod-event `enqueue_owner` fan-out + 5s resync)、`controllers/mod.rs` (Caches.workflows)、`gc.rs` (Workflow 作为 cascade-delete owner kind)。支持的 template 构造：`container`、`script`（简化为 `command: ["sh","-c", source]`）、`steps`（顺序 group 内并行）、`dag` 分层；不支持构造 (suspend/http/resource/plugin/missing template) → workflow 停在 `Pending` 并在 `status.message` 点名。节点模型简化：node ID = node name（省略 upstream hash）；root node 类型 Steps/DAG/Pod；StepGroup `<wf>[g]`；step `<wf>[g].<step>`；DAG task `<wf>.<task>`；失败 → workflow `Failed` + message + `Completed` condition；全成功 → `Succeeded` + `finishedAt`。集成测试 `crates/controllers/tests/workflow.rs` (4: steps-to-Succeeded / failed-pod-fails-workflow / container-entrypoint root Pod node / DAG diamond layering)，controllers 99 → 111。Sprint 中发现的前置缺口（T4.2 Scope B 支撑）：kubelet 终态 phase 阶梯 — 旧阶梯只发 Running/Pending，exit-0 的 Never pod 卡在 Pending（偏离 upstream）；`crates/kubelet/src/status.rs` (453 → 573 行) 阶梯现为 Running (不变，不被 probe 门控) / 全 terminated+Never → Failed(任一非零)|Succeeded / 全 terminated+OnFailure+全零 → Succeeded / 否则 Pending (Always 永不终态)；+6 单测，kubelet 84 → 90。kubectl `api-resources` + `api-versions`（T7.3 可选增强，满足验收 "fresh cluster lists Workflow via kubectl api-resources out of the box"）：新 `crates/kubectl/src/discovery.rs` + `discovery_tests.rs` + `discovery_wire_tests.rs`，表格 NAME/SHORTNAMES/APIVERSION/NAMESPACED/KIND 按 NAME 排序，api-versions 打印排序后的 group/versions 含 `v1`；fresh empty cluster live smoke 列出 `workflows wf argoproj.io/v1alpha1 true Workflow` 与 `cronworkflows cwf,cronwf ...`；kubectl 49 → 60。P1 整改（评审跟进）：`crates/kubectl/src/verbs_tests.rs` 461 → 229 行 + 新 `verbs_wire_tests.rs`；`crates/apiserver/tests/argoproj_crud.rs` 444 → 179 + 新 `argoproj_ssa.rs` + 共享 `argoproj_support/mod.rs`；测试数逐项保留（kubectl 49；argoproj 4+4），全部文件 ≤400 行符合工程规则。Golden **G29**（2-step Workflow 跑到 Succeeded，status 报告 node phases）：`scripts/golden/suites/argoproj.sh` 59 → 195 行 — SKIP 门 (vendor bundle / cc, Q25/Q27)、自有 SRV2 server + agent + 本地构建 pause + 新 one-shot `wfstep` 镜像（`scripts/build-workflow-image.sh`, 158 行，确定性 OCI tar — 两次构建字节一致；echo 镜像不退出，steps 需要 one-shot binary）、内置 kubectl apply、轮询到 Succeeded、断言 root Steps/Succeeded + 两个 Pod node Succeeded + finishedAt；teardown 先删 Workflow（GC 级联删 step pods），data-dir rm 不再撞 busy containerd mounts；`golden/README.md` cases 表修复为完整 G01-G29 清单。Golden 33 → **34/34, 0 failed**（本 session 验证 3 次）。Sprint 中缺陷修复（审计）：kubelet phase ladder 缺口（上）；plan 编译器错误（volumes 双重 flatten、root children 硬编码 group 0）；G29 teardown busy-mount under `set -e`；kubectl flag 顺序（flags 必须跟在 verb 后，smoke 中抓出）。门禁（final）：`cargo build --workspace --locked` ok；`cargo fmt --all --check` clean；clippy `--workspace --all-targets --locked -- -D warnings` 0；workspace tests **841 passed / 0 failed** (812 → 841)；`scripts/golden-conformance.sh` 34/34；`scripts/cli-flag-parity-test.sh` 16/16；`scripts/apiserver-discovery-parity-test.sh` ALL passed。NOT in Scope B（T7.3 仍 in-progress）：CronWorkflow controller（schedule 触发、concurrency policy）、executor 语义（wait container、artifacts、`{{...}}` 参数替换、loops/withItems）、suspend/http/resource templates、argo CLI beyond get/apply/delete。Q30 追加 Scope B addendum。
- **Sprint 21 — T7.3 Scope A: argoproj.io Workflow/CronWorkflow 一级公民内置 (→ in-progress, Q30).** New `crates/api/src/argoproj/` — full-field typed 1:1 Rust port of upstream Argo Workflows v4 `pkg/apis/workflow/v1alpha1` (16 modules, ~313 Go json tags; SSOT = `link_repos/argo-workflows` Go json tags; k8s core types reused from k8s_openapi; JSON-only wire per Q10): omitempty via Option/Vec/BTreeMap + skip-helpers, type aliases for Go string enums, custom serde only for AnyString/Amount/Item, steps as `Vec<Vec<WorkflowStep>>`, `WorkflowStep.inline` as `Option<Box<Template>>`, Plugin as transparent `serde_json::Value`, v4 `schedules: Vec<String>` with v3 `schedule` alias + string-or-vec deser. Registration: `Workflow`/`CronWorkflow` in group `argoproj.io/v1alpha1`, shortNames workflows→`wf` / cronworkflows→`cwf`,`cronwf`; plumbing = `TypeInfo.short_names` + `SchemaRegistry::register_with_short_names()` (`crates/api/src/schema.rs`; old `register()` unchanged), discovery projects shortNames only when non-empty, wired via `crates/cli/src/discovery.rs` — CRUD/SSA/watch come from the existing generic apiserver routes, zero bespoke handlers (**Q30**). kubectl built-ins (`crates/kubectl`): verb-first dispatch, minimal `get`/`apply -f`/`delete` (Output table + age column, multi-doc YAML manifest parse), generalized `request_json` (content-type/body; SSA = PATCH `?fieldManager=` with `application/apply-patch+yaml`); new dep `serde_yaml_ng 0.10` (caret-only, libsql precedent). Smoke hardening: apiserver `metadata.generateName` POST suffixing (5-char utilrand alphabet via `getrandom 0.4`), kubectl apply POST-fallback for generateName-only manifests + qualified `-o name` (`workflow.argoproj.io/x`) — upstream `hello-world.yaml` quickstart round-trips end-to-end. Tests: 746 → 812 workspace green (+8 fidelity round-trips vs 11 upstream-derived fixtures `crates/api/tests/argoproj_fidelity.rs` + `tests/fixtures/argoproj/`; +7 apiserver CRUD/SSA/discovery `crates/apiserver/tests/argoproj_crud.rs`; +23 kubectl verb tests). Gates: golden regenerated — G02 `/apis` now lists argoproj.io; NEW **G27** (byte-stable `/apis/argoproj.io/v1alpha1` golden) + **G28** (Workflow+CronWorkflow CRUD/SSA lifecycle) in NEW `scripts/golden/suites/argoproj.sh`; `scripts/golden-conformance.sh` (877 lines, >800 cap) split by suite into `scripts/golden/suites/{storage,controllers,scheduler,nodes,argoproj}.sh` sourced from the main script (pure move, byte-identical reconstruction verified) — still 33/33; `scripts/apiserver-discovery-parity-test.sh` gained argoproj group + shortNames assertions; cli-flag-parity 16/16; clippy 0. NOT in Scope A (T7.3 remains in-progress): workflow controller (reconciling Workflow specs into pods), argo CLI beyond get/apply/delete, artifact storage, events.
- **Sprint 19 — T2.3: libsql/SQLite persistence; Layer 2 closed (→ done, Q29).** New `crates/storage/src/sqlite/` (`mod.rs` 392 lines + `schema.rs` + `watch.rs` + `tests.rs`): `SqliteStorage` on **libsql 0.9** (`default-features = false, features = ["core"]` — local-file only, NO remote/replication/sync/tls compiled in; libsql is a hard requirement per maintainer decision, a rusqlite+spawn_blocking fallback was explicitly rejected) maps the etcd semantics onto a kine-style append-only `kv` event table (row `id` = global revision AUTOINCREMENT, key, value JSON TEXT, `create_revision`, `prev_revision`, `deleted`, explicit `version`) + a `meta` table (schema_version/revision/compact_revision); PRAGMAs `journal_mode=WAL`, `synchronous=FULL`, `busy_timeout=5000ms`; the revision counter is restored at open from max(meta.revision, MAX(kv.id)). Full `StorageBackend` impl: CRUD+CAS inside explicit `BEGIN IMMEDIATE` transactions; broadcast fan-out (cap 1024, `WATCH_CAP` parity) sent strictly post-COMMIT under a single connection mutex (broadcast order == commit order == revision order); watch replay = SQL `SELECT id >= start ORDER BY id` — historical replay now survives restart; compaction keeps the latest row per key (get/list unaffected) and persists the watermark to `meta`; a watch at/below the watermark → `StorageError::Compacted` (410 Gone). Contract parity: the 26 embedded tests were extracted into a shared suite (`crates/storage/tests/contract/` — 26 portable cases run against BOTH backends via the `storage_contract!` macro; 1 embedded-only history-eviction case stays put); SQLite adds 5 file-backed durability tests (reopen preserves entries+revisions; revision strictly monotonic across restart; watch replays across restart; compaction watermark survives restart; WAL mode verified via a second handle) + 8 in-module unit tests (incl. post-review tx self-heal + failed-COMMIT pins). Defect found & fixed mid-sprint: a COUNT-derived `version` shrank after compaction → replaced by the explicit `version` column (create=1, update=prev+1, tombstone carries the final version). CLI: `--datastore-endpoint` wired (`crates/cli/src/runtime.rs`) — empty/None keeps the `EmbeddedStorage` default UNCHANGED (Q17; explicit opt-in only), `sqlite://<path>` selects `SqliteStorage`, unsupported schemes (e.g. `mysql://`) are fatal; DSNs classified by the pure `classify_dsn`; `ServerBind.datastore_endpoint` plumbed from `crates/cli/src/lib.rs`; `--kine-tls`/`datastore-*` remain noops (flag-matrix §C.6); `scripts/local-up.sh` now boots `sqlite://$DD/server/state.db` (local cluster restartable within a run). **Decision → Q29** + a Q17 supersede note (the real etcd-gRPC client re-scoped to T3.4, its only consumer). Tests: 674 → 717 workspace green (storage lib 12 = 4 history + 8 sqlite unit; embedded_storage 27; sqlite_storage 31 = 26 contract + 5 durability; +3 cli `classify_dsn` unit; post-review hardening folded in: write/compact self-heals a leftover open transaction via `is_autocommit`+ROLLBACK, failed COMMIT rolls back, replay clamps `Revision > i64::MAX` instead of wrapping negative). Gates: clippy `-D warnings` zero, fmt clean, golden 27/27, cli-flag-parity 16/16, graceful-shutdown green, service-traffic-e2e 6/6, NEW `scripts/durability-e2e.sh` D1–D4 (boot+seed / SIGTERM drain / restart persistence with identical resourceVersions / revision continuity + watch replay across restart + controller resync smoke) added to ci.yml. Cargo.lock +31 packages via libsql core (libsql/libsql-sys/libsql-ffi, bindgen, cmake, futures, parking_lot, zerocopy, regex, ...), caret-only contract unchanged. T2.3 done → Layer 2 = 3/3 complete → the "every boot is a fresh cluster" era ends; 18/33 TODOs done; the default backend stays `EmbeddedStorage` (flipping to sqlite-by-default is a possible future decision, NOT taken). Next gates: T4.2 Scope B/C + T4.3.
- **Sprint 20 — T4.2 Scope B complete (S1–S5, → in-progress Scope A+B done).** T4.2 Scope B 收官：S1 探针引擎 (`crates/kubelet/src/probes.rs` 399 行, HTTP-only startup/readiness/liveness 状态机 + startup 门控 + liveness 失败→重启容器 + restartPolicy 门控 + Ready 派生, `ContainerView.exitCode` 透出)，S2 卷 (`crates/kubelet/src/volumes.rs` 400 行, emptyDir 按 volume name + configMap/secret 投影按 object name + FNV-1a 内容指纹原地刷新 + sandbox 清理联动, `Mount` + `ContainerConfig.mounts` Box 修复)，S3 imagePullPolicy 默认化 (latest/no-tag→Always, digest→IfNotPresent, 显式 Never；sandbox 镜像恒 IfNotPresent；imagePullSecrets 显式延后记入 T4.2 卡点)，S4 `PodSandboxConfig.hostname` 透传 (= pod name, skip-if-empty)，S5 golden G26 (G26a 探针门控 Ready / G26b liveness 重启 restartCount≥1 / G26c emptyDir 跨重启 bootcount==3 / G26d configMap 投影 + ECHO==pod name；echo 镜像新增 /healthz + /fail + /bootcount + CONFIG 行；O_WRONLY→O_RDWR 修复)。门禁数字：workspace 717→746 (+29; kubelet 83 / runtime 40 / storage embedded 27+sqlite 31 / controllers 81 / scheduler 31 / router 44 / cli 53 / vendor 52 / multicall 15 / infra 29 / kubectl 29 / apiserver 11 / api 42)，golden 31/31 ×2 无 SKIP，ST1–ST6 6/6，D1–D4 4/4，clippy 0，bash -n clean；提交 39267e9..1fbafb0 (含 67b21e5 Phase A 漂移修复)。
- **Sprint 18 — Service traffic end-to-end: NodePort-only plane in the built-in Router (T5.6 → in-progress, Q28).** Seven slices: (S0) `scripts/local-up.sh` — one-command single-node cluster (server+agent over bundled containerd, Q27 offline pause image, node-Ready gate, Ctrl-C/SIGTERM teardown with shim reap + lazy umount); (S1) kubelet podIP — `crictl inspectp` enrichment (`runtime/src/cri_json.rs` PodSandboxInspect + `cri.rs` inspect_pod_sandbox) → `kubelet/src/status.rs` emits podIP/podIPs + hostIP=127.0.0.1, node object gains InternalIP; (S2) Endpoints emit resolved targetPort (`resolve_target_port`: absent→identity, numeric→verbatim, named→containerPort lookup, unresolvable→omit) and prefer real podIP over the 10.42.x.y placeholder; (S3) apiserver Service defaulting — ClusterIP default type, lowest-free nodePort allocation in [30000,32767] per (protocol,port), explicit nodePort validation (422), collision heal via bounded CAS retry (`apiserver/src/service.rs`); (S4) the kube-proxy-equivalent — Router LIST→WATCH reflectors over services+endpoints on the shared storage Arc (`router/src/endpoints.rs` + `endpoints_watch.rs`), `UpstreamResolver` over live Endpoints, one reverse-proxy listener per allocated nodePort (`nodeport.rs`, dedicated worker thread + LocalSet), 503 on empty Endpoints, listener retired on Service delete; ON by default, `--disable-kube-proxy` (pre-parsed noop until now, k3s parity) opts out; (S5) `scripts/build-echo-image.sh` — deterministic offline OCI echo image (LOCAL=accepted-socket local addr=podIP, the per-replica discriminator since pod hostname is not plumbed through CRI yet); (S6) `scripts/service-traffic-e2e.sh` ST1–ST6 + `e2e/manifests/{echo-deployment,echo-service}.json` + `e2e/README.md` + CI step (SKIP-exit-0 without vendor bundle/cc, G24/G25 parity). **Decision D → Q28**: NodePort-only plane, no ClusterIP dataplane (`--service-cidr` stays noop; ClusterIP Services creatable but non-forwarding; LB VIPs, sessionAffinity, UDP, externalTrafficPolicy deferred). Tests: 631 → 674 workspace green (+6 S1, +8 S2, +16 S3, +13 S4, S5/S6 scripts-only). Gates: golden 27/27, cli-flag-parity 16/16, graceful-shutdown OK, service-traffic-e2e 6/6 + SKIP path.
- **Sprint 17 — T4.2 Scope A: kubelet equivalent (→ in-progress, Q27).** New `crates/kubelet` (15th workspace crate; 11 src files + 3 test files, 53 tests): pure-functional kubelet-equivalent — `kubelet::spawn(KubeletConfig, Arc<dyn CriBackend>, infra::Shutdown)`, minimal HTTP/1.1 client + chunked decoder (`http.rs`/`framing.rs`; dep-light, apiserver is HTTP-only, Q21), LIST+watch `/api/v1/pods` keeping a desired map filtered by `spec.nodeName`, level-driven sync loop diffing desired vs CRI snapshot → sandbox/container actions, status builder (phase Running/Pending, PodScheduled+Ready conditions, `cri://` container ids, restartCount), node registration + kube-node-lease Lease heartbeat, status via `PUT pods/status`. CRI driver layer in `crates/runtime` (`cri.rs` + `cri_json.rs`): `CriCtl` implements 12 CRI ops over the staged vendored crictl (Q26 route B) + serde over `crictl -o json`; v1.31.1 quirks codified (`stop`/`rm` verb names, explicit `stopp` before `rmp`, `--timeout` on stop; +17 tests incl. live-containerd integration). apiserver: `PUT /api/v1/namespaces/<ns>/pods/<name>/status` subresource (`pod_status.rs`, read-first merge-only-`.status` + CAS, 404/422/409, +5 wire tests). Agent wiring: `--node-name` flag; kubelet spawned when `--server` is `http://` (https:// rejected with a warning and skipped — keeps golden G24 green); subcommand-aware flag-strip filter; drain order kubelet → runtime → apiserver → controllers → scheduler. **Q27** airgap workload image: `scripts/build-pause-image.sh` builds a static C pause (gcc `-static -Os`) into a hand-assembled OCI layout, ref `init-pro.local/pause:0.1`, imported via staged `ctr -n k8s.io images import` (registry.k8s.io CDN + docker.io blocked, ghcr.io has no pause); CNI fix — containerd CRI hard-fails `runp` without an eth0 IP → conflist changed loopback-only → bridge + host-local (10.42.0.0/24). Golden **G25** (3 assertions: pod Running+Ready on the agent node; killed container restarted with a new id; deployment delete tears down to zero sandboxes; vendor+`cc`-gated, SKIP-not-fail like G24) exposed two bugs, both fixed: (1) `pods/status` + `pods/binding` CASed on the stored blob's embedded `metadata.resourceVersion`, which lags `mod_revision` after any read-modify-write → deterministic infinite 409 loop, pods stuck non-Ready → now CAS on `entry.mod_revision`; (2) apiserver graceful drain waited forever on open watch streams → SIGTERM hung >10 min → 2 s `DRAIN_GRACE` deadline in `serve.rs` (new `tests/drain_deadline.rs`). Tests: 551 → 631 workspace green (apiserver 48 → 51); golden 27/27 with vendor+cc; e2e unchanged & green. Next gates: T4.2 Scope B/C (probes/volumes/real image pull/exec-logs-attach/local deploy) + T2.3.
- **Sprint 16 — T4.1: containerd bundling + CRI wiring (→ done, Q25/Q26).** New `crates/runtime` (Q25): `config.rs` renders TOML v2 (`ContainerdConfigVars::for_data_dir`; `sandbox_image` via `INIT_PRO_SANDBOX_IMAGE`, default `registry.k8s.io/pause:3.10`), `stage.rs` idempotent SHA-256 staging of the containerd tree + CNI loopback conflist (`vendor_bin_root` = `INIT_PRO_VENDOR_BIN` -> exe-relative `../../vendor/bin` -> cwd), `supervisor.rs` socket-health gate + backoff `base << restarts` cap 5s + STABLE_AFTER 30s reset + drain = SIGKILL + bounded 10s wait (**no SIGTERM step**, Q25); `infra::signal::Shutdown` made **sticky** (fired flag + `Notified::enable`; lost-wakeup regression test, 29 infra tests); agent CLI calls `start_agent_runtime` with runtime-first drain; `init-pro crictl`/`ctr` pre-clap passthrough with endpoint injection (`crictl_endpoint_args`/`ctr_address_args` in multicall); crictl v1.31.1 pinned in `vendor/versions.toml` (SHA-256 verified). **Q26** spike conclusion: CRI client = route B (vendored-crictl subprocess, ~20ms/call) now; route A (native tonic gRPC, measured sub-ms but a 100-crate dep tree + protoc gap) deferred behind an explicit streaming/watch trigger for T4.2. Tests: runtime 17+2 (kill -9 rebirth + crictl round-trip over the live CRI socket; SKIP, not fail, when the vendor bin is absent), multicall 15; golden **G24** (`scripts/golden-conformance.sh` — agent supervises containerd, `crictl version`/`ps` over CRI; sandbox-pull smoke SKIPs, registry-gated). 551 workspace tests green (+25 over Sprint 15). Debt for T4.2: image pre-pull/airgap store, cgroup delegation, native CRI client trigger (Q26).
- **Sprint 15 — T3.2: kube-scheduler 等价 (→ done) + T4.1 时间盒风险探测 (Q24)。** New `crates/scheduler` (11 modules, all ≤~300 lines): pure-function plugin layer — `Filter`/`Score` traits over an immutable `Snapshot` (nodes + assigned pods + PVCs), 7 default filters (NodeName/NodeUnschedulable/TaintToleration/NodeAffinity incl. `nodeSelector`/PodAntiAffinity/ResourceFit/VolumeBinding-passthrough), 3 default scores (LeastRequested/NodeAffinityPreferred/PodAntiAffinityPreferred); quantity math (decimal+binary SI, milli/micro/nano); **Q23** semantics: controllers-framework reuse (pods/nodes/PVCs informers + one pending-pod queue + Lease-CAS election `init-pro-scheduler`, Q18/Q19), logical nodes unbounded + log-once, Unschedulable write-if-changed with event/30s-backstop-only requeue (anti-oscillation integration test asserts revision quiesce); HTTP-only extenders (`urlPrefix`/`filterVerb`/`prioritizeVerb`/`weight`/`ignorable`, ignorable-degrade vs fail-attempt semantics, TcpStream+chunked client per Q21 pattern). Server wiring: `pods/{name}/binding` subresource in apiserver (201/404/409/422), scheduler spawned in `cli/runtime.rs` behind `--disable-scheduler` (drains after controllers), extenders via the real k3s flag `--kube-scheduler-arg config=<file>` (moved from no-op Table C.7 to the wired surface; snapshot + parity script updated). Golden **23/23**: G22 nodeSelector placement + PodScheduled=True + Unschedulable settle; G23 python3 stub extender steering placement via a second server + `--kube-scheduler-arg`. T4.1 spike (**Q24**): `scripts/t41-containerd-spike.sh` 5/5 — vendored containerd 1.7.20 boots **through the multicall seam** (`containerd`/`ctr` re-exec `<dd>/agent/containerd/<name>` when staged; crictl stays stub), k3s layout + ~20-line TOML yields CRI `ok`, runc 1.1.13 loads as runc.v2; egress: ghcr.io reachable, docker.io/registry.k8s.io not (image-pull smoke best-effort). 526 tests (+37: 26 scheduler unit + 5 scheduler integration incl. extender stub via axum + 4 binding subresource + 1 multicall staged-peer + 1 fixture), clippy/fmt clean, parity 16/16.
- **Sprint 14 — T3.1b: controller-manager 收官 (T3.1 → done).** Six slices: (S1) Deployment rolling update — `maxSurge`/`maxUnavailable` pacing read off raw JSON specs (upstream defaults 25%/25%), NewReplicaSetAvailable/Progressing condition transitions in `controllers/rollout.rs` + `conditions.rs`; (S2) `kubectl rollout status` (**Q21**: pure `evaluate` fn + 250ms poll loop, exit-code parity 0/1); (S3) StatefulSet controller (**Q22**: ordinal identity, per-claim PVC objects + ControllerRevisions as real objects, OrderedReady/Parallel, RollingUpdate/OnDelete); (S4) DaemonSet controller (Node list as source of truth, nodeSelector + first nodeAffinity term placement, status numbers); (S5) GC + namespace lifecycle (**Q20**: cache-verified owner sweep + annotation-marked Orphan + namespace drain/finalize, injected `NowFn` clock in `common/src/time.rs`); (S6) golden G18–G21 → **21/21**. Two hard bugs fixed en route: `WorkQueue::done()` released the dirty lock before removing from `processing` (concurrent `add` could strand a key forever — now atomic; regression test `concurrent_add_during_done_never_loses_keys`), and apiserver PUT stored bodies verbatim so namespace-less PUTs emitted watch events without namespace, desyncing informer caches into silent no-op reconciles (PUT now defaults/validates `metadata.namespace`; informer additionally normalizes event namespace from the storage path). Unlocks T6.1/T7.3 on the DAG. 489 tests (+90 over Sprint 13; breakdown in CHANGELOG), clippy/fmt clean.
- **Sprint 13 — T3.1a: controller-manager core loops (first slice of T3.1).** New `crates/controllers` (15 src modules + 3 test files, all ≤334 lines): the framework — `Client` trait + in-process `StorageClient` over the shared `Arc<dyn StorageBackend>` (**Q19**), latched `Stop` token, client-go-semantics `WorkQueue` (dirty/processing dedup, rate-limited requeue, forget), `Informer` (LIST→cache→watch-from-max_revision, re-list on lag/close, synthetic initial events) + `ObjectStore` for sync-handler reads, JSON object helpers (label selectors, controller_of, semantic_eq write-if-changed guard, fnv template hash, RFC3339), Lease+CAS leader election (Q18, injected `NowFn` clock for deterministic tests), and `ControllerManager::spawn` (leader-gated; 4 informers deployments/replicasets/pods/services, 3 workqueues, 2 workers each, pod→owner-RS + matching-Service reverse enqueue, default/kube-system/kube-public/kube-node-lease namespace bootstrap). Reconcilers: ReplicaSet (count owned pods, 5-char suffix names, delete surplus preferring unscheduled), Deployment (template-hash-named RS; instant scale-up + drain-down = Recreate-flavored v1 rollout, maxSurge rolling is T3.1b; old RS deleted at status.replicas==0; status write-if-changed), Endpoints (selector matching both LabelSelector and plain-map shapes; ready = Ready cond True or NO conditions — documented v1 default without kubelet; placeholder deterministic 10.42.x.y pod IPs from UID hash until T4.2/T4.3). Wired: `cli/discovery.rs` serves apps/v1 (Deployment/ReplicaSet + inert StatefulSet/DaemonSet schema for T3.1b) + core/v1 endpoints + coordination.k8s.io/v1 leases; `cli/runtime.rs` spawns the manager in the apiserver branch sharing the same storage Arc and drains it on shutdown (disable-apiserver ⇒ no controllers). 399 tests green (+39: 25 unit inline + 14 integration — informer 4, leaderelection 4, controllers 6 incl. quiesce-after-convergence anti-oscillation gate); golden 17/17 (new G16 apps/v1 byte diff, G17 real-binary Deployment scale 1→3→1 convergence + Endpoints membership). Q19 recorded (in-process transport; HTTP client swaps in at the trait boundary with T3.4/T1.3). T3.1 → in-progress (T3.1a done); deferred to T3.1b: StatefulSet, DaemonSet, GC, `kubectl rollout status` parity. Next gates: T3.1b completion, then T3.2 (scheduler); T4.1 early risk-spike still recommended.
- **Sprint 12 — T2.2 closeout: watch historical replay + compaction.** The embedded backend now bridges the informer disconnect window: `watch(prefix, start_revision)` replays retained history (ring buffer, default 10k revisions, `crates/storage/src/history.rs`) from the etcd-inclusive start revision and continues with live events from a single lock-ordered seam (lossless, duplicate-free); a start at/below the compaction watermark surfaces as `StorageError::Compacted` → HTTP `410 Gone`/`Expired`. `compact(rev)` added to the trait (embedded impl clamps future revisions to current; get/list unaffected). Fixed along the way: `ListParams.resource_version` was missing its serde rename so the wire `resourceVersion` was silently dropped (every watch was live-only); watch now maps k8s "events after N" → etcd start `N+1`, `"0"` → start of retained history. `DELETED` watch events now carry the object's final state (was a name-only stub). Leader election re-scoped off etcd leases: Q18 locks `coordination.k8s.io` Lease + resourceVersion CAS (upstream client-go semantics, backend-agnostic). 360 tests green (+19: 11 storage watch/compaction integration, 4 history unit, 4 apiserver watch-replay); golden 15/15 (new G15: watch replay). T2.2 → done; next critical-path gate: T3.1.
- **Sprint 10 — storage layer + releasable increment.** T2.1/T2.2 started: the `StorageBackend` trait (Watch/List/Create/Update/Delete + `if_revision` CAS) and an embedded, zero-dependency backend (`EmbeddedStorage`) with etcd-faithful revision + optimistic-concurrency semantics landed in `crates/storage/` (+15 integration tests). T2.1 spike **decision**: implement etcd *semantics* in pure Rust behind the trait rather than FFI-linking Go etcd or supervising a subprocess — the etcd-gRPC and SQLite/KINE impls (T2.2/T2.3) slot in as alternative trait impls via `--datastore-endpoint`. The golden fixtures were populated (T0.6 now fully green, 6/6). Repo-local memory bootstrapped (`agents.md` + `features/`); CI + a multi-stage `Dockerfile` added; workspace version bumped to 0.2.0.
- **Sprint 11 — Server-Side Apply field-manager (T1.2c).** `kubectl apply` now works end-to-end: a new `api::apply` module (`crates/api/src/apply/`: `field_set.rs` FieldsV1 extraction keyed by merge-key + `mod.rs` `apply_object` merge/conflict/prune + managedFields round-trip) is wired into the PUT/PATCH item handlers via `crates/apiserver/src/apply.rs` on Content-Type `application/apply-patch+yaml`. Semantics: 201 create-on-absent, 200 update with resourceVersion CAS, 409 conflict when a field is owned by another `fieldManager` (overridable with `?force=true` ownership steal), and pruning of fields the same manager no longer declares. JSON bodies only this sprint (the `+yaml` suffix is wire-compat). +15 tests (8 `crates/api/tests/apply.rs` + 7 `crates/apiserver/tests/rest_apply.rs`); 341 total green; golden harness G13/G14 → 14/14. T1.2c deferred → done; T1.2 → done (T1.2a discovery + T1.2b CRUD/watch + T1.2c SSA complete; admission-webhook seam is the documented no-op v1 default).
- **Sprint 10.5 — REST CRUD + watch over the embedded store (T1.2b).** The apiserver is no longer discovery-only: full REST CRUD handlers (create/list/get/replace/delete/patch) + a chunked `application/json` watch stream now back `crates/apiserver/` over `EmbeddedStorage`, wired via `api_app(registry, store, server_addr)`. Handlers implement k8s-faithful semantics: resourceVersion CAS on PUT/DELETE (409 Conflict on stale), strategic-merge/merge/JSON PATCH, namespace auto-injection, key-cursor pagination, and live-watch events (ADDED/MODIFIED/DELETED). Server-side apply field-manager deferred to T1.2c. 326 tests green (+15 apiserver); golden harness extended to 12/12 (G06 fixed: pods list now 200; G07–G12: CRUD round-trip + watch-open). T2.1 marked done (spike delivered + Q17 locked); T1.2 → in-progress (T1.2a discovery done, T1.2b CRUD+watch done, T1.2c SSA deferred).
- **Sprint 9 — Phase 1 closeout (M0 + M1 done).** T0.6 golden gate landed: `golden/` (4 byte-stable discovery fixtures) + `scripts/golden-conformance.sh` (boots a real server, 6/6 green empty-cluster baseline; the harness itself is the deliverable) + `.github/workflows/ci.yml` (`golden` required check). T5.3/T5.4 marked done — the M1 vertical slice (Ingress→route→real traffic, TLS/SNI, no-restart hot reload) is complete; remaining live `kube-rs` informer + dynamic Lua cert issuance deferred to T5.5/Phase 2. Phase 1 DoD (7/7) met. M0 (T0.1–T0.6) + M1 (T5.1–T5.4) = Phase 1.
- **Sprint 2 (T0.2 + T0.4): both done.** T0.4 = k3s CLI flag parity (17 wired + ~108 no-op + 7 conflict rules). T0.2 = full bundling pipeline: B1 acquire (3-mode, SHA-256 gate), B2 zstd embed codegen (content-addressed, level 19), B3 .sha256sums/.links dataverify manifests, B4 Q7 license gate + SPDX-2.3 SBOM, B5 runtime stage() (flock→write-tmp→dataverify→atomic-rename→symlink), B6 acceptance harness (8/8 green).

---

## Field reference (see `template/TODO.md`)

Each TODO carries 7 fields: **目标 / 核心实现 / 验收手段 / 状态 / 证据 / 卡点 / 依赖**.

Full detail for every TODO lives in `plan/00-foundation.md` …
`plan/08-delivery.md` (TODO IDs strictly mirror this file).
