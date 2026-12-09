# Release Notes — `v0.3.2-trial` (第二轮对抗审计全量收口版)

状态: **tag `v0.3.2-trial` 本地定稿**（受控内网试用上线口径，延续 `v0.3.1-trial` 并在第二轮深度对抗复审后完成 P0/P1/P2 全量收口）。配套部署基线见 `docs/trial-deploy-baseline.md`。

## 1. 本次发布物

- 真实 `--release` 剥离二进制（workspace `version = "0.3.2"`, `rust-version = "1.95"`）：
  - `target/release/init-pro`（multicall：`server`/`agent`/`kubectl`/`ctr`/`crictl`/`containerd`/`etcd`/`flannel`）
  - `target/release/agent-runner`（Q63 hardened 沙箱专用执行器）
- 清单：`target/release/init-pro-release.json`（由 `scripts/release-verify.sh --offline` 在 `v0.3.2-trial` tag 上真实编译登记，并经 `--verify` 复核）。
- 容器镜像：`Dockerfile` 构建器已与 `Cargo.lock` 实际 MSRV 对齐至 `rust:1.95-bookworm`（`RUSTUP_TOOLCHAIN=1.95.0`）。

## 2. 第二轮对抗审计关闭项（相对 `v0.3.1-trial`）

| 级别 | 模块 | 修复摘要 |
|---|---|---|
| P0-1 | `cli` (`anyhome_vfs`, `anyhome_dirfs`, `anyhome_keeper`) | 新增 `ensure_dir_within_root`，阻断通过 NFSv3 符号链接目录在 `remove`/`rename`/`lookup`/`create`/`readdir`/`readlink` 逃逸修改或窃取宿主机文件；`anyhome_keeper` 改为逐级校验真实目录 + `create_new` 写 `prompt.md` |
| P0-2 | `apiserver` (`pod_io`, `kubelet_hop`) | `pods/log` 与 `pods/exec` 校验 `?container=` 单段安全名、`pod_uid` 及 `InternalIP`（强制 `IpAddr`）；`call_kubelet_with_auth` 纵深拦截 HTTP 请求行/请求头 CRLF 与控制字符注入 |
| P0-3 | `api` / `kubelet` (`validate`, `engine/logs`, `engine/spec`) | 准入校验 `containers[].name`/`initContainers[].name`；builtin 引擎 `logs::log_file` 拒绝绝对路径、分隔符与 `..`，杜绝容器日志路径穿越写宿主机文件 |
| P0-4 | `kubelet` (`engine/image/{reference,pull,cas,layers}`) | `fetch_manifest` 强制比对内容 SHA-256 与请求固定摘要（修复 `@sha256:` 与 OCI Index 子项 digest-pinning 绕过）；下载/查库/解压前严格校验 `sha256:<64hex>` 与 CAS 路径段，阻断恶意 registry 路径穿越 |
| P1-5 | `Dockerfile` / `Cargo.toml` / `scripts` | 对齐真实依赖树 MSRV（`wasmtime 48.0.1` 要求 `1.95.0`）：升级 `Dockerfile` 为 `rust:1.95-bookworm` + `RUSTUP_TOOLCHAIN=1.95.0`、`Cargo.toml` 为 `rust-version = "1.95"` 与 `version = "0.3.2"` |
| P1-6 | `cli` (`flannel`) | `ensure_kubeconfig` 针对 `https://` Apiserver 自动注入 `certificate-authority`（`INIT_PRO_SERVER_CA` 或 `<data-dir>/server/tls/server-ca.crt`，权限 `0600`），修复 `--tls-san` 模式下 `flanneld` 证书校验失败问题 |
| P1-7 | `api` / `kubelet` (`validate`, `env_fetch`) | 补齐 `env[].valueFrom.{configMapKeyRef,secretKeyRef}.name` 与 `envFrom[].{configMapRef,secretRef}.name` 的准入与运行时双重路径段校验 |
| P2-8 | `kubelet` (`http/client`) | 为 `request_ct` 增加 32 MiB 响应体上限、为 `watch` 增加 64 KiB 响应头上限，并增加请求参数 CRLF/控制字符校验 |
| P2-9 | `apiserver` (`tls`) | 自签 CA 与叶证书显式设置当前 UTC 前 1 天至 +10 年有效期，取代 `rcgen` 默认的 `1975..4096` 窗口 |
| P2-10 | `Cargo.toml` / `scripts` | 同步工作区版本号 `0.3.2`（`kubeletVersion` 改用 `CARGO_PKG_VERSION`）；`probe-e2e`/`pod-env-e2e`/`resources-e2e` 补充 `--disable-network-policy` 保护宿主机活体 agent `INIT-PRO-NPOL-*` 链 |

## 3. 验证记录（2026-12-09，`node04`）

- `cargo fmt --check`: **PASS**
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: **PASS (0 warnings)**
- `scripts/unsafe-audit.sh`: **PASS**（Q48 零新增 `unsafe`）
- `scripts/engine-singlethread-check.sh`: **PASS**
- `cargo test --workspace --locked`: **2370 passed / 0 failed / 0 ignored**（+12 新增安全回归测试）
- `scripts/e2e-coverage.sh`: **PASS**（46 suites / 321 cases / 0 uncovered）
- `scripts/cli-flag-parity-test.sh`: **PASS**（32/32）
- `scripts/golden-conformance.sh`: **PASS**（75/0）
- 核心安全与运行时 e2e（12 项：`multicall-selftest`, `apiserver-discovery-parity`, `graceful-shutdown-test`, `engine-selftest`, `builtin-runtime-e2e`, `durability-e2e`, `registry-e2e`, `anyhome-e2e`, `builtin-image-e2e`, `builtin-hostroot-e2e`, `sandbox-e2e` 38/0, `auth-e2e` 7/0）: **12/12 PASS / 0 FAIL**
- 真实 `--release` 构建、清单核验及发布二进制冒烟：由 `scripts/release-verify.sh --offline` 与 `--verify` 在 `v0.3.2-trial` tag 上完成。

## 4. 仍保留的已知试用边界（设计口径，非未修缺陷）

1. `authz_bootstrap.rs` 默认赋予 `system:nodes` 通配 `*/*/*` 权限（节点最小权限收敛归 T3.3）；
2. `--builtin-rootfs` 默认 `host`，允许 `init-pro.io/rootfs: "/"` 注解的 Pod 直跑宿主机根文件系统（适用于受控单租户/受信任 GPU 工作负载）；
3. 内嵌 Registry（`127.0.0.1:15000`）与 Anyhome NFS（`127.0.0.1:11111`）默认仅绑 loopback、无协议认证；对外暴露须前置鉴权网关或限定可信内网；
4. `vendor/versions.toml` 仍钉在 `containerd 1.7.20` / `runc 1.1.13`，且真机 GPU 证据（TLC-10）与 3 小时 soak（TLC-3）需在洁净目标环境补齐。
