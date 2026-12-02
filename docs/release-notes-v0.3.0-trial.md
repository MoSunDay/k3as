# Release Notes — `v0.3.0-trial` (内网单租户试用版)

状态: **draft → 登记于 tag 时定稿**。口径: 内网单租户试用上线
(decision **Q67**, 2026-12-02) — **不是通用生产发布**。配套基线:
`docs/trial-deploy-baseline.md` (必开 flag / h2c 边界 / 备份 / 升级 /
Agent 边界声明)。

## 1. 本次发布物

- 二进制: `target/release/init-pro` (multicall: server/agent/kubectl/ctr/
  crictl/containerd/etcd/flannel) — SHA256 见 §4 登记。
- tag: `v0.3.0-trial` (打在收口提交上, 该提交工作树 clean)。
- 镜像: `Dockerfile` 构建的镜像 **缺省 CMD 绑 loopback**, 对外暴露必须
  显式 `--bind-address 0.0.0.0` (不再默认匿名暴露 apiserver)。

## 2. 试用判据 (TLC) 达成记录

| # | 判据 | 结果 |
|---|---|---|
| TLC-1 | 收口提交 clean + tag + SHA256 登记 | done (收口提交 = 本提交, 工作树 clean; tag `v0.3.0-trial` 注记携带证据摘要; SHA256 经 release-verify --skip-build 登记 manifest, tag 后 --verify 复核) |
| TLC-2 | all-gates RESULT: PASS (11 gates, fails=0) | done (r4: gates=11 / rows=33 / fails=0 / skips=0, 面 `1b4b5f6`; 详录 CHANGELOG 试用收口条) |
| TLC-3 | 清洁 10800s soak SK1-SK7 7/7 (RSS 界内) | done (PASS 7 checks/10800s @ 面 `503a37d`; SK2 8535 iters ERRS=0; SK3 68M 首 / 149M 峰 < 228M 界; 二进制指纹同 r4; 日志 /tmp/soak-full-trial.log) |
| TLC-4 | 测试增量归因 + golden 口径 (89 ids / 97 OK lines) | done (2308 = 2305 + B1-3 的 3 个动态用例, 轨迹见 CHANGELOG B0-4; golden 89 ids / 97 OK) |
| TLC-5 | 全库 PENDING/未提交/待补 清零 (soak PENDING 至 TLC-3 完成) | done (本提交 sweep: 试用收口条 EVIDENCE_SOAK / 登记 两占位已填; 余下 PENDING 字样均为历史条目自带 "当时口径/已改标" 注记; TLC-10 为登记边界 — B2 真机窗口, 非 open 占位) |
| TLC-6 | Q67/Q68 登记 + 三件套锁步 | done (decisions.md / index.md / phase-4-closure.md) |
| TLC-7 | 试用部署基线文档 | done (`docs/trial-deploy-baseline.md`) |
| TLC-8 | README/README_zh/CLI about 对齐 Q32/Q38 + LICENSE + Cargo URL | done (用户签核随本计划批准) |
| TLC-9 | Agent 边界声明 (Q63 hardened = loopback/fake provider only) | done (基线 §7, D-1 默认) |
| TLC-10 | 硬件链 HD/GPU6/INF6 真机证据 | PENDING — 窗口内执行 (B2); 未取得前 inference 标注 fake-scope only |

## 3. 边界声明 (必读)

1. **明文 h2c** (Q38): authn/TLS opt-in (Q47/T1.3a), 只限可信内网。
2. **单 server 无 HA** (T3.4 abandoned, Q67): 停机 = 集群不可用; 备份 =
   停机冷拷贝 rdb:// 目录。
3. **无 Cluster DNS** (T6.2a 登记): 负载不得依赖 `svc.cluster.local`。
4. **registry 无认证**: 缺省 loopback; 多节点改绑内网地址时不得出可信网段。
5. **Agent hardened (Q63) 沙箱无真实 provider egress** (D-1 默认): 仅
   loopback/fake provider; 真实 LLM 试用需先升级为 P1 开发项重新裁决。
6. **inference 声明**: HD (T4.15) / GPU (T7.2) / llama.cpp (T7.6) 在
   TLC-10 真机证据取得前, 一律标注 **fake-scope only** (Q61/Q62)。

## 4. 登记指纹

- 收口提交: 本提交 (= tag `v0.3.0-trial` 载体, 工作树 clean); 面系
  `1b4b5f6` (代码末次变更 B1-6) → `503a37d` (r4 绿面落档) → `f36a1ff`
  (TLC-3 soak 落档) → `e5069e2` (Dockerfile 冷构建修复) → 本提交 (登记 /
  TLC-1 / TLC-5), 其间生产源码零改动, 二进制指纹不变
- 二进制 SHA256 / 体积: dev-face debug 构建 (实测交付物, 与 all-gates r4 /
  10800 s soak 同一二进制): sha256
  `56600e1256112ae4d223191a6f77dbf88c6f356863e037178276a05c366b0154`,
  1,040,290,424 B (992.1 MiB), `init-pro 0.2.0`; 登记为
  `scripts/release-verify.sh --skip-build` -> manifest
  `target/release/init-pro-trial-devface.json` (schema
  `init-pro-release/v1`, `skip_build=true`; tag 后复跑 register 刷新
  on_tag/describe/lock sha; manifest 字段 `build_profile` 为 schema 常量
  "release", 实际登记物为 dev-face 构建 —— sha256/size/version 三重核对
  为准, 登记不修)
- all-gates 日志/指纹: r4 面 `1b4b5f6` (二进制 SHA256 `56600e1256112ae4…0154`,
  docs-only 工作树不改变指纹; 全串见 CHANGELOG 试用收口条 EVIDENCE); gates=11
  rows=33 fails=0 skips=0; 日志 /tmp/all-gates-closure-r4.log, gate 目录
  /tmp/init-pro-all-gates.PT2kGD
- soak 日志/指纹: 10800 s 面 `503a37d` (二进制 SHA256 `56600e1256112ae4…0154`,
  跑前/跑后一致); SK1-SK7 7/7 (`PASS soak-e2e (7 checks, 10800s)`), SK2 8535
  iters ERRS=0, SK3 68M 首 / 149M 峰 / 110M 末 (界 +160M); 日志
  /tmp/soak-full-trial.log (359 采样), 600 s smoke 同配方 PASS
  /tmp/soak-smoke-trial.log; 详录 CHANGELOG 试用收口条

## 5. 已知缺口 (登记, 不阻断试用)

- **link_repos dev 树漂移 (release 卫生, Gate 2)**: 四棵 dev checkout 相对
  `link_repos.lock` pin 均有非语义漂移 —— openrusty@`4180ad3`(==pin,
  36 文件 rustfmt 重排)、rdb@`8de5dcc`(==pin, 19 文件 rustfmt 重排)、
  arust-workflow@`687ed32`(==pin, +1 行未使用的 `pub use cron::…`
  re-export, 全库无引用)、flannel-rust@`47833e9`(≠pin `76397b5`, 但
  pin..HEAD 在 src/crates 下零差异, 工作树改动全为 docs/memory)。
  **编译语义 == pin 状态**, 冷克隆 (lock + bootstrap) 产物与试用二进制
  等价 (2026-12-03 重证: 四支 MoSunDay/* pin 经 `pin/init-pro` 分支重发后
  scratch 冷克隆 6/6 可达, 容器 bootstrap 六 pin 全 materialized + nfsserve
  patch applied); 交付物 = all-gates/soak 实测的同一 dev-face 二进制, SHA256
  经 `scripts/release-verify.sh --skip-build` 登记 (manifest 记录
  skip_build=true; pin 漂移说明即上列四树 fmt/docs 漂移)。上游化/重钉 fmt
  漂移留 Gate 2。

- waived SKIP (Q68): registry R7 / flannel F7-F8 / netpol NP 完整电池 /
  acceptance-2node 16 项 — 环境阻塞, 真实证据义务转 Gate 2。
- C 登记项: T6.2a DNS、T6.1/T6.2b/T4.10、T3.3 轮转、T5.5-T5.7、
  T4.8/T4.9 deferred、GC 崩溃安全、CI battery 子集、备份工具化。

## 6. 回滚红线

soak SK3 FAIL → 不打 tag (RSS 缺陷重开); 任一门禁 FAIL → 不发布;
sandbox/auth 安全回归 → 立即阻断; tag 后缺陷 → fix-forward
`v0.3.1-trial` (旧二进制不作回滚交付物)。
