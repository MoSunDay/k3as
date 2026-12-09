# Release Notes — `v0.3.1-trial` (内网试用上线安全加固版)

状态: **tag `v0.3.1-trial` 本地定稿**（口径沿用 Q67：受控内网试用上线，非通用多租户公网 GA）。配套部署基线见 `docs/trial-deploy-baseline.md`。

## 1. 本次发布物

- 真实 `--release` 剥离二进制（`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`, `panic = "abort"`）：
  - `target/release/init-pro`（multicall：`server`/`agent`/`kubectl`/`ctr`/`crictl`/`containerd`/`etcd`/`flannel`）
  - `target/release/agent-runner`（Q63 hardened 沙箱专用执行器）
- 清单：`target/release/init-pro-release.json`（由 `scripts/release-verify.sh` 真实构建并登记，`--verify` 复核通过）。
- 容器镜像：`Dockerfile` 运行阶段现包含 `init-pro`、`agent-runner` 及运行依赖 `ca-certificates`/`iproute2`/`iptables`/`nfs-common`，缺省仍绑定 `127.0.0.1`。

## 2. 本次关闭的安全与稳定性阻塞项

| 级别 | 模块 | 修复摘要 |
|---|---|---|
| P0-1 | `api` / `kubelet` | 阻断 Pod 卷名 / ConfigMap / Secret 名路径穿越（`emptyDir` 挂载 `/`、跨命名空间 Secret 逃逸）及 NFS 参数注入；Secret 落盘 `0600` 并清理已删除 key |
| P0-2 | `cli` (`anyhome`) | NFSv3 `DirFs`/`FSMap` 补齐文件名校验、导出根边界与符号链接读写拦截、`READ` 1 MiB 封顶与饱和偏移算术、消除 VFS `.unwrap()` panic 及目录重命名子路径刷新 |
| P0-3 | `apiserver` (`tls`) | `TlsListener` 改为有界并发（64）+ 10s 握手超时，消除单个慢 TCP 连接头阻塞整个 TLS 控制面 |
| P0-4 | `apiserver` / `kubelet` / `cli` | TLS CA/叶证书持久化复用（`server-ca.key`/`serving.key` `0600`，SAN 变更自动复用同 CA 重签）；agent/kubelet/keeper/tunnel 全链路支持基于单一 `rustls` 栈的校验 HTTPS（`INIT_PRO_SERVER_CA` 或 `<data-dir>/server/tls/server-ca.crt`） |
| P0-5 | `apiserver` (`authz`, `tunnel_http`) | RBAC 补齐 `watch=true|True`、按 `<resource>/<subresource>` 隔离 `pods/exec`/`pods/log`、`namespaces/{status,finalize}` 保持集群作用域、`/api/v1/nodes/*/tunnel/*` 等深层路径 fail-closed，且强制 `system:node:<name>` 节点隧道归属 |
| P0-6 | `kubelet` / `apiserver` / `nsrun` / `engine` | kubelet `:10250` 在启用 `--token` 时强制校验 Bearer 鉴权（直连 401 自动经由已鉴权反向隧道回落）；`exec` 完整继承容器 `uid`/`gid`/`caps`/`no_new_privs`/cgroup 并重装 `PR_SET_PDEATHSIG` |
| P0-7 | `nsrun` (`mount`) | 只读 bind mount 通过 `inroot::open` securejoin 重开，阻断镜像符号链接绕过 `readOnly: true` |
| P1/P2 | `kubelet` / `router` / `controllers` / `registry` / `cli` / `api` / `Dockerfile` | 镜像层解压 4 GiB 封顶 + 剥离 SUID/SGID + 越界相对符号链接拦截；kubelet 1 MiB 请求体上限 + 32 MiB 日志尾窗读取；`flannel` kubeconfig `0600`；`router` 私有 `0700` 无插件目录；`pipeline` 阻断 `-` 参数注入与远程 URL context；`registry` 上传 8 GiB 封顶 + 随机 UUID + repo 名校验；`api::argoproj` 补齐 `CronWorkflow` re-export 修复冷构建；`G23` stub 启动同步消除竞态 |

## 3. 验证记录（2026-12-09，`node04`）

- **link_repos 锁钉：** `scripts/bootstrap-link-repos.sh` 6/6 锁钉校验通过（无脏改、无漂移）。
- **静态与单元测试：**
  - `cargo fmt --check` (workspace members): **PASS**
  - `cargo clippy --workspace --all-targets --locked -- -D warnings`: **PASS (0 warnings)**
  - `scripts/unsafe-audit.sh`: **PASS**（Q48 边界保持零新增 `unsafe`）
  - `scripts/engine-singlethread-check.sh`: **PASS**
  - `scripts/e2e-coverage.sh`: **PASS**（46 suites / 321 cases / 0 uncovered）
  - `scripts/cli-flag-parity-test.sh`: **PASS**（32/32）
  - `cargo test --workspace --locked`: **2358 passed / 0 failed / 0 ignored**（+26 新增安全回归测试）
- **一致性与端到端门禁：**
  - `scripts/golden-conformance.sh`: **75 passed / 0 failed**（宿主机运行活体 `/root/k3as-d` agent PID 2438 占用 `cni0` `10.244.0.1`，相关 containerd-cni 条目按共存策略干净 SKIP）
  - Host-safe domain e2e（19 项）: **16 PASS / 3 SKIP / 0 FAIL**（含 `engine-selftest` 33/0、`builtin-runtime-e2e`、`registry-e2e`、`delivery-e2e`、`anyhome-e2e`、`agent-exec-e2e`、`builtin-image-e2e`、`builtin-hostroot-e2e`、`sandbox-e2e`、`inference-fake-e2e`、`auth-e2e`、45s `soak-e2e`；`service-traffic-e2e`/`flannel-e2e`/`netpol-e2e` 干净 SKIP）。
  - 为避免触碰宿主机活体 `/root/k3as-d` agent（PID 2438）持有的 `cni0` 与 `INIT-PRO-NPOL-*` iptables 链，本次未在 `node04` 宿主执行 `probe-e2e.sh`、`pod-env-e2e.sh`、`resources-e2e.sh`；建议在无活体集群的洁净节点补跑完整 `scripts/all-gates.sh`。
- **真实 Release 构建与冒烟：** 由 `scripts/release-verify.sh` 在 `v0.3.1-trial` tag 上直接编译并生成 `target/release/init-pro-release.json`，随后以 `INIT_PRO_BIN=target/release/init-pro` 执行 `release-verify --verify` 与发布二进制冒烟复核。

## 4. 仍保留的已知边界（务必知悉）

1. **长时 Soak：** 本次执行了 45s `soak-e2e.sh` 回归；若要求完整 TLC-3 3 小时证据，需在洁净节点执行 `SOAK_SECONDS=10800 scripts/soak-e2e.sh`。
2. **宿主机容器运行时组件版本 (`vendor/versions.toml`)：** 当前仍钉在 `containerd 1.7.20` 与 `runc 1.1.13`（存在上游已知 CVE）；若启用 containerd 模式对外承接半可信负载，建议单独窗口升级 vendor 锁钉并复验 SHA256/SBOM。
3. **硬件推理链路（TLC-10）：** 真机 GPU（HD/GPU6/INF6）证据尚未入库，inference 仍按 **fake-scope only** 口径交付。
4. **架构非目标（沿用 Q67 试用边界）：** 单 server 无 HA、无 Cluster DNS、内置 registry 无独立认证（仅限可信内网或 loopback）、hardened Agent 沙箱默认禁止外网真实 LLM egress。
