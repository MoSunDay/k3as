# gpu-management (T7.2, Q61, Q70)

Whole-GPU host-direct inventory, rich topology/telemetry publication, unified `Pod + Llm` atomic lease ledger, and heterogeneous arch/VRAM-aware scheduling without external device plugins.

Decisions: [Q61](../plans/init-pro/decisions.md), [Q70](../plans/init-pro/decisions-llm-and-games.md). Real-hardware evidence: [gpu6-real-hardware-report-2026-12-12.md](../plans/init-pro/ops/gpu6-real-hardware-report-2026-12-12.md).

## Shape

- **Discovery & Topology**: `crates/kubelet/src/gpu/{inventory,topology,telemetry}.rs` detects NVIDIA/AMD devices (with 3s `TOOL_TIMEOUT` + `kill_on_drop`, PCI-path dedup excluding display-only `radeon`), publishes `gpu.init-pro.io/{vendor,arch,product,vram-mib,count}` node labels and deadband-debounced per-GPU telemetry (`vramUsedMib`, `utilizationPct`, `temperatureC`, `activePids`). Supports `--gpu-inventory fake:nvidia.com/gpu:<N>` for offline CI.
- **Unified Ledger v2**: `crates/kubelet/src/gpu/{lease,ledger}.rs` maintains a single `gpu-ledger.json` shared across Pods and `Llm` workloads (v1→v2 auto-migration, explicit `deviceIndices`, contiguous multi-GPU preference, atomic `sync_all`). `kubelet::runner` waits for `desired_synced` (`WaitForCacheSync`) so agent restarts preserve live leases.
- **Device Injection**: `crates/kubelet/src/gpu/device.rs` validates `/dev/nvidia*` before start, sets `CUDA_VISIBLE_DEVICES` + `NVIDIA_DRIVER_CAPABILITIES=compute,utility`, and maps allocated physical indices to logical `0..k-1`.
- **Heterogeneous Scheduler**: `crates/scheduler/src/{gpu_policy,gpu_score}.rs` filters by `computeArch` / `minVramMiB` / `product`, scores `BinPack` vs `VramHeadroom`, and computes free GPUs via `node_gpu_capacity_and_used` (no double-deduction on multi-GPU nodes).

## Live Fleet & Verification

- **Fleet**: `node02` (1× RTX 4060 Ti `sm_89`), `node03` (3× V100 `sm_70`, 3/3 allocated to ORLM), `node04` (1× RTX 2080 Ti `sm_75`).
- **Gates**: `crates/scheduler/tests/{gpu_scheduling,llm_scheduling}.rs`, `scripts/inference-fake-e2e.sh`, `scripts/llm-router-e2e.sh` (LR1/LR2/LR6/LR7/LR8), `scripts/llm-real-gpu-e2e.sh` (RG1).
