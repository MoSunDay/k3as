# init-pro `v0.3.3-trial` 发布说明

发布口径：**内网单租户试用上线（安全加固 + 全量 e2e 门禁闭环版）**（承接 `v0.3.2-trial`，部署基线见 `docs/trial-deploy-baseline.md`）。

## 1. 交付产物

- 二进制（Rust 1.95.0 / `--release --locked --offline`，`version = "0.3.3"`, `rust-version = "1.95"`）：
  - `target/release/init-pro`（multicall：`server`/`agent`/`kubectl`/`ctr`/`crictl`/`containerd`/`etcd`/`flannel`）
  - `target/release/agent-runner`（Q63 hardened 沙箱专用执行器）
- 清单：`target/release/init-pro-release.json`（由 `scripts/release-verify.sh --offline` 在 `v0.3.3-trial` tag 上编译生成，并经 `--verify` 复核）。

## 2. 相对 `v0.3.2-trial` 的增量闭环

### 2.1 新增真线安全 e2e 门禁（`scripts/security-e2e.sh`）
已登记至 `e2e/cases.d/xc-security.toml` 并纳入 `scripts/all-gates.sh` 默认 `BATTERY`（23 项），逐项针对运行中的真实 `init-pro` 二进制验证 `SEC1`–`SEC8`：
- `SEC1`: TLS 慢速连接并发（6 路慢连接无队头阻塞）、`0600` 私钥、10 年有效期、`openssl verify -x509_strict` 与 Python 3.13 严格验签、重启后持久 CA 复用；
- `SEC2`: RBAC 子资源隔离（`pods` 不得调 `pods/log` / `pods/exec`）、`watch=true` 鉴权拦截（403）、tunnel fail-closed 与 `system:node:<name>` 节点归属隔离；
- `SEC3`: Pod 准入 8 类路径穿越/NFS 参数注入/容器名/env 引用拦截（422）及 `pods/log`/`exec` `?container=` CRLF/穿越拦截（400）；
- `SEC4`: 全链路 HTTPS+Token builtin agent 注册、kubelet `:10250` Bearer 鉴权（401/200）及 Apiserver 401 自动反向隧道回退、Secret `0600` 落盘与过期 key 自动清理、`pods/exec` `NoNewPrivs=1`；
- `SEC5`: Anyhome NFSv3 真线 ONC-RPC 协议测试（`..` 穿越拒绝、符号链接文件/目录读写删改逃逸拒绝、`READ(u64::MAX, u32::MAX)` 零 OOM）；
- `SEC6`: Embedded Registry 随机 32-hex upload UUID、PATCH/PUT 仓库名校验（400）、超 4 MiB manifest 拒绝（413）；
- `SEC7`: HTTPS 模式 `flannel` kubeconfig 嵌入 `certificate-authority` 且权限为 `0600`；
- `SEC8`: Builtin 镜像拉取器拒绝 `@sha256:` 伪造字节（digest-pinning）与恶意 registry 穿越 `layer.digest`。

### 2.2 全量 e2e 过程中检出并修复的 3 项真实缺陷
| 模块 | 问题 | 修复 |
|---|---|---|
| `apiserver/src/tls.rs` | `rcgen 0.13` 默认未写 X.509 `Authority Key Identifier (AKI)`，OpenSSL 3.2+ / Python 3.13 `VERIFY_X509_STRICT` 客户端验签失败 | CA 与叶证书显式开启 `use_authority_key_identifier_extension = true`，新增 DER OID 回归单测 |
| `api/src/rbac/mod.rs` | `Subject.api_group` 与 `RoleRef.api_group` 缺 `#[serde(default)]`，省略 `subjects[].apiGroup` 的标准 K8s `RoleBinding` 被静默丢弃 | 补充 `#[serde(default)]` 并新增 `User`/`ServiceAccount` 无 `apiGroup` 回归单测 |
| `nsrun/src/{sys/process,child,exec_relay}.rs` | `execve(2)` 保留父进程 `SIG_IGN`（Rust 默认 `SIGPIPE` 或外层 `SIGTERM`/`SIGINT`），导致容器内管道或 PID 1 trap 失效 | 参照 `runc`/`crun` 在 pause/`execve`/`exec_relay` 前无条件复位 `SIGTERM`/`SIGINT`/`SIGHUP`/`SIGQUIT`/`SIGPIPE` 为 `SIG_DFL`（零新增 `unsafe`） |

同步修复：`scripts/{netpol,flannel}-e2e.sh` 补充直连 kubelet `:10250` 的 `Authorization: Bearer dev` 请求头；`scripts/engine-selftest.sh` 修复 E11 `SIGTERM` 与 PID 1 trap 安装竞态及 E9 清理延迟。

## 3. 全量验证矩阵（2026-12-10，`node04` 隔离命名空间，零影响宿主机活体 agent）

完整执行 `scripts/all-gates.sh`：**`totals: gates=11 rows=34 fails=0 skips=0`**（S40c CNI 零残留守卫 PASS）：
- Gate 1–6：`cargo fmt --check` PASS、`cargo build --workspace --locked` PASS、`cargo test --workspace --locked` **2372 passed / 0 failed / 0 ignored**、`cargo clippy --workspace --all-targets --locked -- -D warnings` 0 warnings、`unsafe-audit.sh` PASS、`engine-singlethread-check.sh` PASS；
- Gate 7 (`golden-conformance.sh`)：**97 passed / 0 failed**（完整覆跑此前因宿主机 `cni0` 跳过的 `G25`/`G26`/`G30`/`G60–G66`/`G80–G82` 真实容器栈断言；仅离线 `g24` 外网 pause 拉取跳过）；
- Gate 8 (23/23 `BATTERY` 全绿，0 skipped suites)：含 `netpol-e2e` (13/0)、`flannel-e2e` (10/0，仅远端双节点 F7/F8 按门控跳过)、`service-traffic-e2e` (11/0)、`resources-e2e` (12/0)、`probe-e2e` (6/0)、`pod-env-e2e` (5/0)、`builtin-image-e2e` PASS、`builtin-hostroot-e2e` PASS、`sandbox-e2e` (38/0)、`auth-e2e` (7/0)、`security-e2e` (8/0)、`soak-e2e` (45s) PASS 等全部 23 项；
- Gate 9 (`e2e-coverage.sh --logs`)：**47 suites / 329 cases / 36 logs verified / 0 skipped suites / 0 uncovered**；
- Gate 10 (`cli-flag-parity-test.sh`)：**32 passed / 0 failed**；
- 发布制品校验：`scripts/release-verify.sh --offline` + `--verify` 在 `v0.3.3-trial` tag 上通过，并对 `target/release/init-pro` 执行了 `security-e2e` / `netpol-e2e` / `service-traffic-e2e` 实跑复核。

## 4. 已知试用边界（设计口径，Q67/Q68 登记）

1. 单租户一集群、单 server 无 HA、无 Cluster DNS；内嵌 Registry / Anyhome 默认仅绑 loopback、无协议认证；
2. 跨机两节点真机验收（`acceptance-2node`、`flannel-e2e` F7/F8）、3 小时连续 soak（TLC-3）及真机 GPU 验收（TLC-10）需在目标双机/GPU 环境执行；
3. `vendor/versions.toml` 当前钉在 `containerd 1.7.20` / `runc 1.1.13`；`authz_bootstrap.rs` 默认赋予 `system:nodes` 通配权限（节点最小权限收敛归 T3.3）。
