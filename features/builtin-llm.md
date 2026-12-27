# builtin-llm (Q69, Q71; Initiatives 03–05 & 10)

First-class built-in `init-pro.io/v1 Llm` workload for the Zig+CUDA **ORLM** inference engine, symmetrical to `Agent` (`opencoder`) and `Router` (`openrusty`). Provides declarative multi-model GPU scheduling, `clone3` execution, live hot-swap, and automatic `openrusty` Router registration with `vllm-kv-scheduler` `body:cache_salt` KV-cache sticky affinity.

Decisions: [Q69 & Q71](../plans/init-pro/decisions-llm-and-games.md). Spec: [07b-builtin-llm-orlm.md](../plans/init-pro/plan/07b-builtin-llm-orlm.md). Ops runbook: kept out of the public repo (私有归档).

## Shape

- **API & CLI**: `crates/api/src/llm.rs` (`Llm`, `LlmSpec`, `LlmStatus`, `/status` subresource, short name `llm`); `crates/kubectl/src/llm_view.rs` (`kubectl get/describe llm` custom columns for engine, phase, GPUs, models, endpoint, throughput).
- **Binary Discovery & Staging**: `crates/runtime/src/orlm.rs` (`INIT_PRO_ORLM_BIN` → `<data_dir>/bin/orlm` + `.sha256` → `/opt/orlm/zig-out/bin/orlm`); `scripts/stage-orlm.sh`.
- **Execution & Lifecycle**: `crates/kubelet/src/llms*.rs` compiles `clone3` host-direct containers (`:ro` model mounts, isolated `:rw` spill dir, cgroup headroom), probes `/health`, `/v1/models`, `/metrics`, and runs in-place hot-swap (`POST /v1/models/{load,unload}`); `crates/controllers/src/controllers/llm.rs` + `teardown_hold/llm_hold.rs` prevents VRAM overlap during recreates.
- **Router & KV Affinity**: `crates/router/src/{plugins,llm_route,llm_watch,llm_http_watch,llm_gateway}.rs` embeds build-pinned `vllm-kv-scheduler.wasm` (`body:cache_salt` / `prompt_cache_key` / `session_id` / `/sessions/<salt>`), exposed on `--llm-router-listen 0.0.0.0:8180` (`node02` & `node04`) and Ingress `http(s)://llm.k3as.local/` + `http(s)://192.0.2.57/llm/`.

## Live Cluster Footprint & Verification

- **Live deployment**: two ORLM `Llm` workloads (multi-model, hot-swappable) serving through the `openrusty` Router on a 3×V100-class GPU node; example manifests are kept out of the public repo.
- **Offline CI Gate (in `all-gates.sh` BATTERY)**: `scripts/llm-router-e2e.sh` + `scripts/lib/fake-orlm.py` (`LR1`–`LR8`, 8/8 PASS).
- **Real Hardware Gate (opt-in)**: real-GPU evidence `RG1`–`RG4` on 3×V100 hardware (`orlm_patrol.py` 12/12 PASS + multi-model switching); harness and evidence are kept out of the public repo.
