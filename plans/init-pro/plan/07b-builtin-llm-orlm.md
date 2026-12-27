# Layer 7b — Built-in `Llm` (ORLM) & Unified Game `clone3` Platform

Extension companion to `07-agent-scheduling.md` (split to keep files under the 800-line cap). Documents the landed ORLM built-in `Llm` inference track (Q69–Q71) and the 5-game `clone3` + `openrusty` Router migration track (Q72).

## Built-in `Llm` (ORLM) Evolution on Top of T7.2 & T7.6

- **Status**: **done** (`2026-12-12`, Initiatives `01`–`05` & `10-1`). Note: T7.6's separate llama.cpp/GGUF real-hardware item (`INF6`) remains tracked independently in `07-agent-scheduling.md`; production cluster inference runs on native ORLM (`init-pro.io/v1 Llm`).
- **Delivered Architecture**:
  1. **Control Plane**: `init-pro.io/v1 Llm` CRD (`crates/api/src/llm.rs`), apiserver CRUD/watch/status routing, `kubectl get/describe llm`, and `controllers::llm` + `teardown_hold::llm_hold`.
  2. **GPU & Node Plane**: shared `GpuHandle` ledger v2 (`Pod + Llm`), `kubelet::llms` `clone3` compiler (`:ro` weights, isolated spill dir, cgroup headroom, `/health` + `/v1/models` + `/metrics` probe loop, in-place hot-swap).
  3. **Router Plane**: build-pinned `vllm-kv-scheduler.wasm` (`body:cache_salt` sticky routing) in `crates/router/src/llm_*.rs`, dual-node LLM gateway (`node02:8180`, `node04:8180`) + unified Ingress (`llm.k3as.local` & `192.0.2.57/llm`).
  4. **Gates**: offline fake gate `scripts/llm-router-e2e.sh` (`LR1`–`LR8`, wired into `scripts/all-gates.sh` & `e2e/cases.d/l7-agent.toml`) + opt-in real-GPU hardware gate (`RG1`–`RG4`, 3×V100 真机 `orlm_patrol.py` 12/12; harness 与证据保留在私有归档).

## Full `clone3` Game Hosting Platform (Q72)

All 5 cluster games run in dedicated `game-*` namespaces behind the unified `openrusty` Ingress (`:80` / `:443`):
- Five tenants (`game-maple`, `game-mu`, `game-dhzg`, `game-xianmeng` + `xianforge-studio`, `game-kop`) are spread across the two hosting nodes; `game-mu` runs under `CLONE_NEWNET`. Per-game placement and manifests are kept out of the public repo (私有归档).
- Zero host Nginx sites remain on `node02`; zero game Docker containers remain on `node02`/`node04`.
- Daily read-only online backups via per-node `CronWorkflow` schedules + unified patrol harness (`49/49 PASS`; harness 保留在私有归档).
