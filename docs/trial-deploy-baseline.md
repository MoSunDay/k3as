# init-pro 内网单租户试用部署基线 (`v0.3.0-trial`)

状态: **trial 基线 (Q67, 2026-12-02)**。本文是「内网单租户试用上线」的
部署边界 + 备份/升级 runbook + 边界声明, 是发布说明的配套文档。
**本文描述的是试用口径, 不是通用生产口径** —— 默认 TLS / HA / 备份
工具化 / 完整 CI 属通用生产 Gate 2, 明确不在本次范围 (Q67)。

---

## 1. 口径与范围 (Q67)

| 维度 | 试用口径 (`v0.3.0-trial`) | 不在范围 (Gate 2, 需新裁决) |
|---|---|---|
| 部署形态 | **一租户一集群**, 租户独占节点 | 多租户共享节点 |
| server 拓扑 | **单 server** (无 HA, T3.4 abandoned by user adjudication) | HA 多 server / etcd 集群 |
| 传输安全 | **内网明文 h2c** (Q38 姿态) | 默认 TLS (T5.5/T5.6) |
| Cluster DNS | **无** (T6.2a 登记, 见 §6) | 内嵌 DNS |
| 备份 | **停机拷贝** (§5, 无工具化) | 在线备份工具 |
| CI/交付 | 试用判据 (TLC) + all-gates | 完整 22 battery CI 门禁 |

- Kubernetes Namespace **不是**租户安全边界; 隔离靠「一租户一集群 +
  租户独占节点」。Agent 动作围栏靠 Q63 hardened 沙箱 (§7)。
- 一台宿主机 **只跑一个** init-pro agent (Q64 一 host 一 agent);
  不得与其它租户的在役 agent 共宿。

## 2. 必开 flag 集 (server)

最小试用面 (单机 all-in-one):

```sh
init-pro server \
  --cluster-init \
  --datastore-endpoint rdb:///var/lib/init-pro/db \
  --cluster-cidr 10.42.0.0/16 \
  --bind-address 127.0.0.1 --https-listen-port 6443 \
  --registry-addr 127.0.0.1:15000
```

| flag | 试用基线 | 说明 |
|---|---|---|
| `--cluster-init` | **必开** (首个 server) | 引导新集群 (T2.1 语义) |
| `--datastore-endpoint rdb://<dir>` | **必开** (试用) | RocksDB 零重启持久化 (T2.3, Q33); 缺省为内存态 |
| `--bind-address` | 缺省 `127.0.0.1` | 二进制缺省即 loopback; **对外暴露必须显式改** (§4) |
| `--https-listen-port` | 缺省 `6443` | 发现/REST/watch 端口 |
| `--registry-addr` | 缺省 `127.0.0.1:15000` | 内嵌 registry (T6.3, Q40) 绑址 |
| `--cluster-cidr` | `10.42.0.0/16` | Pod CIDR; agent 侧必须一致 (flannel podCIDR 推导) |
| `--ingress-listen <ADDR>` | 按需 | Router 数据面监听 (T5.4); 内网 h2c |
| `--token-file` / `--tls-san` | 按需 (Q47/T1.3a) | 静态 token 认证 / TLS 是 **opt-in**, 缺省关 |

agent 侧 (`init-pro agent`): `-s/--server` + `-t/--token` + `--node-name`
+ `--node-ip` + `--cluster-cidr` (必须与 server 一致) + `--flannel-backend`
(缺省 vxlan)。每个 agent 二进制/软链与 server **同版本** (§7)。

**不要**用 `--disable-*` 关掉 apiserver/controller-manager/scheduler;
`--disable-registry` / `--disable-anyhome` / `--disable-pipeline` 仅在
明确不需要对应平面时使用 (pipeline 关闭会连带关 canary 发布, Q56)。

## 3. 部署形态

- 单机 all-in-one: `init-pro server` + 同机 `init-pro agent` (试用最简)。
- server + 多 agent: server 节点可以不跑 agent; 每个 agent 节点独占给
  该租户。节点间网络要求: agent ↔ server 6443 可达 + registry 绑址按
  §4 调整 + flannel vxlan (UDP 8472) 跨节点可达。
- 镜像部署: `docker build -t init-pro .` 后, 容器**缺省 CMD 绑
  loopback** —— `docker run -p 6443:6443 init-pro server` 需显式
  `--bind-address 0.0.0.0` 才对外 (镜像不再默认匿名暴露, 2026-12-02)。

## 4. 明文 h2c 边界 (必读)

- **缺省姿态是匿名明文 h2c** (Q38 内网姿态; Q47/T1.3a 的静态 token +
  TLS 是 opt-in, T5.5 未启动)。试用必须部署在**可信内网**, 不得直接
  暴露公网。
- apiserver: 缺省 loopback; 跨节点访问时显式 `--bind-address <内网IP>`,
  建议同时开 `--token-file` 静态 token (Q47)。
- 内嵌 registry (Q40): 缺省 `127.0.0.1:15000`。**多节点形态**若要让
  agent 节点拉镜像, 必须改绑内网地址 —— registry 无认证 (明文),
  这是已知缺口 (Gate 2): 不得把该端口暴露到不可信网段。
- anyhome 工作区 NFS 平面 (Q36/Q66): AUTH_SYS, 无认证; 同样只限内网。
- NodePort / `--ingress-listen` 数据面均为明文; TLS/SNI passthrough
  未实现 (T5.5/T5.6)。

## 5. 备份 = 停机拷贝 (rdb://)

试用口径**无在线备份工具**。备份/恢复 runbook:

```sh
# 备份 (停机窗口内)
init-pro server ... 正常停机 (SIGTERM, 20 s 内退出)
cp -a /var/lib/init-pro/db /backup/db-$(date +%F)   # 整目录拷贝
# 恢复 = 把拷贝放回原路径后按原 flag 重启 (revision/CAS 语义随库恢复)
```

- rdb:// 数据目录**整目录自包含** (kine 语义 append-only log + 周期
  compaction, T2.3); 拷贝必须是**停机冷拷贝**, 热拷贝不保证一致。
- 排程停机窗口; 无 HA, 停机 = 该租户集群不可用 (Q67 接受)。

## 6. 无 HA / 无 Cluster DNS / 已登记缺口

- **单 server**: server 宕机恢复 = §5 拷贝回放。T3.4 (HA) 已按用户裁决
  放弃 (Q67); 重开需新裁决。
- **无 Cluster DNS** (T6.2a 登记): 试用负载不得依赖
  `svc.cluster.local` 名字解析 (已核: Argo/Agent runner 主路径无此
  依赖)。服务发现用显式 Service ClusterIP/NodePort + env 注入。
- **waived SKIP 登记 (Q68, 用户豁免, 不阻断试用)**:
  `registry-e2e R7` / `flannel-e2e F7-F8` (两节点真机 host-gw,
  `FLANNEL_E2E_REMOTE_NODE` 门控) / `netpol-e2e NP 完整电池` (本宿主
  被在役 node04 租户 agent 阻塞, Q64) / `acceptance-2node 16 项`。
  真实证据义务转记 Gate 2 已知缺口。
- 其它登记项 (不阻断试用): T6.1/T6.2b/T4.10、T3.3 轮转、T5.5-T5.7、
  T4.8/T4.9 deferred 子项、GC 崩溃安全收尾、CI 仅跑部分 battery、
  备份工具化。

## 7. Agent 边界声明 (Q63 hardened, D-1 裁决点)

- **hardened (Q63) 沙箱内**的 Agent/opencoder 工具/子代理只能访问
  **loopback / fake provider** —— 节点侧 provider broker
  (`crates/kubelet/src/agent_broker.rs`) 目前 upstream 仅 loopback,
  **真实远端 LLM provider egress 未做**。沙箱内**没有**任何凭证
  (per-attempt Unix socket 注入, Q63)。
- **默认裁决 (D-1)**: 试用按此边界声明交付 —— 需要真实 LLM provider
  的试用场景, 需先升级为 P1 开发项 (节点侧 egress 代理, Q63 修订) 并
  重新裁决; 不得在沙箱外直跑 Agent 来绕过该边界。
- 普通推理 (非 Agent 动作) 走 T4.15 host-direct / T7.6 llama.cpp 面,
  受 Q60/Q62 约束 (租户独占节点)。

## 8. 升级 = 两端同升

- server 与**所有** agent 必须同版本升级 (无版本偏斜保证; Q67 试用
  口径不支持滚动混版)。
- 步骤: 停 agent → 停 server → §5 冷备份 → 替换二进制 → 起 server →
  起 agent。rdb:// 数据目录跨 patch 版本向后兼容; **跨版本回滚不承诺**
  (只向前修复, fix-forward)。
- tag 后缺陷: fix-forward 重打 `v0.3.1-trial`; 旧 tag 二进制不作回滚
  交付物 (TLC 红线 ④)。

## 9. 试用验收清单 (TLC 摘要)

| # | 判据 | 状态 |
|---|---|---|
| TLC-1 | 收口提交 clean + tag `v0.3.0-trial` + SHA256 登记 | 见发布说明 |
| TLC-2 | tag 上 `scripts/all-gates.sh` RESULT: PASS (fails=0) | 见发布说明 |
| TLC-3 | 同二进制清洁 10800s soak SK1-SK7 7/7 | 见发布说明 |
| TLC-6 | Q67/Q68 登记三件套锁步 | 已落盘 (本文 §1/§6) |
| TLC-7 | 本基线文档 | 本文 |
| TLC-9 | §7 Agent 边界声明 (D-1 默认) | 本文 |
| TLC-10 | 硬件链 HD/GPU6/INF6 真机证据 | 未取得前 inference 标注 fake-scope only |
