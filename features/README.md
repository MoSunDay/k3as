# Feature index

Concise cards, not specs. Detailed specs live in `plans/init-pro/plan/*.md`;
status of record lives in `plans/init-pro/index.md`.

| Feature | Status | Card | Owner layer | Key files |
|---------|--------|------|-------------|-----------|
| discovery-api | done (T1.1 + T1.2a) | [card](discovery-api.md) | api, apiserver | `crates/api/src/discovery.rs`, `crates/apiserver/`, `golden/` |
| router-data-plane | done / M1 (T5.1-T5.4) | [card](router-data-plane.md) | router | `crates/router/` |
| storage-layer | landed (T2.1/T2.2/T2.3) | [card](storage-layer.md) | storage | `crates/storage/` (`backend.rs`, `embedded.rs`, `rdb_backend/`) |
| controllers | done (T3.1a+T3.1b) | [card](controllers.md) | controllers | `crates/controllers/`, `crates/cli/src/runtime.rs` |
| scheduler | done (T3.2) | [card](scheduler.md) | scheduler | `crates/scheduler/`, `crates/apiserver/src/binding.rs` |
| server-side-apply | done (T1.2c) | [card](server-side-apply.md) | api, apiserver | `crates/api/src/apply/`, `crates/apiserver/src/apply.rs` |
| containerd-runtime | done (T4.1) | [card](containerd-runtime.md) | runtime, multicall | `crates/runtime/`, `crates/multicall/src/lib.rs`, `vendor/versions.toml` |
| builtin-engine | done (T4.11-T4.14, Q48-Q55) | [card](builtin-engine.md) | nsrun, engine, engine-proto, engine-client, kubelet, init-pro | `crates/nsrun/`, `crates/engine*/`, `crates/kubelet/src/engine/`, `scripts/builtin-image-e2e.sh`, `scripts/builtin-hostroot-e2e.sh` |
| delivery-plane | done (T8.1-T8.4, Q56/Q57; T8.5 draft Q58) | - (see SSOT: `plans/init-pro/plan/08-delivery.md`) | registry, router, controllers, api, cli | `crates/registry/src/{client,tarimg}.rs`, `crates/router/src/split.rs`, `crates/controllers/src/controllers/pipeline/` |
| kubelet | Scope A+B+C done (T4.2 closed, Sprint 24) | [card](kubelet.md) | kubelet, apiserver, runtime | `crates/kubelet/`, `crates/apiserver/src/pod_status.rs`, `scripts/build-pause-image.sh` |
| multicall-cli | done (T0.1, T0.4) | - (see SSOT) | multicall, cli | `crates/multicall/`, `crates/cli/` |
| build-bundling | done (T0.2) | - (see SSOT) | vendor | `crates/vendor/`, `crates/init-pro/build.rs` |
| registry | done (T6.3, Q40) | [card](registry.md) | registry, cli | `crates/registry/`, `crates/cli/src/runtime.rs`, `scripts/registry-e2e.sh` |
| anyhome-pod-mounts | done (T7.5, Q43) | [card](anyhome-pod-mounts.md) | apiserver, cli | `crates/apiserver/src/pod_workspace.rs`, `crates/cli/src/anyhome_keeper.rs`, `scripts/anyhome-e2e.sh` |
| workflow-engine-extraction | done (T7.3, Q42) | [card](workflow-engine-extraction.md) | api, controllers | `crates/api/src/argoproj.rs`, `crates/controllers/src/controllers/workflow_bridge.rs` |
| servicelb | done (T4.3 Scope B / T5.6, Q41) | [card](servicelb.md) | controllers, router | `crates/controllers/src/controllers/service_lb.rs`, `crates/router/src/servicelb.rs` |
| builtin-llm | done (ORLM Llm + Router cache_salt, Q69/Q71) | [card](builtin-llm.md) | api, runtime, kubelet, controllers, router, kubectl | `crates/api/src/llm.rs`, `crates/kubelet/src/llms*.rs`, `crates/router/src/llm_*.rs`, `scripts/llm-router-e2e.sh` |
| gpu-management | done (T7.2 NVIDIA GPU1-GPU6, Q61/Q70) | [card](gpu-management.md) | kubelet, scheduler | `crates/kubelet/src/gpu/`, `crates/scheduler/src/gpu_{policy,score}.rs`, `scripts/inference-fake-e2e.sh` |

Notes:
- Cards summarize what an agent needs to orient quickly; they point back to
  the SSOT for detail. multicall-cli and build-bundling have no dedicated
  card yet - read their T0.1/T0.4/T0.2 entries in `plan/00-foundation.md`.
- The kubelet card tracks T4.2: Scope A+B+C are all done — T4.2 closed
  at Sprint 24 (Q31; `kubectl logs/exec` over the apiserver relay).
  See `agents.md` and root `CHANGELOG.md` for the close-out.
- anyhome-pod-mounts / workflow-engine-extraction / servicelb cards
  landed with the Q41/Q42/Q43 close-out (2026-11-10); specs stay in
  `plan/07-agent-scheduling.md`, `plan/04-node.md`,
  `plan/05-ingress-lua.md`.
- Sprint-level history: `CHANGELOG.md`. Feature-level deltas: [changelog.md](changelog.md).
