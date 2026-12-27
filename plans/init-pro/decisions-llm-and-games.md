# Architecture Decision Records: Built-in Llm (ORLM), GPU Management & clone3 Games (Q69–Q72)

Split from `plans/init-pro/decisions.md` to keep ADR modules concise and under the 400-line new-file cap. All four decisions below are **LOCKED** as of `2026-12-12` and correspond to implemented, live-verified components in `k3as` (`init-pro`).

---

## Q69 — First-Class Built-in `init-pro.io/v1 Llm` Workload for ORLM (LOCKED 2026-12-12)

- **Context**: `k3as` already treats `opencoder` as first-class `Agent` (Q35/Q37) and `openrusty` as built-in `Router` (Q32). Managing Zig+CUDA `orlm` inference servers via raw `Deployment` YAML lost GPU partition safety, Host-RAM multi-model hot-swap, and automatic Router registration.
- **Decision**:
  1. Introduce `init-pro.io/v1` resource `Llm` (plural `llms`, short name `llm`, namespaced, subresource `/status`) with typed `spec.{engine, gpu, models[], runtime, serve}` and `status.{phase, endpoint, allocatedGpus, loadedModels, residentModels, metrics, conditions}`.
  2. `kubelet::llms` resolves `orlm` via strict precedence (`INIT_PRO_ORLM_BIN` → `<data_dir>/bin/orlm` with SHA-256 sidecar → `/opt/orlm/zig-out/bin/orlm`), compiles `clone3` host-direct specs with `:ro` model mounts and isolated `:rw` `<spill_dir>/<ns>/<name>`, probes `/health` + `/v1/models` + `/metrics`, and supports declarative in-place hot-swap (`POST /v1/models/{load,unload}`).
  3. `controllers::llm` enforces a GPU recreate teardown-hold gate (`teardown_hold::llm_hold`) so replacement launches never overlap VRAM with a terminating replica.
- **Verification**: `crates/controllers/tests/llm_lifecycle.rs`, `crates/scheduler/tests/llm_scheduling.rs`, `scripts/llm-router-e2e.sh` (LR1–LR8), `RG1`–`RG4` + 3×V100 真机 `orlm_patrol.py` 12/12 (harness 私有归档).

---

## Q70 — Unified `Pod + Llm` GPU Ledger v2 & Rich Topology Labels (LOCKED 2026-12-12)

- **Context**: Both ordinary Pods (`nvidia.com/gpu`) and `Llm` resources allocate physical GPUs on heterogeneous nodes (Ada `sm_89`, Volta `sm_70`, Turing `sm_75` classes). Separate trackers caused double-booking and restart lease drops.
- **Decision**:
  1. Share a single `kubelet::gpu::GpuHandle` (`gpu-ledger.json` schema v2 with v1 auto-migration and atomic `sync_all` writes) across `kubelet` Pods and `kubelet::llms`.
  2. Publish per-GPU topology (`gpu.init-pro.io/{vendor,arch,product,vram-mib,count}`) and deadband-debounced live telemetry (`vramUsedMib`, `utilizationPct`, `temperatureC`, `activePids`).
  3. Gate node-agent startup reconciliation behind `WaitForCacheSync` (`desired_synced`) so restarting `k3as-node-agent` never evicts active GPU leases, and compute cluster free GPUs via `node_gpu_capacity_and_used` (preventing double-deduction).
- **Verification**: GPU1–GPU6 real-hardware acceptance report (三节点异构真机全量验收, 保留在私有归档), `crates/kubelet/src/gpu/*_tests.rs`, `scripts/llm-router-e2e.sh` (LR6–LR8).

---

## Q71 — Controlled `openrusty` WASM Plugin Boundary & Unified Dual-Entry Gateway (LOCKED 2026-12-12)

- **Context**: `openrusty` embeds a WASM plugin runtime (`vllm-kv-scheduler.wasm`) for `body:cache_salt` KV-cache affinity, and simultaneously replaces host Nginx for all 5 games (HTTP/HTTPS/WS/WSS).
- **Decision**:
  1. **Controlled WASM allowlist**: only build-pinned `crates/router/assets/vllm-kv-scheduler.wasm` (verified via `.sha256`, materialized into a private `0700` dir) may load; arbitrary user-supplied WASM paths are rejected.
  2. **Dedicated LLM plane + Unified Ingress plane**: expose `--llm-router-listen 0.0.0.0:8180` (storage LIST+WATCH on `node02`, HTTP LIST+WATCH on `node04`) AND unified Ingress `--ingress-listen 0.0.0.0:80` + `--ingress-tls-listen 0.0.0.0:443` (ALPN `http/1.1` for WSS, Router CA persisted at `node02:/opt/k3as/server/server/router-tls/ca.crt`).
  3. **Game gateway annotations & WS Host parity**: support `strip-prefix` (`"true"` or explicit `"/<game>"`), `response-headers` (COOP/COEP, security headers), `deny-paths` + `deny-status`, `ws-idle-timeout`, `timeout-ms`, and preserve `X-Forwarded-Host` as upstream WS `Host` (`crates/router/src/gate.rs` + `openrusty-server/src/ws.rs`).
- **Verification**: router topology live verification `5/5` (`ROUTER_TOPOLOGY_VERIFY_ALL_PASS`, private harness 私有归档), `scripts/llm-router-e2e.sh` (LR3–LR5).

---

## Q72 — Full `clone3` Containerization & Zero-Secret Ops for 5 Cluster Games (LOCKED 2026-12-12)

- **Context**: Five tenant game workloads previously ran as ad-hoc Docker containers, systemd units, host Nginx sites, and manual `iptables` DROP rules across two nodes.
- **Decision**:
  1. **Node-pinned `:ro,noexec` asset anchors**: mount multi-GB per-game assets locally via `init-pro.io/host-mounts` `:ro` (kernel `MS_NOEXEC`) rather than `anyhome` NFS; place executable binaries in host `/usr/local/bin/` or staged `CLONE_NEWNET` rootfs.
  2. **Network isolation via `CLONE_NEWNET` (`init-pro.io/rootfs: "host"`)**: stage minimal host rootfs images (`mu-runtime`, `game-static-runtime`) for private flannel Pod IP + isolated loopback `127.0.0.1`, eliminating manual `enp5s0` `iptables` rules; use `init-pro.io/rootfs: "/"` + headless TCP Services for games requiring direct host TCP ports (per-game TCP ports; per-game inventory kept in a private archive).
  3. **Pure-functional static server (`tools/game-static`)**: `#![forbid(unsafe_code)]`, 64KB `ReaderStream` Range 206 streaming (`~4–13MB VmRSS` for 314MB PCK), gzip, `--allow-symlink-root`, and SPA fallback, replacing host Nginx entirely.
  4. **Zero-secret & read-only backup contract**: inject all credentials strictly via `k3as Secret` (plain-string `Secret.data`), gate manifests with a static credential scanner, and run daily read-only `CronWorkflow` backups verified by isolated restore drills.
- **Verification**: recorded patrol (`49/49 PASS`) / host-cleanup / per-game router e2e verification (private harness 私有归档, all PASS).
