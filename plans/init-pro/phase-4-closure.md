# init-pro Phase 4 — 100% 整体闭环规划 (S49 → S60, 目标 54/54 + 全合约对齐; **2026-12-02 Q67/Q68 修订**: T3.4 abandoned (user-adjudicated) → 53 可收口, 试用口径 `v0.3.0-trial`, 环境阻塞电池 waived SKIP)

状态: **active** (S49 已执行, 2026-11-21)。本文是 Phase 4 收官层的执行计划,
与 `index.md`(TODO 状态表)、`decisions.md`(Q1-Q63)、`phase-3-host-ai.md`
(P0-P3 路径)、`CHANGELOG.md`(逐 sprint 复盘) 锁步。Phase 3 的 P0(T7.7) 已于
S49 收口; 硬件链与平台链按本文排程继续。

## 0. 「100%」的定义 — 六条全满足才算闭环

1. **54/54 TODO done** (Q67 修订 2026-12-02: T3.4 abandoned → **53/53 可收口**);
2. **Q1-Q63 每一条款**要么兑现、要么有 LOCKED 决策显式排除(Q59
   supported-subset 口径), 零沉默漂移;
3. **deferral 台账**(§6)每项「收口或显式弃置」二选一, 无第三态;
4. **全门禁冷机绿**(`bootstrap-link-repos → build → test → clippy →
   golden → e2e battery`, 以 `scripts/all-gates.sh` 承载);
5. **SSOT 零漂移审计**通过(含 user-owned README/CLI-about 刷新签收);
6. **真硬件证据三项落库**(T4.15 HD / T7.2 GPU6 / T7.6 INF6, Q60-Q62)。

## 1. 基线与目标态

| 项 | 基线(S48 后) | S49 后 | 目标态(S60) |
|---|---|---|---|
| TODO 计数 | 38 done / 6 in-progress / 10 not-started | **39 / 5 / 10** (T7.7 done) | **54/54 done** |
| 草案决策 | Q44/Q45/Q46/Q47 DRAFT | **Q47 LOCKED**; Q44/Q45/Q46 各留待开工前定稿 | 全部 LOCKED |
| 真硬件证据债 | T4.15(HD)/T7.2(GPU6)/T7.6(INF6) | 不变(硬件窗口未开) | 三项 recorded |
| SSOT 漂移 | README/CLI about 前置 Q32 文案(user-owned OPEN) | 不变 | 终局刷新签收 |
| 顺延包 | S47 T1.3b、S48 审计收口 → S49 | **已承接**(T1.3b 入 S50 认证链) | 清零 |

## 2. 开放 TODO 的合约对齐矩阵

| TODO | 治理合约 | 收口判据(证据) | 硬依赖 |
|---|---|---|---|
| ~~T7.7~~ | **Q63** 全条款 | ~~D7~~ **S49 已收口**: agent-runner 进程内 gated-registry 分发缝 + 节点级强制硬化开关 + Q63 逐条款复核(§7); sandbox-e2e SA1-SA8 23/23 | 无 |
| T4.15 | Q60 | node04 现场真机 HD 验收 recorded | 硬件窗口 |
| T7.2 | Q61(GPU6 强制) | per-vendor 真硬件 recorded evidence | 硬件窗口 |
| T7.6 | Q62(INF6 强制) | 真 llama-server + pin 定 GGUF + 真整卡 recorded | T7.2 收口 + 硬件 |
| ~~T4.3~~ | Q34/Q41 + **Q44 定稿** | ~~Scope C ClusterIP 分配 + L4 承载; flannel host-gw/multi-node e2e F6+~~ **S51 已收口**(§11): ClusterIP 分配面(apiserver `--service-cidr`)+ Router VIP 承载面(lo 别名)+ flannel host-gw F6a-F6d 实证; F7/F8 两节点跨机为 opt-in 实机证据面(环境门控 `FLANNEL_E2E_REMOTE_NODE`); ST1-ST10b 11/0 | 无 |
| ~~T4.4~~ | Q59 边界 | ~~netpol supported-subset + allow/deny e2e~~ **S52 已收口**(§12): Q64 netpol 上游 1:1 类型 + discovery 注册(golden G31 锁步)+ 子集准入 422 + in-tree iptables 执行面(`INIT-PRO-NPOL-*` 幂等重写); netpol-e2e NP0-NP4 12/12 | 无 |
| ~~T4.5~~ | Q31 对齐 | ~~注册/心跳硬化 + kubelet↔server 代理隧道(exec/logs 经 apiserver)~~ **S52 已收口**(§12): Q65 agent-dialed 反向中继隧道(register/next/responses 长轮询), 直连优先、仅 transport 错误回退, Q31 单请求/响应语义不重开; acceptance-2node 16/16 两轮 | 无 |
| T1.3 | **Q47 定稿**(含 Q11 修订注记) | T1.3a TLS+静态 token(auth-e2e A1-A6)→ T1.3b RBAC supported-subset | ~~Q47 LOCKED~~ **S49 已定稿** |
| T3.3 | 依赖 T1.3 | bootstrap/证书/token 轮转 e2e | T1.3 done |
| ~~T3.4~~ | Q18(Lease+CAS)+ Q33(etcd-gRPC client 唯一消费者) | ~~多 server 选主 + failover e2e~~ **abandoned (user-adjudicated, Q67 2026-12-02: 内网单租户试用口径; 54 → 53 可收口; 重开需新裁决)** | ~~T3.3 done~~ — |
| T4.10 | Q46 供给前置 | hostPath + 经 bound PV 的 PVC 消费, volumes e2e | T6.2 done |
| T5.5 | Q32 余量 + **Q38 P2-1 pin bump** | live informer/drain/shared-dict 等价/动态证书 + TLS serving e2e | 无(可并行) |
| T5.6 | Q28/Q41 余量 | SNI/TLS passthrough e2e | T5.5 done |
| T5.7 | Q4 | Router 平台配置变量面 | ~~T4.5 + T5.4(done)~~ **S52 后全满足**（T4.5 done 解锁, 仅余 T5.5 线排程序 S55→S56） |
| T6.1 | Q59 子集 | HelmChart auto-deploy 最小面 + e2e | T1.2/T3.1(done) |
| T6.2 | **Q45/Q46 定稿**; Q22 lazy-binding 由 T6.2b 封洞 | 内嵌 Cluster DNS + local-path provisioner/binder e2e; ~~metrics-server 按 Q59 决策~~ **S49 已弃置(§6)** | T6.1 + T4.3 |

## 3. 依赖 DAG(五条链, 可并行)

```
P0 链     T7.7 D7 ──► done(S49 收口, 无外部依赖)
硬件链    T4.15 HD ─► T7.2 GPU6 ─► T7.6 INF6   (node04 现场一次性收割, 浮动可插)
认证链    Q47定稿✓ ─► T1.3a ─► T1.3b ─► T3.3 ─► T3.4
网络链    Q44定稿✓ ─► T4.3余量✓ ─► T4.4✓ ;  T5.5 ─► T5.6 ;  T4.5✓ ─► T5.7(依赖全满足, 仅余 T5.5 线排程)
存储链    T6.1 ─► T6.2(Q45/Q46定稿) ─► T4.10
```

## 4. Sprint 排程(S50-S60)

每 sprint 统一携带: 全门禁绿、golden 扩充、三笔提交纪律(代码+测试/证据
脚本/SSOT 锁步)、文件上限(新 ≤400/迭代 ≤800)、红线零改、Q38 pin 不动
(唯一例外: S55 的 Q38 P2-1 openrusty pin bump, 届时以决策注记记录)、
SSOT lockstep(index + plan/*.md + decisions + CHANGELOG)。

| Sprint | 内容 | 出口判据 |
|---|---|---|
| ~~S49~~ P0 收口 | ~~T7.7 D7 + 强制硬化 + Q63 复核; S48 审计收口; Q47 定稿; T1.3a 开工~~ **已执行**(§7; T1.3a 按风险裁决 1 顺延 S50) | ~~T7.7 done; Q47 LOCKED; 审计归档~~ ✓ |
| ~~S50~~ 认证链 I | ~~T1.3a TLS+静态 token + T1.3b RBAC supported-subset~~ **已执行**(§10; 原排 auth-e2e A1-A6 实交付为 A1-A7) | ~~T1.3 → done; kubeconfig full parity 弃置记录(Q47)~~ ✓ |
| ~~S51~~ 网络链 I | ~~Q44 定稿 → T4.3 余量: Scope C ClusterIP 分配 + L4 承载(沿 Q57 折入 Router 权重面模式, 归属面定稿时裁定); flannel host-gw/multi-node F6+~~ **已执行**(§11; F7/F8 两节点跨机 host-gw 环境门控 SKIP——opt-in 实机证据面, 非顺延) | ~~T4.3 → done; Q44 LOCKED~~ ✓ |
| **S52** 网络链 II | T4.4 netpol(Q59 子集, allow/deny e2e)+ T4.5 代理隧道(Q31 对齐) | T4.4、T4.5 → done(解锁 T5.7) |
| **S53** 存储/addon 链 | T6.1 HelmChart auto-deploy 最小面; Q45/Q46 定稿 → T6.2a 内嵌 Cluster DNS + T6.2b local-path provisioner/binder(**封 Q22 lazy-binding 洞**) | T6.1、T6.2 → done; Q45/Q46 LOCKED |
| **S54** 卷消费 | T4.10 hostPath + PVC(bound PV 解析, 依赖 T6.2b) volumes e2e | T4.10 → done |
| **S55** Router 链 I | T5.5: Q38 P2-1 openrusty pin bump + gateway_config 前向适配; live informer/drain/shared-dict/动态证书 + TLS opt-in e2e(golden 增 TLS 基线) | T5.5 → done |
| **S56** Router 链 II | T5.6 余量 SNI/TLS passthrough + T5.7 Router 平台配置变量 | T5.6、T5.7 → done |
| **S57**(浮动) 硬件收割 | node04 现场: HD(T4.15)→ GPU6(T7.2)→ INF6(T7.6), runbook 驱动全程录像/记录 | 三 TODO → done; 窗口一到即可提前, 最晚不迟于 S59 |
| **S58** 认证链 II | T3.3 bootstrap/证书/token 轮转(建在 T1.3a 之上) | T3.3 → done |
| **S59** (Q67 修订) 试用收口 | ~~T3.4 HA 多 server~~ **abandoned (Q67)** → trial 收尾: tag `v0.3.0-trial` + all-gates/soak 证据 + 发布说明 | 53/53 口径收口 |
| **S60** 终局清算 | 54/54 核对; deferral 台账终审; done 卡内 deferred 子项清算(T4.8 命名端口、T4.9 capacity/eviction——收口或 Q59 弃置); user-owned README/README_zh/CLI-about 刷新签收; 冷机全门禁 + SSOT 零漂移审计 + 决算 CHANGELOG | §0 六条全勾 |

## 5. 风险与裁决点(按序拍板, 均不阻塞开工)

1. ~~S49 过载风险~~: 已按本表优先级执行——T1.3a 降级 S50, 其余三项 S49 硬承诺已兑现。
2. **node04 硬件窗口**是 3 个 TODO 的唯一日历依赖; 若窗口晚于 S59, S60 顺延, 不阻塞纯软件链。
3. **T3.4 是最大单体切片**(etcd-gRPC client + 集群); 若现场判定量级超限, 备选是按 Q59 记录「HA 显式延期」决策——但这与 TODO 卡冲突, 需用户裁决, 不得默认弃置。
4. ~~Q47 客户端选型~~: **S49 已拍板**(rustls 直依赖, 与 openrusty TLS 面解耦; 详见 Q47 定稿文本)。
5. Q44 的 Scope C 与 Q57 权重折入模式的交互在定稿时一并裁定(ClusterIP 分配面归 apiserver 还是 Router)。

## 6. Deferral 台账(裁决点 3 的「收口或显式弃置」二选一)

| 项 | 来源 | 处置 | 状态 |
|---|---|---|---|
| metrics-server addon | T6.2/S48 backlog | **显式弃置**: 前向支持子集外(Q59 S49 注记); HPA/`kubectl top` 若成为目标生态负载, 按 Q59 addition path 重入 | **closed (S49)** |
| kubeconfig 完整 parity | Q47 草案 | 显式弃置: T1.3a 起步仅 server/CA/token 三字段 | closed (随 Q47 定稿) |
| protobuf wire、动态 CRD 注册、admission、aggregation、全量 RBAC | Q59 | 显式弃置(Q59 原文); **S50 T1.3b supported-subset RBAC 已落**(四 wire 类型 + 授权中间件 + bootstrap)，全量 RBAC 仍在子集外 | standing |
| T4.15/T7.2/T7.6 真硬件证据 | Q60/Q61/Q62 | **收口中**: node04 窗口收割(S57, 最晚 S59) | open |
| T4.8 命名端口、T4.9 capacity/eviction 子项 | done 卡内 deferred | S60 终审: 收口或 Q59 弃置 | open |
| Router TLS/SNI 余量 | T5.5/T5.6 | **收口中**: host-gw 已 S51 落地(F6a-F6d 实证; F7/F8 两节点跨机为 opt-in 实机证据面, 环境门控 `FLANNEL_E2E_REMOTE_NODE`); 剩余 TLS/SNI (S55/S56); ~~netpol~~ **T4.4 S52 已收口**(Q64) | open |
| HA 多 server | T3.4 | **abandoned (user-adjudicated, Q67 2026-12-02)**: 试用口径不上 HA, 备份/升级边界见 `docs/trial-deploy-baseline.md`; 重开需新裁决 | closed (Q67) |

## 7. S49 执行记录 (2026-11-21)

**T7.7 → done(Q63 收口)。** 交付:
- **D7 opencode 进程内 tool-dispatch seam**: 新 staged binary `agent-runner`
  (`crates/agent` `[[bin]]`, 以库形式内嵌 opencoder-session; **永不**链入
  init-pro 多调用二进制——Q36 D1 libsql 防线, `cargo tree` 复核)。hardened
  attempt 的容器 argv 由 opencode CLI 改为 `/runner/agent-runner --workdir
  /workspace --policy … --audit … --attempt …`; `runner_gate::wrap_registry`
  以 `GatedTool` 包裹**全部** registry 条目(含 hallucinated 名与 `mcp__*`),
  每次分发过 `api::agent_policy::gate` — 拒绝即确定性 denial 字符串 +
  `denial_audit` JSONL(无 secret, advisory); 子代理经 execute.rs 的
  registry 逐字传递继承**同一** gate(Q63 verbatim inheritance); 广告面强制
  `ToolFilter::Allow(policy 子集)`(config/--agent 覆盖抵抗)。
- **节点级强制硬化开关**: `--agent-require-sandbox`
  (`INIT_PRO_AGENT_REQUIRE_SANDBOX`, 蕴含启用沙箱面)。开启后无
  `spec.sandbox` 的 Agent → `Pending/Ready=False/SandboxRequired`, **永不**
  落 legacy 直跑(封掉 S48 敞口)。
- **Q63 逐条款复核**: §8 表; 唯一注记项 = 真 provider 流量桥(broker op 协议
  ↔ OpenAI HTTP)仍为 stub 级证据——fresh netns 下直接出网物理不可能
  (fail-closed), 缺口是可用性而非遏制。
- **S48 审计收口**: 差距清单 C 类零无主项(§6 台账即审计产物, 每项有 TODO 卡
  或 Q 码归宿); metrics-server 按 Q59 **显式弃置**; backlog 归档入 §6。
- **Q47 定稿 LOCKED**(客户端选型 rustls 直依赖, 见 decisions.md)。
- **顺延**: T1.3a → S50(风险裁决 1, S49 容量让位 P0)。
- **门禁**: build ✓; workspace tests **1375/0**; clippy -D warnings 0;
  golden **68/68**; sandbox-e2e **23/23**(SA1-SA8, 特权真跑); flag-parity
  **27/27**; Q36 D1 复核通过。

## 8. Q63 逐条款复核表 (S49)

| Q63 条款 | 落点 | 证据 |
|---|---|---|
| 中央 default-deny action gate | `agent_policy::effective/gate` + `runner_gate::GatedTool` 运行时调用 | SA8b/c, 单测 |
| 只收窄/subagent 逐字继承 | `effective()` 求交 + `inherit()`; 子会话 registry 逐字继承 wrapped map | agent_policy_tests, runner_gate_tests |
| 所有 tool/dispatch 入口 | wrap_registry 覆盖 9 内置 + mcp__ 前缀 + hallucinated 名(Custom 类, 永不豁免); `task` spawn 入口 = 广告面剔除, 强制 spawn 落入全 gate + cgroup 限界子代 | SA8f, runner_gate_tests |
| 确定 denial + audit | gate 拒绝 → 固定字符串 + denial_audit JSONL(无 secret) | SA8b audit 形状断言 |
| Linux 隔离(私有 rootfs/fresh netns/非 root/no_new_privs/空 caps/强制 limits) | S48 已落(nsrun/engine, caps=0); S49 不变 | SA2/SA4(复跑) |
| descendant 清理 | S48 四路 teardown; S48 不变 | SA4 |
| per-attempt broker、凭证只在上游 | S48 已落; env 封闭集不变(policy/audit 走 argv) | SA3(复跑), SA5 |
| hardened 不可用 → Pending/Failed, 禁 fallback | select_sandbox fail-closed + **新增** RequiredRefused(节点强制硬化) | SA6, **SA7(新)** |
| mediation-only 不得关卡 | D7 后每分发入口均进程内强制——非 mediation-only | SA8 |
| 有限 supersede(Q35/Q37 历史) | legacy T7.1 路径原样保留; 仅 sandboxed 路径封闭 env | agent-exec-e2e 回归 |

## 9. S49 后剩余链状态

- 认证链: Q47✓ → S50 T1.3a/b ✓(**done**) → S58 T3.3 → ~~S59 T3.4~~ (abandoned, Q67)。
- 网络链: S51 Q44+T4.3 ✓(**done**) → S52 T4.4/T4.5 ✓(**done**, Q64/Q65); S55 T5.5 → S56 T5.6/T5.7(T5.7 依赖已全满足, 仅余 T5.5 线排程)。
- 存储链: S53 T6.1/T6.2 → S54 T4.10。
- 硬件链: S57(浮动) T4.15/T7.2/T7.6。
- 计数: **43 done / 4 in-progress / 7 not-started**(S52 后; §11 时点为
  41/4/9)。

## 10. S50 执行记录 (2026-11-21)

- **T1.3a TLS + 静态 token (Q47)**: rcgen 0.13.2 自签 CA/serving
  cert (`--tls-san` 追加 SAN); `--token-file` kubeadm CSV
  (`token,user,uid,"groups"`) wired，**fail-closed** (坏路径/畸形 →
  server 拒绝起播 rc=1，`refusing to serve unauthenticated`); CA 落盘
  `<data-dir>/server/tls/server-ca.crt`; kubectl https 单 rustls 栈
  (ring provider)，仅信任 kubeconfig `certificate-authority` (无 CA
  的 https 硬错误)，kubeconfig server/CA/token 三字段 + server 优先
  级链 (flag > env > kubeconfig > default)。
- **T1.3b RBAC supported-subset (Q59)**: 四 wire 类型 + 授权中间件
  (verb/resource/group/namespace/name 属性 + 非资源 URL) +
  cluster-admin/system:node bootstrap; RBAC 组与 ServiceAccount 仅
  `--token-file` armed 时入 discovery — 默认姿态 G02/G03 字节 pin
  不变 (G112 交叉断言)。
- **P3 透传**: agent `--token`/`INIT_PRO_TOKEN` → kubelet
  `HttpJson` 单一 chokepoint 注 Authorization (request+watch) +
  AgentRunnerConfig.server_token + flanneld 生成 kubeconfig +
  flannel_keeper 带 token。
- **留白记录**: kubeconfig 完整 parity (Q47，§6 closed); x509 客户端
  证书/bootstrap token 轮转/webhook seam/`auth can-i` = Q59 子集外
  (§6 standing)。
- **回归修复**: serve 重写曾丢就绪日志行 `discovery listening` 子串
  (golden/e2e 起播判据)，308965b 修复 (字段扩充下保子串)。
- **门禁**: build ✓; workspace tests **1404/0** (S49: 1375); clippy
  -D warnings 0; golden **75/75** (+G107-G113; 6 SKIP = 无 vendor
  bundle/宿主 cni0 预存); auth-e2e **7/7**; sandbox-e2e **23/23**;
  flag-parity **28/28**; all-gates 全绿。

## 11. S51 执行记录 (2026-11-22)

**T4.3 → done(Q44 定稿即交付, 网络链 I 收口)。** 排程对照: 原排「Q44
定稿 → Scope C ClusterIP 分配 + L4 承载 + flannel host-gw/multi-node
F6+」**全部交付**, 无顺延——F7/F8 两节点跨机 host-gw 为环境门控 SKIP
(`FLANNEL_E2E_REMOTE_NODE`/`FLANNEL_E2E_REMOTE_BIN`/`FLANNEL_E2E_
REMOTE_DD`, 缺失/不可达 → SKIP 不 FAIL, 实机 acceptance-2node 先例),
是 opt-in 实机证据面而非顺延项。交付:

- **分配面归 apiserver (Q44)**: `crates/apiserver/src/service_ip.rs`
  (290L) + `service_ip_tests.rs` (248L); `--service-cidr` 从 noop 转
  wired (**server only**, S50 `wired_for_server` 先例), 默认
  10.43.0.0/16, 畸形 CIDR = server 启动 fatal fail-closed; in-CIDR
  顺序分配 + 去重, 显式 `spec.clusterIP` 尊重 (out-of-CIDR → 422),
  冲突 → CAS 自愈 (乐观重读 + 409 重试), headless 保持 None (留
  T6.2a); `collection.rs` create 路径 `prepare_clusterip` +
  `heal_clusterip_collision`。
- **承载面归 Router (Q44)**: `crates/router/src/clusterip.rs` (302L) +
  `clusterip_tests.rs` (117L), 仿 `nodeport.rs` —— 每 ClusterIP
  Service port 一个 openrusty reverse-proxy listener (TCP only), ready
  Endpoints 上游, Q57 TrafficSplit per-endpoint 折叠权重复用 (与
  NodePort 面同折叠), plane enable 旗标门控; headless/ExternalName
  不分 VIP 不监听。
- **bind = 回环别名**: `crates/router/src/vip.rs` (132L) —— `ip addr
  add VIP/32 dev lo` (klipper/k3s 先例), 幂等 (容忍 EEXIST), drain
  全量清理; 接线 `cli/runtime_server.rs` (plane spawn + 3-tuple
  drain) 与 `cli/runtime.rs` (clusterip 面先于 nodeport drain)。
  **single-node VIP scope** 记录在案: 跨节点 ClusterIP 可达性不主张。
- **flannel host-gw 后端**: F6a-F6d 实证 (net-conf.json body ==
  host-gw + 10.42.0.0/16; node 注解 backend-type=host-gw 带 podCIDR;
  subnet.env FLANNEL_NETWORK=10.42.0.0; host route 10.42.0.0/24 dev
  cni0)。
- **D0 authz 拆分**: `authz.rs` 412→305L (拆出 `authz_tests.rs`
  110L), 无行为变化。
- **D7 conditions-merge 债务收口**: `api/src/patch.rs`
  `kubernetes_defaults()` 增 `status/conditions → type` strategic-merge
  key (按 type list merge, k8s 语义); `cli/src/flannel_keeper.rs` 改
  `HttpJson::patch_json_strategic` PATCH `/api/v1/nodes/{name}/status`
  单写 NetworkUnavailable 条件 (不再整体替换 clobber 他方条件)。
- **servicelb.rs 死文件更正**: 删除 `router/src/servicelb.rs` (432L) ——
  从未在 `router/src/lib.rs` 声明, 从未编译入 plane, 其测试从未运行;
  L4 实际由 NodePort 面承载 (Q28/Q41)——更正 Sprint 35 CHANGELOG 的
  文件级归属 (announce 控制器 + nodeport LB admission 为真, Q41 有效)。
- **门禁**: build ✓; workspace tests **1433/0** (S50: 1404); clippy
  -D warnings 0; `cargo fmt -p` 干净 (link_repos 已物化, 不用
  `--all`); golden **75/75**; service-traffic-e2e **ST1-ST10b 11/0**
  (ST7 分配面 / ST8 VIP dataplane / ST9 drain 零残留 / ST10+ST10b
  TrafficSplit 折叠 + 503-收敛); flannel-e2e **10/0** (F1-F6d 全绿,
  F7/F8 门控 SKIP, F9 informational); flag-parity **29/29** (+t79-
  service-cidr); 跑后卫生复核: 无 10.43 lo 别名残留、无 init-pro
  进程、无 flannel.1/cni0 链路、e2e 临时目录清理。
- 计数: **41 done / 4 in-progress / 9 not-started**。
- **Q44 定稿 LOCKED** (2026-11-22 定稿即交付, decisions.md; Q28 原文加
  `Superseded (Sprint 51)` 注记, 仅限 ClusterIP-deferred 语义)。

## 12. S52 执行记录 (2026-11-22)

**T4.4、T4.5 → done(网络链 II 收口, Q64/Q65 定稿即交付)。** 排程对照:
原排「T4.4 netpol(Q59 子集) + T4.5 代理隧道(Q31 对齐)」**全部交付**,
无顺延; 顺带 D0(T4.3 Scope C 后续: Service 写路径校验)与 S51 审查债
微更正(drain 顺序: nodeport 面先于 clusterip, 对齐 `runtime.rs` 实际,
c859072)。commits: c859072(审查债) + 855cb68(代码) + e0f76ef(证据门)。
交付:

- **T4.4 API 面 (Q64)**: 上游 1:1 手写 `networking.k8s.io/v1`
  NetworkPolicy 类型(`api/src/networking/network_policy.rs` 196L +
  `network_policy_rules.rs` 365L) + discovery 注册——golden **G31 字节
  锁步变更**(fixture+断言+注册同 commit 原子落地, T0.6 合并门纪律);
  子集准入 422(SCTP/命名端口/非法 peer 混排); LabelSelector 匹配委托
  `api::label_selector_matches`。
- **T4.4 执行面 (Q64)**: `cli/src/netpol_keeper.rs`(5s 全量重生成
  LIST 循环) + `netpol_compile.rs`(纯函数编译) + `netpol_cidr.rs`
  (ipBlock cidr+except 减法) + `netpol_iptables.rs`(数据面 = in-tree
  iptables shell: `INIT-PRO-NPOL-FWD` FORWARD pos-1 分发链 + per-pod
  `{I,E}<12hex>` 链, conntrack ACCEPT + 终端 REJECT, 单次
  `iptables-restore --noflush` 幂等重写 + 陈链剪枝, LIST 失败降级
  WARN 停最后好程序, teardown 零残留; trafficmngr 评估后弃——flannel
  masq 整形非任意策略程序, 钉定树不动); Q52 builtin 节点/hostNetwork
  Pod 永不 policing; `--disable-network-policy`(agent 默认开, server
  accept-noop-warn, parity t80)。
- **T4.5 隧道 (Q65)**: `apiserver/src/tunnel_{registry,wire,http}.rs`
  (park=活性+代际守卫+死泊自愈, `RELAY_TIMEOUT_SLA`=10s; register/
  next 长轮询 25s/responses, JSON-only Q10 + agent Q47 token) +
  `cli/src/tunnel_dialer.rs`(默认开, 退避 1s→15s, 客户端帽 35s>
  server 25s, 重注册 SLA ≤30s, `--disable-proxy-tunnel` t81) +
  `common/src/b64.rs`; `kubelet_hop` 缝 = 直连优先、仅 transport 错误
  回退、502 形状对齐(Q31 客户端透明); `--node-ip` 未设改
  `kubelet/src/config.rs::detect_outbound_ip` 出向探测(node2 不再
  广告 127.0.0.1)。
- **D0 Service 写路径校验 (Q44 后续)**: `apiserver/src/service_ip.rs`
  `validate_on_write` 不可变或默认语义(显式改 clusterIP/nodePort →
  422; 省略 → 从存量默认回填; unset-old → 复用 create 判定 + VIP:port
  跨 Service 冲突); 挂接 `item.rs` do_replace/do_patch + `apply.rs`
  do_apply; CAS 409 优先于 admission 422; `item_http.rs` 拆分守文件
  上限; +22 测试。集成期 golden **G38 两处修正**: put-stale
  409-before-422 次序 + put-fresh omitted-clusterIP 默认回填。
- **环境脚注(环境卫生, 非产品缺陷)**: netpol 链 host-global, 遗留
  k3as-agent 验收部署与本轮 agent 同 host 覆写共享链(一 host 一 agent
  姿态, Q64 Consequences 记录在案); 本地 k3as-agent unit 留 stopped,
  远端 node02 部署不动。
- **门禁**: build ✓; workspace tests **1488/0** (S51: 1433); clippy
  -D warnings 0; golden **97/0** (SKIP g24 = registry 不可达, 环境门控
  Q25); netpol-e2e **NP0-NP4 12/12**(append all-gates gate-8);
  acceptance-2node **16/16 两轮**(T1 中继 exec 穿 INPUT DROP / T2 重连
  SLA / T3 disable 回归); flag-parity **31/31**(+t80/t81);
  flannel-e2e **10/10**(共享 `runtime.rs` drain 路径, 无回归)。
- 计数: **43 done / 4 in-progress / 7 not-started**。
- **Q64/Q65 定稿 LOCKED** (2026-11-22 定稿即交付, decisions.md; Q31 增
  S52 对齐注记——中继只换传输, 单请求/响应语义不重开)。

## 13. S53 执行记录 (2026-11-25)

**评审修复批 I（P1-①②⑤⑥, Q64/Q65 面加固, counts 不变 43/4/7）**:
S52 收口后的边界执行评审批次 1 落地——① `do_patch` 补
`api::validate::admit`（四写路径准入单点闭合, SCTP merge-patch → 422,
netpol-e2e NP1 增 PATCH 门）+ netpol 编译器未知 protocol fail-closed
skip；② 隧道 `PendingGuard` 取消清理（Q65 补记在案, decisions.md）；
⑤ iptables exec 5s `EXEC_TIMEOUT` + keeper drain 10s 有界；⑥ §2/§6
对账（本文件, commit 31a3229）。门禁: tests **1491/0**, golden
**75/0**, parity **31/31**, clippy 0（all-gates 代码面全绿）。

**waived（Q68 2026-12-02; 原文「待条件（评审上线条件, 未消）」同日修订）**:
netpol-e2e NP0-NP4 完整证据在本宿主被在役 node04 租户 agent 环境性
阻塞（host-global `INIT-PRO-NPOL-*` 归属冲突 + cni0 被占, Q64 一
host 一 agent）; 真机 API 面验证已补偿（CREATE 201 / SCTP PATCH 422 /
存量不变 / 合法 PATCH 200）, **完整电池补跑经用户裁决豁免（waived
SKIP, 不阻断 `v0.3.0-trial`; 同批豁免 R7/F7-F8/acceptance-2node）**,
真实证据义务转记 Gate 2 已知缺口。
P1-③（park 身份绑定）/ P1-④（`nodePort:0`）进 S53 主体批; ①③ 过门后触发聚焦外部审计（隧道中继 + netpol 准入）。

**主体批（P1-③④, 2026-11-25 同日续批, counts 仍 43/4/7）**: P1-③ 隧道
park 身份绑定落地（Q65 决策修订 41435ea 先行——register ack 增轮换
parkToken, next/responses 以 query 携带并在 park/complete 同一临界区内
原子验证, 缺失/不匹配 401 fail-closed 无 absent 容忍, `tests/
tunnel_auth.rs` 9 项 wire 级劫持拒绝矩阵, +14 测试）; P1-④
nodePort:0=unspecified 落地（Q44 补记在案——create 自动分配/update 保留,
golden 无钉死, +4 测试）。commits f63be2e/5cade90; 门禁 tests **1509/0**,
golden 75/0, parity 31/31, clippy 0。①③ 已落地过门——**聚焦外部审计
（隧道中继面 + netpol 准入面）进入可排期状态**; 批次 3 P2 寄存器为唯一
未落批。领域 e2e 补跑条件不变（干净宿主或 node04 维护窗口, 见上）。

## 14. 非 sprint follow-up 执行记录 (2026-11-28; 无 S 编号; counts 不变 43/4/7)

**范围 (六项; 不改用户面契约、不翻 TODO 状态、不新增 Q, decisions.md 仅在
Q56/Q63 末尾追加 as-built 注记; 另登记同日最终代码 1200 s soak, 见本节末)**:
- **Q63 D8 provider 桥 (T7.7)** — §7 唯一注记项「真 provider 流量桥 (broker op
  协议 ↔ HTTP) 仍 stub 级」**收口**: hardened `agent-runner` 的唯一 provider
  路径 = per-attempt Unix socket 上的 `{"op","payload"}` 帧 (`crates/agent`
  `broker_client.rs`/`broker_decode.rs`), 节点侧 broker (`agent_broker.rs` +
  `agent_broker_http.rs`) 翻成 loopback 上游 HTTP 调用、凭证只注入上游; runner
  在读 workspace config 之前检查 `INIT_PRO_AGENT_BROKER`, 缺失 exit 7, 无直连
  回退; 出网的 broker 自身只服务 operator allowlist ∩ Agent 有效
  `providerOperations`; 上游 authority 仅 loopback IP 字面量或精确 `localhost`;
  socket 名按 `sun_path` 预算缩短但保 uid 尾缀。配套 staging: runner 的
  interpreter + `DT_NEEDED` 闭包 (`agent_sandbox_elf.rs`) 与实际执行的策略
  (0444) 进 attempt 私有 rootfs; 工作区 `.init-pro` 按攻击者可控面处理
  (`agent_sandbox_workspace.rs`: `O_NOFOLLOW`/`create_new`/fd `fchmod`,
  symlink/FIFO 不能重定向或挂住节点)。**边界不变**: 上游 loopback-only 是本片
  姿态, 真实远端 provider 需节点侧 egress 代理 (未做); 修复面是可用性, 不是
  新的遏制承诺。证据 sandbox-e2e **SA9a–SA9h** (a5 真 runner + broker, a6
  无 broker 节点), v4 隔离跑 **37/0**。
- **apiserver PATCH 冲突重放 (T1.2)** — 2026-11-27 评审登记的「merge-patch
  并发 409, 待裁决是否补有界重试」落地: 无显式 RV 前置条件且可安全重放的
  patch 在 CAS Conflict 后 GET 重放, 上限 5 (`patch_conflict.rs`); 显式 RV /
  SSA / 不可重放语义 CAS Conflict 时直接返回 409、不自动重放 (前置条件匹配
  则正常写入); JSON Patch `test` 对投影后的
  `current.mod_revision`; 非法 RV → 400。不新增 Q (Q10/Q59 不变)。
- **controllers informer 锚点 + per-owner-kind GC 权威 (T3.1)** —
  `watch_start(max_rev, cluster_rev) = max(max_rev, cluster_rev+1)` (静默
  前缀在 compaction 后不再自旋); dependent 只在**其 owner kind 的 cache**
  权威时回收 (`Caches::is_authoritative`, `ObjectStore::detached()`), 关闭的
  平面 (`--disable-pipeline` 下的 servicepipelines) 既不挡 GC 就绪门也不误删
  仍存活的 Build / canary; Embedded + RDB 重开两种回归。
- **T8.3 终态 Build 有界保留 + DL11** — 「Build 无 GC」落地为 newest-N (10,
  `pipeline/retention.rs`; active 不删, creationTimestamp→数值 RV→name —— 当前
  apiserver 不打 creationTimestamp, 实际回退到终态写入数值 RV 再按 name;
  paused/deleting/abort pipeline 跳过 sweep; 每趟最多 64, 搭普通 reconcile); DL11 converged 短路先于 active mirror
  (stray Holding Build 不再把 Promoted 回写 Building)。delivery-e2e DL1–DL11
  v4 全 PASS。
- **Agent 状态写回 (T7.1)** — F4 残余候选「`patch_if_changed` 先记后发」闭环:
  `PatchOutcome {Applied, Deduped, Failed}`, 仅 2xx 才记 `Written`;
  `RunnerMissing` 仅确认后 reported。F4 其余两项候选工单 (`killers` name 键
  竞态、写回缓存无淘汰) **未动**。同批 legacy runner 剥 `INIT_PRO_*` env。
- **e2e 加固** — agent-exec-e2e 四 agent 拓扑 (happy 120 s 有界预算 + G4
  专用 3 s executor), `KEEP_TMP` 继承 `KEEP_LOGS`; builtin-image `KEEP_LOGS`;
  登记册 310→**319** case id (SA9a–SA9h + DL11); **I6 仅诊断增强** (30 s
  bound 与 restartCount>=2 保留; MAX_RC2、双 Pod 状态、HTTP body、KEEP_LOGS)
  — **间歇根因未证明修复** (v4 一跑 PASS 不构成修复证据)。

**门禁 (隔离 all-gates v4; 非 sprint 的代码面证据, 与上面各 S 记录同口径)**:
`env --default-signal` + `unshare --net --mount --pid --fork --mount-proc`
(`rprivate`, `lo` + `dummy0`) 内跑 `scripts/all-gates.sh` — **不是**宿主网络;
日志 `/tmp/all-gates-final-isolated-v4.log`, gate 目录
`/tmp/init-pro-all-gates.iROhh1`。`RESULT: PASS`, **gates=11 rows=33 fails=0
skips=0** (gate 11 = SSOT lock-step `N/A (manual)`, 本条 + index/plan/
decisions 即其人工行); fmt ✓; build --locked ✓; workspace tests
**1859 passed / 0 failed / 0 ignored**; clippy -D warnings 0; unsafe-audit ✓;
engine-singlethread ✓; golden **97 条 OK 断言行 / 0 FAIL** (89 个 distinct
G id = 84 shard + G01–G05 harness; 断言行 ≠ id 数, 多腿用例逐腿一行;
`SKIP g24 sandbox smoke (registry unreachable)` 为未登记的 best-effort 检查,
G24 本身 OK); battery 22 行 (8.1–8.22) 全 PASS, 含 netpol **13/0**、
agent-exec **9/0** (S1-S2 + G1-G7)、sandbox **37/0**、builtin-hostroot
**32 条 OK 断言行** (24 个登记 case id; 断言行 ≠ case id)、inference-fake
IF1–IF8 (fake-scope); e2e-coverage 门禁 9 PASS
(**46 suites / 319 case ids**; BATTERY 22 对齐; 34 套件日志核对 + 0 skipped
suite) — 门禁 9 只证登记册 ↔ 日志 token 对齐 (SKIP token 也满足), 不自动核
G01–G05; flag-parity **32/32**。
**登记册审计口径 (人工; 按登记 case id 计, 不是 OK 行数)**: 319 = **300 个
登记 case id 有 OK 证据** —— battery **211** (22 行共 214 个 case id − R7/F7/F8
三个登记 SKIP) + golden shard **84** + gate 级 **G01–G05 共 5** —— + **3 登记
SKIP** (R7 `crictl not on PATH`; F7/F8 无 `FLANNEL_E2E_REMOTE_NODE`) + **16
acceptance-2node manual 未执行**。

**最终代码 1200 s 高强度 soak (2026-11-28 20:05 收尾; 诊断档, 不关 RSS)**:
最终工作树二进制在与 v4 相同的隔离方式内跑 `scripts/soak-e2e.sh` ——
`env --default-signal` + `unshare --net --mount --pid --fork --mount-proc`
(`rprivate`, `lo` + `dummy0`, 同 v4 的网络准备); `SOAK_SECONDS=1200
SOAK_ITER_SLEEP=0.02 SOAK_WATCH=1`, 外层 `timeout 25m`; 权威日志
`/tmp/soak-final-code-1200.log` (头行 `script=da0da2a` = HEAD, soak 脚本未改;
宿主本地)。**`PASS soak-e2e (7 checks, 1203s)`, SK1–SK7 全过**: SK1 boot
(rdb:// + registry /v2/ + servicepipelines CRD); SK2 **3761 轮, ERRS=0**, 251
次 bump → **10 个 Build children** (retention 生效), 无同 tag 多 child, last
tag = observed tag = **b3751**; SK3 RSS **67M 首 / 140M 峰 / 140M 末** (界
首+160M; 40 样本 / 30 s 间隔单调抬升, 未见 flush 回落谷); SK4 fd **26 → 26**;
SK5 threads **52 → 52**; SK6 SIGTERM → exit 0 in 0 s; SK7 重启后 soak-keeper
保留、registry newest-10 标签 + keep b1、`observedTag=b3751`。吞吐 ≈3.1 轮/s
(`SOAK_WATCH=1` 每 10 轮一次 2 s watch drain), **不可与历史 `SOAK_WATCH=0`
hammer 跑 (≈13 轮/s) 的轮数/RSS 峰值直接对比**; ERRS=0 不构成 hammer 级 409
重放的同等压力证据。运行后: supervisor/server PID 均退出, 无测试所属
init-pro/agent-runner/fake-openai/soak 进程与测试挂载残留, 仅剩宿主既有
node04 agent, `cni0` 仍 10.244.0.1/24。**定性**: 0.02 s pacing 是高强度诊断
档; 本 PASS **不冒充 10800 s 常速证据、不关闭 RSS OPEN** (仍需 10800 s 常速
复验 + heap profile)。全文登记见 CHANGELOG 同日条目。

**不随本条变化的未决项**: (1) **10800 s RSS 缺陷 OPEN** (6/7, SK3 峰值超界,
需 heap profile); v4 的 soak-e2e 行只是 45 s battery 档 smoke; 上段 1200 s
高强度 soak PASS 7/7 是诊断档证据, **不关闭** 10800 s 缺陷 (仍需 10800 s
常速复验 + heap profile)。(2) F7/F8 两节点 host-gw 从未真跑 (需远端节点)。(3) R7 SKIP → 无真实
CRI PullImage 成功证据。(4) I6 间歇根因未证明修复。(5) T4.15/T7.2/T7.6 真硬件
证据债 (§6) 不变, 无 INF6/真 GPU。(6) acceptance-2node 16 项 manual 未执行。
(7) user-owned README/CLI-about 前置 Q32 文案漂移不动 (§0 第 5 条的签收项)。

## 15. 非 sprint post-review follow-up 执行记录 (2026-11-29; 无 S 编号; counts 不变 43/4/7)

**范围 (对 §14 批的追加审阅; 不改用户面契约、不翻 TODO 状态、不新增 Q,
decisions.md 仅在 Q56/Q63 末尾追加 as-built 注记)**。§14 登记的 v4 all-gates
(11/33/0, workspace 1859) 与 1200 s 高强度 soak (7/7, 3761 轮, ERRS=0, RSS
67→140M, 0.02 s 诊断 pacing) 均为**追加审阅修复前**的代码面证据; 本节的 v6 /
独立 R7 / r3 才是 (2026-11-28 批) 修复后代码面 —— 相对 §16 的 R1/G61 轮仍是
**修改前**代码面。
- **Q63 hardened readiness 按 record 路由 (T7.7)** — `agents.rs` run-loop 门从
  「只看 legacy `cfg.runner_bin`」改为 legacy runner **或** `hardened_stack_ready`
  (sandbox config + hardened agent-runner); `RunnerMissing` 快捷路径改为按 record
  判定 (`hardened_branch_owns`: 非空 `spec.sandbox` —— malformed 亦算 —— 或
  mandating 节点)。无任何 runner 的 plain 节点上的 `spec.sandbox` Agent →
  `Pending/SandboxUnavailable` (不再是指向错误旋钮的 `RunnerMissing`);
  mandating 节点上的无 sandbox legacy Agent → `Pending/SandboxRequired`;
  malformed sandbox → `SandboxSpecInvalid`; 普通 legacy 不变。
  `session_id_from_stderr` (legacy/hardened 共用) 仅接受 `[A-Za-z0-9_.-]{1,64}`,
  非法即无 session id。`INIT_PRO_AGENT_BROKER_*` 部分配置仍 fail-closed
  (broker disabled), 但 warn 一次且只列缺失变量名、不记值。sandbox-e2e harness
  对每个 agent 定向 `env -u` 整族 `INIT_PRO_AGENT_*`; 新节点 a7 (无 legacy/
  hardened runner、无 sandbox config) 承载 SA6 premise; SA5/SA9e canary 扩到
  Agent status + server.log。**38/0** (v6; 登记 case id 不变 319)。
- **Q56 `plan::history_key` 兜底 (T8.3)** — 四元组 creationTimestamp → 数值 RV
  → name → 原始 RV 字符串; 非数值 RV 不再退化为同键; promote (`latest_build_for_tag`)
  与 retention 共用。
- **测试夹具加固 (无平台语义变化)** — `nfs_mount.rs` 仅 `mod tests` (原子
  `create_dir` 认领 + preexisting candidate 跳过测试); golden G23 extender stub /
  G30 follow client 收尾 `kill -KILL` + `wait`, G26/G30 API pod-gone 后有界
  CRI 收敛等待 —— 断言与超时均未放宽。

**门禁 (隔离 all-gates v6, 修复后工作树, 非提交)**: 日志
`/tmp/all-gates-post-review-final-v6.log`, gate 目录 `/tmp/init-pro-all-gates.wIEcQ4/`,
07:49:48 → 08:12:29 (rc=0 / r7rc=0), lo+dummy0 隔离 netns。`RESULT: PASS`,
**gates=11 rows=33 fails=0 skips=0**: fmt ✓; build --locked ✓; workspace
**1872/0/0**; clippy 0; unsafe-audit ✓; engine-singlethread ✓; golden **97 条 OK
断言行 / 0 FAIL** (89 个 distinct G id; `SKIP g24 sandbox smoke` 仍是未登记
best-effort, G24 本身 OK); battery 22 行全 PASS —— registry 7 OK + SKIP R7
(battery 内), delivery DL1–DL11, agent-exec, **sandbox 38/0**, builtin-hostroot,
flannel SKIP F7/F8, auth, soak 45 s 档 (35 轮 ERRS=0, RSS 66/72/72M, fd 26→26,
threads 43→43, observedTag=b31; gate smoke); 门禁 9 PASS (46 suites / 319
case id; 35 covered / 2 weak-only / 6 exempt / 0 uncovered; 34 套件日志核对,
0 skipped suite); parity 32/32; SSOT 手动。登记册审计口径不变: 319 = 300 个
登记 case id 有 OK 证据 + 3 登记 SKIP (R7、F7/F8) + 16 acceptance-2node manual。
**证据溯源**: 源码指纹前后 `eeb5636e9e887c8ce0bdb902bf2e3c51745cc82f273bd6945a52ed1bfacdbd80`
(before 07:31:16 / after 08:12:29)。**非全程清洁**: 宿主 env-monitor 46 窗口中
08:09:50 一个窗口有外部 `cargo check -p opencoder-tui --tests` (SQLite 0);
门禁断言全绿, 但 v6 不是「全程无并行负载」的长稳/时序证明。

**独立 R7 (真实 CRI pull)**: `/tmp/registry-e2e-r7-final.log` (07:41:47 →
07:41:48, rc=0) **8 passed / 0 failed / 0 skipped**, `crictl pull
127.0.0.1:59555/e2e/demo:v3` 走系统 containerd socket (不触 node04 agent /
CNI / node02)。补上 §14「R7 SKIP → 无真实 CRI PullImage 成功证据」缺口 (单次);
battery 内 R7 仍 SKIP。

**10800 s 常速 soak r3 (跑满但受污染, 整体 FAIL, 仅诊断, 不是验收)**:
`/tmp/soak-post-review-10800-r3.log` —— `SOAK_SECONDS=10800`, 30 s 采样,
默认 pacing 1 s / `SOAK_WATCH=1` / 默认 allocator / RSS bound 160,
`script=da0da2a`, lo+dummy0 隔离 netns; 10:05:43 → 13:06:45, rc=1,
`FAIL soak-e2e (7 checks, 10861s)`。污染: 首个/末个记录宿主外部编译的监控窗口
10:06:43/13:06:38 (中间有清洁窗口), env-monitor 327 窗口中 139 个有 cargo/rustc
(SQLite 0), 结束 load 84.50/117.74/167.02; r1 (08:17:56, 420 s) / r2 (08:59:14,
3030 s) 观测到外部编译后主动 ABORT (rc=143, 仅诊断)。结果: SK1 PASS; **SK2 FAIL**
6369 轮 (界 5400) / ERRS=208 / bumps 425 / 10 Build children / 无同 tag 多 child /
last=observed=b6361 (`delete soak-cm-5985 -> 000`、`create -> 000`、级联
`patch -> 404`; **不在污染下归因**); SK3 PASS 但不关闭 RSS (49M 首 / 113M 峰 /
88M 末 / 360 样本; 回落 96→80M @2529 s、113→54M @5342 s); SK4 PASS fd 26→27;
SK5 PASS threads 53→53; **SK6 FAIL** `exit=-1 after 21s` (界 20 s; 首实例 13:06:04
SIGTERM 后 server.log 未见其 drain 完成行); SK7 PASS (新实例首行日志 13:06:38、
apiserver 13:06:43 listening/ready; keeper 保留, keep b1, observedTag=b6361)。溯源: 二进制 sha256
`b06e29e992bff7a6bde5ce9cf4b213d02239ff2d412a98e2f0d7cefc04079168`, 源码指纹
前后同 v6 (before 09:51:13 / after 13:06:45)。**历史清洁 `/tmp/soak10800.log`
仍 6/7、SK3 FAIL (53M 首 / 217M 峰 / 200M 末, 超 53+160=213M 界; SK2 8595 轮
0 错) —— RSS 缺陷继续 OPEN**; r3 的 SK3 PASS 出现在外部编译压低吞吐的污染下,
不构成修复或关闭证据。**清洁 10800 s 最终验收仍阻塞/未取得。**

**不随本条变化的未决项**: (1) **10800 s RSS 缺陷 OPEN** (需无并行负载的
10800 s 复验 + heap profile; r3 受污染 FAIL 仅诊断)。(2) F7/F8 两节点 host-gw
从未真跑 (需远端节点)。(3) R7 有单次独立真实 crictl pull 证据, battery 内仍
SKIP, 未常态化。(4) I6 间歇根因未证明修复 (仅诊断)。(5) T4.15/T7.2/T7.6 真硬件
证据债 (§6) 不变, 无 INF6/真 GPU。(6) acceptance-2node 16 项 manual 未执行。
(7) user-owned README/CLI-about 前置 Q32 文案漂移不动 (§0 第 5 条的签收项)。
(8) 本批代码未提交 (工作树), commit 号待用户落档后补记。

## 16. 非 sprint review-blocker follow-up 执行记录 (2026-11-29 R1 + G61; 无 S 编号; counts 不变 43/4/7)

**范围 (对 §15 批的再评审; 不改用户面契约、不翻 TODO 状态、不新增 Q,
decisions.md 仅在 Q56 末尾追加 as-built 注记; 未提交工作树)。验证状态:
实现落盘, 静态文本检查过 (`git diff --check` + `bash -n`), **终版 all-gates 复跑
PASS (见本节「终版验证」; 正确性证据, 非清洁长稳证据)**。首轮 17:03 因宿主
load average 178.14/204.77/215.00 + `/root/opencoder` 外部
`cargo test --workspace`/rustc 而未启动; 其后同日首轮全门禁仅 clippy FAIL
(unused 变量, 一行修复后重跑, 不计 PASS)。§15 的 v6 / 独立 R7 / r3 是本轮
**修改前**代码面。
- **R1 — T8.3 retention 翻回保护** (`pipeline/mod.rs` + `retention.rs`): 本批
  评审新发现的 retention 缺陷 —— sweep 后 promote/hold 仍从 sweep 前的列表经
  `latest_build_for_tag` 选当前 tag 的 Build, 翻回跌出 newest-10 的旧 tag 时
  `Succeeded` 被提升为悬空 `lastBuild`、`Failed` 下一趟误重建。修复: 非 converged
  (`observedTag != tag`) 时把同一个 `latest_build_for_tag` 结果作为 `protected`
  传给 `retention::sweep`, `retention_plan` 在 oldest-first stale 前缀中豁免该对象;
  protected 本在 newest-10 内则计划不变, 更旧则保留最新 10 + 仅这一个, 界
  **retain+1 = 11** (有界, 不是无界)。active/owner 过滤/64 上限/DELETE 错误语义与
  `history_key` 四元组顺序不变。`Failed` 同 tag 下因 observedTag 不推进而持续受
  保护 (避免自动重建), 换 tag 释放; `Succeeded` promote 后 converged, 下一趟恢复
  普通 newest-10 (历史 `lastBuild` 以后仍可被正常回收, 不是永久存在)。canary
  共用保护计算, 无新增 canary reconcile 实跑证据。新测试代码
  `retention/tests/plan_tests.rs` (内/外/中部、身份、Failed 持续; 静态复核修正
  15/16 计数) + `retention/tests/flip_tests.rs` (214 行, 真实 EmbeddedStorage +
  reconcile 翻回两例)。定向跑 `/tmp/r1-retention-tests-20261129.log` 17/17 但早于
  一行 clippy 修复 → **当前树执行证据 = 终版 all-gates**: controllers 227/0 含
  全部 17 个 retention 测试 (plan_tests 10 + reconcile_tests 5 + flip_tests 2),
  workspace 1878/0/0, delivery-e2e DL1–DL11 PASS。canary 专属翻回动态证据当时无 (2026-12-02 trial-closure 已补: DL12/DL13 + canary flipback/transition 动态组)。
- **G61 — golden OrderedReady never-ready latch** (`workloads.sh`): PASS 原条件
  可被 Pending 无沙箱的 `g61-sts-0` 空通过 (既存条件, 本次闭环)。新增
  `WL61_NEVER_READY` latch, PASS 需曾观测 `g61-sts-0 Running False `; POST /
  status GET / DELETE `--max-time 10`, POST `|| true` 使超时进诊断而非跳过清理;
  20 s 窗口与 ordinal-1 breach 断言未放宽; **终版 golden 97/0, G61 OK 且 latch
  已武装** (修改后代码面; v6 的 97/0 仍是修改前证据)。
- **既存残留 (单独登记, 本轮未修; (a)(b) 已于 §17 2026-11-30 再评审轮闭环, (c) 仍
  OPEN)**: (a) plan/01-api T1.2 通用 `item::do_patch`
  重放不覆盖 `node_status.rs` 单次 CAS 专用路由 (终版 all-gates 不构成该专用路由
  冲突重放的证明); (b) plan/08 T8.3 非 converged 遇未知 Build phase 仍被
  active mirror 阻塞 (DL11 只修 converged); (c) R1 的 canary 路径只有「共用
  保护计算」的静态证据, 无 canary 专属翻回动态证据。
- **终版验证 (2026-11-29, R1/G61 轮代码面 —— 本节所有「当前树」措辞均指该代码面)**:
  `/tmp/all-gates-r1-g61-final-20261129.log`,
  gate 目录 `/tmp/init-pro-all-gates.tIwMiG`, 19:18:53 → 19:42:58 rc=0,
  `RESULT: PASS` — gates=11 rows=33 fails=0 skips=0 (gate 行); workspace
  **1878/0/0**, clippy -D warnings PASS, golden 97/0, battery 22/22 (sandbox 38/0,
  delivery DL1–DL11 PASS, parity 32/0), coverage 46 suites / 319 cases (done 35
  covered / 2 weak / 6 exempt / 0 failed); 源码指纹前后
  `6aa838f734211b76daf5671d9246aa1d15c0284c10a7c56bbf48246eb54349cd` 一致 (仅描述
  测试窗口内的树; 其后的文档锁步编辑不在指纹声明内)。宿主 `/root/opencoder`
  外部 cargo/rustc 在窗口大部分时间存在 → **正确性证据, 不是清洁性能/长稳证据**;
  soak 仅 45 s 门禁烟测 (7 项 PASS, RSS 58/62/62M, 32 轮 ERRS=0)。case-level
  SKIP 不因 gate skips=0 而消失: g24 sandbox smoke (registry 不可达)、battery
  R7 (containerd pull 关闭; registry 7/0/1)、F7/F8 (无远端节点; flannel 10/0)。
- **docs 锁步**: CHANGELOG / features/changelog / index (T0.6/T8.3 行 + 条目) /
  plan/01-api / plan/03 / plan/07 / plan/08 / decisions Q56 / e2e README / golden README。
  **不随本条变化**: RSS OPEN、清洁 10800 s 未取得 (r3 为污染诊断 FAIL)、R7 battery
  内 SKIP (独立 R7 8/0/0 为修改前历史; 当前树无真实 R7)、F7/F8 未真跑、
  acceptance-2node 16 项 manual 未执行、无真 GPU/INF6 (fake inference 仅 fake scope) (§15 口径); 代码未提交。

## 17. 非 sprint 再评审 follow-up 执行记录 (2026-11-30 再评审修复 III; 无 S 编号; counts 不变 43/4/7)

**范围 (对 §15/§16 两批的再评审; 不改用户面契约、不翻 TODO 状态、不新增 Q,
decisions.md 仅在 Q20/Q56/Q59/Q63 末尾追加 as-built 注记; 未提交工作树)。验证状态:
实现落盘 + 终版 all-gates PASS (见本节「终版验证」; **正确性证据, 非清洁性能/长稳
证据**)。§16 的 R1/G61 终版 all-gates (1878/0)、§15 的 v6 / 独立 R7 / r3 均为本轮
**修改前**代码面; 本节之前的「当前树 / 终版 / 未修」措辞均属各自代码面。
- **Agent attempt-token SlotGuard 无重叠租约 (T7.7/Q63 + T7.1/Q37)** —
  `kubelet/src/agents_slot.rs` (新, 从 `agents.rs` 按文件预算拆出): 槽 = (uid,
  `AttemptToken`), 每次 attempt 级摘除按 token 围栏 (同 uid unbind→rebind 时旧
  guard 的延迟 drop / reset 标记过期计时器不再误删新 attempt 的槽 → 不再重复
  spawn); `SlotGuard` 租约持有贯穿 `run_attempt` (含 teardown: 进程组 kill / broker
  revoke / 目录清理) 与终态写, `cancel_slot` 只信号活动 attempt、从不摘槽,
  `acquire` 结构性拒绝占用键 → 同实例/新实例的替换 attempt 都不重叠。pre-spawn
  cancel (`agent_exec::attempt_alive`) → 零 `Running` 写、零 runner / broker / engine
  (legacy 与 hardened 同)。`engine/agent_stream.rs::wait_verdict`: 全部 sender 消失后
  不再轮询 `changed()` (修 busy-spin), 停驻于 stream + deadline, 判定语义不变。
  `agent_broker_server.rs` (从 `agent_broker.rs` 拆出): `Semaphore(8)` 并发 + 8 排队
  (超出立即 `broker busy`, 排队最多 5 s); `revoke`/`Drop` 中止 accept 与全部
  in-flight/排队连接并在有界等待 (2 s + 0.5 s 兜底) 内确认终止。新测试
  `agents_slot_tests.rs` 9 + `agent_no_overlap_tests.rs` 5 +
  `agent_broker_lifecycle_tests.rs` 4 + `agent_broker_boundary_tests.rs` 13 +
  `engine/agent_stream_tests.rs` 3; sandbox-e2e case id 不变。
- **pipeline 三项 (T8.3/Q56)** — (a) fresh 删除基线: 每个 mutating pass (非空删除计划 或非 converged 趟) 先 re-GET 并要求
  `retention::same_deletion_basis` (uid / 删除标记 / spec+status 语义等价; 不同则零
  删除), 相等则从 fresh 对象重算; (b) 非 converged 持未知 Build phase 子对象 →
  一次终态稳定 `Failed/InvalidBuildPhase` (`hold_invalid_child`; §16 残留 (b) 闭环);
  (c) `BuildFailed` 报告门控 = phase Failed ∧ `lastBuild.name` 同 ∧ `Ready=False/
  BuildFailed` 条件。retention 目录测试 17 → 27 (+ `plan/tests.rs` 1); 三项当时无 e2e (2026-12-02 trial-closure 注记: delivery-e2e 现为 DL1–DL13, retention 侧仍单测口径)。
- **GC LIST-RV CAS + informer pre-apply Orphan 意图 (T3.1b/Q20)** — `Client::
  delete_if_revision` → `store.delete(key, Some(rv))`: Conflict/NotFound 良性跳过,
  无 RV 的 listed 对象保留, 永不盲删, per-dependent 错误隔离; `informer.rs`
  `run_with_pre_apply` / `PreApplyHook` (hook → `apply_event` → handler), 意图两阶段
  `Pending` → post-apply `Applied`, 新 `gc_orphan.rs` + `gc_orphan_identity.rs`
  (uid-strict 匹配)。新测试 `gc_orphan_tests.rs` 6 + `gc_orphan_intent_tests.rs` 8 +
  `gc_sweep_tests.rs` 3 + `gc_authority_tests.rs` 6 + `tests/informer.rs` 6 +
  `tests/informer_compaction.rs` 4 + `tests/gc_pipeline_authority.rs` 2。
  **显式 OPEN 边界**: 意图表**进程内内存, 无崩溃安全** (owner DELETE 与最后一个
  dependent patch 之间崩溃会丢意图, 重启后 backstop 可能级联删掉); relist 才发现的
  删除 (synthetic DELETE, `prev: None`) 没有 owner 对象, **永远无法登记意图** (v1 无 uid tombstone, Q20)。
- **apiserver PATCH 重放补全 + DELETE RV 严格解析 (T1.2)** — Node `/status` PATCH
  (`node_status.rs`) 与通用 `item::do_patch` 共用 `patch_conflict::replay_patch`:
  无调用方 RV 前置条件 → fresh 重读重放 ≤ `MAX_PATCH_CONFLICT_RETRIES = 5` (耗尽仍
  409); 显式 RV → 单次 (stale 即 409 零写); JSON-Patch `test` 对投影 `mod_revision`;
  非法 RV → 400 先于任何读写; 仅写回 `.status`, admission 对最终对象 (§16 残留 (a)
  闭环)。真实 status 路由回归 `tests/node_status_patch_conflict.rs` (真实 axum
  handler, 进程内 oneshot, 故障注入 backend; `tests/node_status.rs` 补 generic-route
  对照)。`item.rs` DELETE `?resourceVersion=` 由 `.ok()` 吞掉改为 `delete_cas_revision`
  严格解析: 畸形值 → **400 Invalid 且先于存在性查找** (原为静默无条件删除);
  省略/空串**当时**仍无条件删除 (§19 review-closeout 轮起改为 fresh-read CAS, 显式 RV 仍严格);
  `rv=0` 维持既有 409 契约; `tests/delete_rv_precondition.rs`。
- **G61 读纪律补全 (T0.6/T3.1b)** — `workloads.sh` 的 `wl_pods` 读取失败 (curl /
  HTTP ≥ 400 / 非 JSON) 打印 `READ-FAIL` 行而非空列表 (空输出 = 合法空列表), 窗口
  内任一读失败 (latch 前或后) → inconclusive FAIL; 删除前再做一次终检 (`WL61_FINAL_OK`:
  无 READ-FAIL ∧ `g61-sts-0 Running False ` ∧ 无 `g61-sts-1`); PASS = POST 201 ∧
  ord0 ∧ latch ∧ 无 breach ∧ 无 read-fail ∧ 终检全成立, 否则按 breach / read-fail /
  final / latch 分别 FAIL inconclusive 并打印观测行 + hint; 门 / 预算 / case id 不变。
- **终版验证 (2026-11-30, 本轮代码面)**: `/tmp/all-gates-review-fixes-final-20261130.log`,
  gate 目录 `/tmp/init-pro-all-gates.SYUHyp`, 22:52:55 → 23:16:20 rc=0, `RESULT: PASS` —
  gates=11 rows=33 fails=0 skips=0 (gate 行; gate 11 = manual N/A); workspace
  **1984/0/0** (controllers lib 258/0, kubelet lib 461/0, apiserver lib 126/0 + 新集成
  套件; +106 相对 1878 不做逐项归因), clippy -D warnings PASS, golden **97/0**
  (`OK G61 orderedready: ordinal 1 withheld across the 20s never-ready window + the
  final pre-delete read`; `SKIP g24 sandbox smoke` 仍是未登记 best-effort), battery
  22/22 (registry 7 OK + SKIP R7, delivery DL1–DL11, sandbox 38/0, agent-exec 9/0,
  netpol 13/0, inference-fake 11/0 fake scope, flannel 10/0 = SKIP F7/F8, auth,
  soak 45 s), coverage 46 suites / 319 cases (35 covered / 2 weak / 6 exempt / 0 uncovered), parity 32/0; 源码指纹前后
  `57a3462e15261203f7f40e1e859d80485710ceccca7681a5e89f86f2cc6ce3d4` 一致 (仅描述
  测试窗口内被测代码; 其后的文档编辑不在内)。**非清洁窗口**: 独立宿主监控 47 窗口中
  1 个 (22:58:26) 记到外部 cargo/rustc (`/tmp/oc-acc-wt`), 其余 46 窗口无外部编译器;
  外部 sqlite 条目全程存在 → **正确性证据, 不是清洁性能声明**; soak 仅 45 s
  门禁烟测 (7/7: 37 轮 ERRS=0, bumps 3 → 4 Build children, RSS 67/71/71M, fds 26→26, threads 51→51, exit 0 in 0 s)。
- **docs 锁步**: CHANGELOG / features/changelog / features/controllers (同批先行) +
  index (T0.6/T1.2/T3.1/T7.7/T8.3 行 + 条目) / plan/01-api / plan/03 / plan/07 /
  plan/08 / decisions Q20/Q56/Q59/Q63 / 本节。**不随本条变化 (当时口径; 清洁 soak
  口径见 §18)**: (1) **10800 s RSS 缺陷当时 OPEN** (历史清洁 SK3 FAIL 53/217/200M);
  **清洁 10800 s soak 本轮未跑** —— 已于 2026-12-01 清洁 r4 PASS 7/7 在本代码面 关闭验收阻塞 (§18)。(2)
  无真实 R7 (battery 内 SKIP, 本代码面无独立 R7) / 两节点 F7/F8 / acceptance-2node
  16 项 manual / 真 GPU / INF6; fake inference 仅 fake scope。(3) R1 canary 翻回
  **动态**证据仍无 (本批 pipeline 三项亦无 e2e)。(4) GC orphan 意图无崩溃安全、
  synthetic DELETE 无法登记意图 (见上)。(5) user-owned README/CLI-about 前置 Q32
  文案漂移不动。(6) 本批代码**未提交**, commit 号待用户落档后补记。

## 18. 清洁 10800 s 常速 soak r4 验收记录 (2026-12-01; 非 sprint, 仅证据; 无 S 编号; counts 不变 43/4/7)

**范围**: 对 §17 (再评审修复 III) 代码面的**清洁**全长常速 soak —— 不改代码、不改用户面
契约、不翻 TODO 状态、不新增 Q; decisions.md 仅在 Q33 末尾追加 as-built 注记 (Q56 的
2026-11-30 注记加一行指针)。本节之前的
「RSS OPEN / 清洁 10800 s 未取得 / 未跑」措辞 (§14–§17) 均属**各自代码面当时口径**; 历史
清洁 `/tmp/soak10800.log` 6/7 (2026-11-28 代码面)、r1/r2 主动中止、r3 受污染 FAIL (§15)
记录原样保留, 不被本节改写。
- **运行配置**: `scripts/soak-e2e.sh` (头行 `script=da0da2a` = HEAD, 脚本未改),
  `SOAK_SECONDS=10800 SOAK_ITER_SLEEP=1 SOAK_WATCH=1`, 默认 allocator,
  `SOAK_RSS_BOUND_MB=160`, 30 s 采样; `env --default-signal` + `unshare --net
  --mount --pid --fork --mount-proc` (完整 net/mount/PID ns + 双信号复位; lo +
  dummy0, `default via 10.99.0.1 dev dummy0`), **非宿主网络**。
- **溯源**: 独立二进制 `/tmp/init-pro-soak-review-fixes-clean-10800-r4`, sha256
  `48cbc52390f749172afc2b10654389ab2a8c14cd5f8d4024c68c4fd88dd7e968`, 与
  `target/debug/init-pro` (构建于 2026-11-30 22:53:01, 落在 §17 终版 all-gates 窗口内) 跑前/跑后**相等**; 源码指纹前后
  `1d07225b6132ba4e485b39b99db3d370ac318375e6db91cd3eb8bcb1ad5b3bb8` 一致 (仅描述
  测试窗口内的被测代码; 与 §17 all-gates 的 `57a3462e…` 分属不同窗口, 不做等同声明; 其后的文档编辑不在指纹声明内)。
- **结果** (`/tmp/soak-review-fixes-clean-10800-r4.log`, 2026-11-30T23:53:40+08:00 →
  2026-12-01T02:53:55+08:00, rc=0): **`PASS soak-e2e (7 checks, 10801s)`** ——
  SK1 boot OK (rdb:// + registry /v2/ + servicepipelines CRD; docker 不可达 =
  archive 构建); SK2 **8606 轮 (界 5400) ERRS=0**, 574 次 bump → **10 个 Build
  children** (retention 生效), 无同 tag 多 child, last = observed = **b8596**;
  SK3 RSS **50M 首 / 136M 峰 / 102M 末** (359 样本; 界 首+160 = 210M, 峰值在界内);
  SK4 fds **26 → 28** (界 +32, <1024); SK5 threads **50 → 50** (界 +16); SK6 SIGTERM →
  **exit 0 in 1 s** (界 20 s; r3 的 drain 超时未复现); SK7 重启后 soak-keeper 保留
  (`{"k": "keeper-v1"}`)、registry newest-10 标签 + keep `b1`、`observedTag=b8596` == last bump。
- **清洁性 (独立宿主监控)**: 360 窗口**零** cargo/rustc/sqlite/libsql/fio/dd/rsync
  命中, 无污染/ABORT, 无持续 CPU/IO 压力。跑后宿主 `cni0` / 默认路由 / iptables
  不变, 无残留 soak 进程/测试挂载, 既有 node04 未触碰。
- **定性**: 本 PASS 关闭自 2026-11-28 起登记的「清洁 10800 s SK3/RSS **验收阻塞**」——
  **仅对本测试代码面** (未提交工作树); **不是** heap 根因修复 (2026-11-28 观测到的
  慢增长结构机制仍待 heap profile), 也不是对未来代码面的保证 (§19 review-closeout 代码面之后: 本 PASS 为**旧代码面**历史证据,
  新代码面的清洁 10800 s soak 已另有 **r1 PASS 7/7** (2026-12-01, 见 §19), 本 PASS 仍只是旧代码面历史证据)。**不随本条变化**: (1)
  无真实 R7 / 两节点 F7/F8 / acceptance-2node 16 项 manual / 真 GPU / INF6 (fake
  inference 仅 fake scope) / canary 翻回动态证据。(2) GC orphan 意图进程内内存、无崩溃
  安全; synthetic DELETE (`prev: None`) 无法登记意图 (§17)。(3) user-owned README/
  CLI-about 前置 Q32 文案漂移不动。(4) 代码未提交, commit 号待用户落档后补记。
- **docs 锁步**: index (新 2026-12-01 条目 + T2.3/T8.3 行; 11-30 / 11-29b / 11-29 条目的
  RSS 口径标为当时) / 本节 (§17「不随本条变化」项 (1) 标为当时) / plan/01-api T1.2
  (r3 之后新 as-built) / plan/08 T8.3 (新 as-built; 11-30 条目 RSS 口径标为当时) /
  decisions Q33 注记。CHANGELOG (顶部新增 2026-12-01 清洁 r4 纯证据条目; 11-30 条目的
  「清洁 10800 s soak 未获得」未决项改标为 r4 之前为真、指向顶部条目) / features/changelog
  (顶部同日 soak 条目; 11-30 条目「Still NOT obtained」同样限定为 r4 之前) / e2e/README
  (soak 节登记 r4 为当前 10800 s 验收证据、历史 SK3/RSS 验收阻塞标为 CLOSED;
  all-gates 条目的 soak 指针改指 r4; 历史尝试条目保留为历史) 均已随 r4 证据锁步更新。golden/README 本轮未动 —— golden 语义无变化。

## 19. 非 sprint review-closeout follow-up 执行记录 (2026-12-01b; 末尾附 review-fix r2 续记 2026-12-01c; 无 S 编号; counts 不变 43/4/7)

**范围**: 对 §17 再评审修复 III 代码面及其 §18 r4 soak 的评审收口 (不改用户面契约 / 不新增 Q; decisions.md
仅追加 Q20/Q56/Q58/Q59/Q63/Q65 as-built 注记; 未提交工作树)。验证: 实现落盘 + all-gates r1 PASS (见下; **自 2026-12-01c
review-fix r2 起, 本节 all-gates r1 / soak r1 / 指纹 `c2087720…` `1351559784…` / 二进制 `ec9cd211…` 一律降为旧代码面历史证据, 见本节末「review-fix r2 续记」**)。§18 r4 PASS 7/7 与 §17 的 1984 all-gates 均为本轮**修改前代码面**历史证据 (old-code-face);
**本 (r1) 代码面的清洁 10800 s 常速 soak 已跑并 PASS 7/7 (r1, 2026-12-01 07:56:46 → 10:56:46 +08; 见本节末「证据 (清洁 10800 s soak r1 …)」), 关闭的是 r1 代码面的 SK3/RSS 验收; r2 代码面的 all-gates 与新清洁 soak 均 PENDING (本节末续记)**。
- **GC 删除授权 + 任务归属 (T3.1b/Q20)** — `gc_claims.rs` (新): 授权删除登记为 claim, 其 owner 的 Orphan
  登记到达时撤销 (`revoke_matching_claims`); sweep 在 CAS 后 `finish_claim`, 答 `Revoked` 则本趟不 prune;
  claim 带 `seq` 代 + uid-strict owner 身份, 随 owner intent 终止 (`complete` / `prune_intents`), 新 term
  `reset_for_new_term` 清表。`gc_tasks.rs` (新): `spawn_gc_on_delete` / `poke_due` 的游离 `tokio::spawn`
  改为 registry 持有 channel + 单 supervisor (`run_task_supervisor`, 持 `JoinSet`), `abort_set`
  连带中止全部 GC 任务, `SubmitOutcome::Closed` 丢任务不回退 detached。新测试 4 个 (`gc_*_tests.rs`,
  名单见 Q20 注记)。**显式边界**: 意图 / claim / 任务表均**进程内内存, 无崩溃安全** (重启即丢, 由 2 s
  backstop + owner DELETE 事件重建); synthetic DELETE (`prev: None`) 仍无法登记意图; `OwnerDeleted` 逐
  owner 事件入队 (无合并/上限), 大规模级联未实测。
- **pipeline 翻回 / 身份 / 提交点 (T8.3/Q56 + T8.5/Q58)** — (a) retention fresh GET 守卫: 每个 candidate
  删除前 fresh GET 要求 uid 同一对象 + 归本 pipeline + 仍终态 + 非当前 tag 引用, 以 fresh RV
  compare-and-delete (Conflict 重读有界 3, NotFound 幂等, 无 RV 保留); (b) pending promotion 在
  `spec.image.tag` 翻走后不再应用 (`promotion_matches_spec`), 弃置发布经 `supersede_release` 走与
  abort/rollback 相同提交点一次性回收; `spec.release` 被移除 → `abandon_release` 直接提升; (c) canary
  发布身份钉在 `status.rollout` (`canary/identity.rs`), roll / abort / rollback / supersede
  只用钉住身份、不用可能改名的 live `spec.release`; wind-down 无名字时按 pending marker → 唯一 owned pair
  (identity 标签 + ownerReference, 优先于改名 spec) → spec 恢复, 收尾 identity sweep 回收仍引用已删
  Service 的 split; 无法归属 → `Failed/ReleaseIdentityAmbiguous` fail-closed, 永不按裸名删; (d) 提交点
  `commit.rs` / `repair.rs`: 外部副作用前先 CAS 提交 `status.pending` marker 并重读证明快照当前, 崩溃由
  `resume_pending` 续做。翻回动态 e2e 当时无 (delivery-e2e 当时 DL1–DL11; 2026-12-02 trial-closure 落地 DL12/DL13 + canary flipback/transition 动态组)。
- **apiserver 写路径 CAS / 所有权 / dryRun (T1.2/Q59; T4.5/Q65 A8)** — DELETE 一律 CAS: 无调用方 RV 时以
  fresh 读 revision 作 CAS (软删戳 / 剥 marker / 硬删), 丢 CAS 后重读重判模式, 有界
  `MAX_DELETE_RETRIES = 3` (耗尽 409), **不再有无条件删除** (订正 §17「省略/空串仍无条件删除」为当时口径);
  显式 RV 仍严格 (stale 409 零写, 其后丢 CAS 直接 409 不重放); `v1.DeleteOptions` body
  (`item_delete_options.rs`: `preconditions.uid` 不匹配 409 零写, RV / propagationPolicy / dryRun 与 query
  合并, 畸形 400 先于读写, 同项冲突 400); `deletion.rs` (新): `deletionTimestamp` / finalizers 服务端拥有,
  全部写路由 (POST/PUT/PATCH/SSA/status 子资源/binding) 共用纯函数 —— 非终止加戳 400、终止中清改戳
  409、终止中加 finalizer 409、省略或 null = 恢复存储戳、畸形 finalizers 拒绝; `item_orphan.rs` (新):
  Orphan marker 服务端拥有 (client 植入/剥离拒绝, 丢 CAS 回滚重判, 写后校验, 无法承载 422); 无 RV PUT 也走
  fresh 读 CAS (UID/RV 围栏, 畸形 400); `dry_run.rs` (新): 非 DELETE 写路由 `dryRun=All` → **400
  Unsupported** 先于读写 (原为静默真写), DELETE 为真投影零写。**子集差异 (刻意登记)**: DELETE `rv=0` 409;
  POST / SSA create 带 deletionTimestamp 400; SSA create RV 须空 (终止中加 finalizer 409 / query-body 冲突
  400 见上)。A8: Node 隧道状态仅在**确认对象已删**的 DELETE 后遗忘 (`forget_node_tunnel`; 软删 / 失败 /
  中止保留)。新集成套件 16 个 (名单见 Q59 / Q65 注记)。
- **kubelet 探针 tri-state + 公平有界 dispatch + incarnation 隔离 (T4.2/T4.8)** — `probes.rs`: 畸形 /
  无法忠实执行的声明探针解析为 `ProbeHandler::Invalid` (带原因), 永不运行、容器保持 NotReady + Warning
  (`probe_events.rs`); 命名端口 / HTTPS / 非空 host / 自定义 httpHeaders / 多 handler / 畸形 knobs 均
  invalid, 不再静默回退 80; `terminationGracePeriodSeconds` 须 ≥1。`probe_dispatch.rs` (新): 有界公平并发
  dispatch (`probe_run.rs` handler 运行)。tracker 身份 = `ns/name#uid:<uid>` + container id/attempt,
  `note_pod_uid` / `note_incarnation` 让新 incarnation 不继承旧 tracker。新测试
  `probe_dispatch{,_pass}_tests.rs` / `probes_{parse,tracker,readiness}_tests.rs` / `readiness_tests.rs`。
- **工作区 I/O 有界隔离 (T7.7/Q63)** — `agent_sandbox_workspace_io.rs` (新) + `agent_exec_sandbox_io.rs`:
  可能卡在 wedge NFS 后的工作区步骤与 per-attempt staging/teardown 各在自有 detached 线程运行 (不占 tokio
  阻塞池), 超时不假装 kill 而是把键**隔离** (quarantine); 键租约 `Lease` 持有到最后一个 worker 返回,
  隔离键拒绝 dispatch (`Busy`); 两个独立有界池 (`IoKind::Workspace` 按 mount root 键 / `Stage`) + per-key
  上限, 超限等待预算后 `Saturated` 拒绝不排队; worker 只带路径与策略字节; 超时 I/O 步 → fail-closed 瞬态
  `Pending`。sandbox-e2e 仍 38/0 (case id 不变)。**边界**: legacy 非 hardened runner 的 spawn/chdir + 内联 `/proc/self/mounts` 读取仍在缝外。
- **golden 登记册 (T0.6/T7.3)** — `e2e/cases.d/l3-control-plane.toml`: **G60–G63 = `golden:workloads`**
  (`scripts/golden/suites/workloads.sh`), **G64–G66 = `golden:cronworkflows`** (`cronworkflows.sh`, 搭
  workloads pair, 随其 SKIP)。**计数口径订正**: 登记册 = **46 suites / 319 total cases**; golden G id =
  **84 个 golden shard case id + 5 个 harness gate (G01–G05) = 89**; registry-wide **96 个 G 前缀 id**
  仅在计入 agent-exec-e2e 的 **7 个 G1–G7** 时成立 —— 三者不可互换; **97 是 OK 断言行数**, 不是 id 数。

**证据 (all-gates r1, 本轮代码面)**: `/tmp/all-gates-review-closeout-r1.log` (rc=0), gate 目录
`/tmp/init-pro-all-gates.uBfFFd`, 2026-12-01 06:55:35 → 07:19:58 +08, `RESULT: PASS` — gates=11 rows=33
fails=0 skips=0 (gate 11 = manual N/A); fmt/build --locked ✓; workspace **2198/0/0** (+214 vs 1984,
不逐项归因); clippy -D warnings PASS; unsafe-audit ✓; engine-singlethread ✓; golden **97/0** (OK 断言行;
`SKIP g24 sandbox smoke` 仍为未登记 best-effort, G24 OK); battery **22/22** 全 PASS —— registry 7 OK +
SKIP R7 (containerd pull 关闭), delivery DL1–DL11, anyhome 7/0, agent-exec 9/0 (S1-S2 + G1-G7), resources
12/0, probe 4/0, pod-env 5/0, service-traffic 11/0, flannel 10/0 = SKIP F7/F8 (无远端节点), netpol 13/0,
builtin-image I1-I8, builtin-hostroot H1-H8 + HD1-HD5, sandbox 38/0, inference-fake 11/0 (fake scope),
auth 7/0, soak 45 s 门禁烟测 7/7 (37 轮 ERRS=0, bumps 3 → 4 Build children, RSS 59/63/63M, fds 26→26,
threads 49→49, exit 0 in 1 s, observedTag=b31); coverage 门禁 9 PASS (**46 suites / 319 cases**; 35
covered / 2 weak / 6 exempt / 0 uncovered; 35 套件日志核对, 0 skipped); parity 32/0; SSOT
手动。源码指纹前后 `c20877203d0357b751f3d80f510281494c400e4011fa8e7b7086437f4dfe7fa7` 一致 (before
06:55:31 / after 07:20:13; 仅覆盖测试窗口内被测代码, 不含其后的文档编辑; 被测二进制 = gate 2
`cargo build --locked` 重建产物)。**清洁性 (独立宿主监控)**: **49 窗口 `external_heavy_io=none`** (无外部
cargo/rustc/sqlite/fio/dd/rsync); 跑后宿主 `cni0` / 默认路由不变, iptables 仅 save 时间戳差异,
无残留测试进程/挂载。**定性**: 正确性证据 + 该窗口清洁; all-gates 内 soak 仅 45 s 烟测、**不是** 10800 s 长稳证据 (本代码面长稳见下段 soak r1);
case-level SKIP (g24/R7/F7-F8) 不因 gate skips=0 消失。

**证据 (清洁 10800 s 常速 soak r1, 本轮代码面; 2026-12-01; 仅证据, 无代码/状态变化)**: `scripts/soak-e2e.sh` (头行 `script=da0da2a` = HEAD, 脚本未改、无脏改),
`SOAK_SECONDS=10800`, 30 s 采样, `SOAK_WATCH=1`, pacing `SOAK_ITER_SLEEP=1`, 默认 allocator (`MALLOC_ARENA_MAX` 未设), `SOAK_RSS_BOUND_MB=160`; 同 §18 的完整
net/mount/PID ns + 双信号复位隔离 (非宿主网络)。日志 `/tmp/soak-review-closeout-clean-10800-r1.log`, 2026-12-01 07:56:46 → 10:56:46 +08, rc=0,
**`PASS soak-e2e (7 checks, 10800s)`**: SK1 boot OK (rdb:// + registry /v2/ + servicepipelines CRD; docker 不可达 = archive 构建); SK2 **8516 轮 (界 5400) ERRS=0**,
568 次 bump → **10 个 Build children**, 无同 tag 多 child, last = observed = **b8506**; SK3 RSS **49M 首 / 136M 峰 / 115M 末** (359 样本; 界 首+160 = 209M,
峰值在界内); SK4 fds **26 → 28** (界 +32, <1024); SK5 threads **52 → 52** (界 +16); SK6 SIGTERM → **exit 0 in 0 s** (界 20 s); SK7 重启后 soak-keeper 保留
(`{"k": "keeper-v1"}`)、registry newest-10 标签 + keep `b1`、`observedTag=b8506` == last bump。溯源: 独立二进制 `/tmp/init-pro-soak-review-closeout-clean-10800-r1`
与 `target/debug/init-pro` sha256 跑前/跑后**同为** `ec9cd211e7b1c18b903cf3890e71c40f12dc07ba5362ea6808b355875efacfac` (= all-gates r1 gate 2 构建产物, 其后未重建);
源码指纹前后 `1351559784cfbb9ba42b2d63d75f645c704d41b6565e9ef19ac4f7decef0d9ae` 一致 —— 与 all-gates r1 的 `c2087720…` **不同**: 本指纹取于同批 docs 锁步**之后**
(指纹含文档文件, 差异仅文档编辑), 被测二进制哈希相同; all-gates 的 `c208…` 指纹与 **2198/0** / golden **97/0** / battery **22/22** 口径原样保留, 两指纹分属
不同窗口, 不做等同声明。**清洁性 (独立宿主监控)**: **359 窗口 = 359 `none` / 0 `seen`** (无外部 cargo/rustc/sqlite/fio/dd/rsync), 无污染/ABORT; 跑后宿主
`cni0` / 默认路由完全相同, iptables 仅 save 时间戳差异; server 2 次 draining 完成、**0 ERROR / 0 WARN**; 无残留 soak 进程/挂载。**定性**: 本 PASS 关闭
**本 (review-closeout) 代码面**的清洁 10800 s SK3/RSS **验收阻塞** —— 仅验收证据, **不是** heap 根因修复 (2026-11-28 慢增长机制仍待 heap profile), 也不是对未来代码面的保证。

- **review-fix r2 续记 (2026-12-01c; 非 sprint; counts 不变 43/4/7; 实现落盘, 代码未提交; 本节上文 all-gates r1 / soak r1 / 指纹 `c2087720…` `1351559784…` / 二进制 `ec9cd211…` 自此一律为旧代码面历史证据, 本条不宣称任何 r2 gate / soak PASS)**: (1) pipeline finalizer `init-pro.io/canary-cleanup` (`pipeline/finalizer.rs`; `roll` 在首个 canary 子对象前加; DELETE → `Terminating` 由 `canary::cleanup_on_delete` 收口: 续做 pending → CAS `Aborted`+rollback marker → 应用 → 清 → `finalize` 只摘自己的 finalizer, 外部 finalizer 保留, 终态删除 RV-CAS `delete_if_revision` 可续做; 面关闭保持 Terminating, 无人重置 TrafficSplit); (2) 在飞发布上的 tag 过渡先经 abort 提交点回滚 (`transition_needed` / `rollback_transition`, `RolledBack` 条件, 新 tag 下一趟从干净状态构建); (3) SSA 子资源身份 (`ManagedFieldEntry.subresource`, `(manager, operation, subresource)` 键控, `nodes/status` PATCH apply 路由传入, 主资源 apply 恒 `None`; T1.2c); (4) 文档口径订正: golden OK 断言行 97/98 (G24 best-effort), gate 9 `--logs` 仅 battery / golden 行 (35 = 15 + 22 − 2)。回归: `repair/tests` delete 7 / finalize 4 / transition 4 + `zero_tests` finalizer 1 + `finalizer.rs` 2; `api/tests/apply.rs` +3; `apiserver/tests/node_status_apply_ownership.rs` 2; 无新增动态 e2e。**all-gates r2 与新清洁 10800 s soak 均 PENDING** (父 agent 跑完后补登)。锁步: index 2026-12-01c 条目 + T1.2/T8.3/T8.5 行 / decisions Q56/Q58/Q59 (等行) / plan/01-api T1.2 / plan/08-delivery T8.3+T8.5 / CHANGELOG 顶部条目折叠 / golden README + e2e README (r1 CURRENT 降为历史) + `scripts/e2e-coverage.sh` 头注释 (仅注释)。全文: index 2026-12-01c 条目。
- **不随本条变化的未决项 / 边界**: (1) r1 代码面清洁 10800 s 常速 soak **PASS 7/7 (r1, 上段; 2026-12-01c review-fix r2 起为旧代码面历史, r2 代码面 all-gates / 新清洁 soak PENDING, 见上条续记)**, 关闭的是 r1 代码面 SK3/RSS 验收 —— 仅验收, **不是** heap 根因修复, 也不是对未来
代码面的保证; §18 r4 与 §17 1984 仍是旧代码面历史证据, 不迁移、不冒充。(2) 上文各条**显式边界**不变: GC 表进程内无崩溃安全 / synthetic DELETE 无意图 /
`OwnerDeleted` 规模未实测 / legacy I/O 在隔离缝外 / 无法归属旧发布停 `Failed/ReleaseIdentityAmbiguous` 需操作员处置 / canary 翻回与 pipeline 各项均无动态 e2e。
(3) 无真实 R7 / 两节点 F7-F8 / acceptance-2node 16 项 manual / 真 GPU / INF6; inference-fake 仅 fake scope。(4) user-owned README/CLI-about 的前 Q32 文案漂移不动
(§0 第 5 条)。(5) 代码未提交, commit 号待补。
- **docs 锁步 (同批)**: index (T0.6/T1.2/T3.1/T4.2/T4.5/T7.7/T8.3/T8.5 行 + 2026-12-01b 条目; 11-30 条目「省略/空串仍无条件删除」与 r4 条目 soak 口径
  改标当时 / PENDING —— 该 PENDING 指针已在 soak r1 落库时改为 PASS) / decisions Q20/Q56/Q58/Q59/Q63/Q65 as-built 注记 (Q59 上条同句改标) / 本节
  (§17 同句改标; §18 定性加旧代码面指针) / plan/*.md 对应卡 + CHANGELOG + features/changelog + features/controllers.md (陈旧 ~937 / G01-G31 39 PASS
  口径改标历史, 指向当前 golden 清单 89 id / 97 OK 行 + 2198/0/0) + features/kubelet.md (21 成员 / 环路标题 / 510/0 + 2198/0/0 口径 / `tracks_incarnation`
  指针补 `probes.rs`; soak PENDING 为当时口径, 现已指向 r1 PASS) + e2e README + golden README 同批独立编辑锁步 (以各自条目为凭, 不复述)。**soak r1 证据落库 (本轮)**:
  仅动 index (2026-12-01b 条目 + r4 条目指针 + T2.3 行) / decisions Q33 新注记 + Q56 一行指针 / 本节 §19 证据 + §18 指针; CHANGELOG / features / e2e README
  的 soak r1 PASS 7/7 已同批锁步登记 (CHANGELOG 顶部条目 + 其下独立 soak r1 条目 / features/changelog 顶部 soak 条 / features/kubelet 卡 soak 段 / e2e README soak 节; 以各自条目为凭)。
