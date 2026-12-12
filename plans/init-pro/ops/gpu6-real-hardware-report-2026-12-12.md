# T7.2 GPU6 Real-Hardware Verification Report (2026-12-12)

- **Scope**: NVIDIA real-hardware closure (`sm_70` / `sm_75` / `sm_89`) on the 3-node `k3as` (`init-pro 0.3.3`) `clone3` builtin cluster. AMD ROCm (`amd.com/gpu`) remains fake/offline-tested only until a dedicated `amdgpu` compute host is attached.
- **Release binary**: `init-pro` commit `ff9fa1d` (includes `d0a130a`, `426c8e5`, `8f71470`, `2530709`, `f4c7cd8`, `c7bf16c`, `ff9fa1d`), SHA-256 `cfcc45e1c3934a41671a702554919495d42c6eba3eb70ff923b7c465438a7c7e`.
- **Cluster Engine**: `--container-engine builtin --builtin-rootfs host --gpu-inventory auto --flannel-backend host-gw --cluster-cidr 10.244.0.0/16` on all 3 nodes.

## 1. Hardware Inventory & Live Telemetry (`GPU1` / `GPU5`)

| Node | IP | PodCIDR | GPUs (`nvidia.com/gpu`) | Product(s) | Compute Arch | VRAM / Card | Live Telemetry (`status.initProRuntime.gpus[]`) |
|---|---|---|---|---|---|---|---|
| `node02` | `192.168.31.57` | `10.244.1.0/24` | `1` | NVIDIA GeForce RTX 4060 Ti | `sm_89` | `8188 MiB` (`8 GiB`) | `vramUsedMib=7295`, `utilizationPct=12`, `temperatureC=40`, `activePids=[157177]` |
| `node03` | `192.168.31.224` | `10.244.2.0/24` | `3` | 2× Tesla V100-SXM2-32GB + 1× Tesla PG503-216 | `sm_70` | `32768 MiB` (`32 GiB`) | GPU0 `21540 MiB/45°C`, GPU1 `23218 MiB/47°C`, GPU2 `31956 MiB/47°C`, `numaNode=0`, `activePids` tracking live ORLM PIDs |
| `node04` | `192.168.31.159` | `10.244.0.0/24` | `1` | NVIDIA GeForce RTX 2080 Ti | `sm_75` | `22528 MiB` (`22 GiB`) | `vramUsedMib=15228`, `utilizationPct=0`, `temperatureC=37`, `activePids=[2785192]` |

- Managed labels published on all 3 nodes: `gpu.init-pro.io/{product,arch,vram-gib,count}`.
- Legacy display Radeon card (`driver=radeon`, `device=0x6759`) on `node03` excluded cleanly (`sysfs_vendor_counts` PCI dedup + `radeon` filter); zero phantom `amd.com/gpu`.
- Telemetry debounce deadband (`VRAM_DELTA_MIB=128`, `UTIL_DELTA_PCT=5`, `TEMP_DELTA_C=3`) verified in unit tests + live heartbeat semantics.

## 2. Gate Matrix (`GPU1`–`GPU6`)

| Gate | Live Hardware Test | Result |
|---|---|---|
| **GPU1** (JSON-pointer escape & strict capacity) | Heterogeneous Pods (`sm_70`/`sm_75`/`sm_89`) routed strictly to matching GPU nodes via `nvidia.com/gpu` + `gpu.init-pro.io/arch` + `min-vram-mib`; non-matching nodes rejected with `GpuArchMismatch`/`GpuVramInsufficient`. | **PASS** |
| **GPU2** (Whole-GPU exclusivity & env injection) | On `node03` (3×V100): `gpu6-n3-pp2` (`2` GPUs -> `CUDA_VISIBLE_DEVICES=0,1`, `INIT_PRO_GPU_LOGICAL_INDICES=0,1`) + `gpu6-n3-single` (`1` GPU -> `CUDA_VISIBLE_DEVICES=2`, `INIT_PRO_GPU_LOGICAL_INDICES=0`) filled `3/3`; 3rd Pod `gpu6-n3-overflow` stayed `Unschedulable` (`Insufficient nvidia.com/gpu`). On `node04` (`sm_75`) & `node02` (`sm_89`): `CUDA_VISIBLE_DEVICES=0`, `NVIDIA_DRIVER_CAPABILITIES=compute,utility`, `/dev/nvidia*`, cgroup v2 (`memory.max=268435456`, `cpu.max=50000 100000`), and `:ro` model bind mount (`Read-only file system`) verified via live `/exec`. | **PASS** |
| **GPU3** (Agent restart lease stability) | Restarted `k3as-agent.service` on `node04` while `gpu6-n4-persist` (`uid=29028cbd-...`, `since=1797044290`) was running AND on `node03` while `gpu6-n3-pp2` (`[0,1]`) + `gpu6-n3-overflow` (`[2]`) were running. Both nodes preserved exact physical device leases and original `since` across restart with zero false `teardown-complete`. | **PASS** |
| **GPU4** (Teardown release & reallocation) | Deleted `gpu6-n3-single` (`uid=864cdb23-...`) on `node03`: `teardown-complete` recorded in `status.initProRuntime.released`, and previously `Unschedulable` `gpu6-n3-overflow` automatically bound to `node03`, started `Running` with `CUDA_VISIBLE_DEVICES=2`. After deleting all test Pods, all 3 nodes returned to full `allocatable` (`1 / 3 / 1`) with empty `allocations: {}` in `engine/gpu-ledger.json` (v2). | **PASS** |
| **GPU5** (Canonical status & no containerd fallback) | Host `/dev/nvidia*` preflight enforced in `Auto` mode (`GpuUnavailable`, zero containerd fallback); zero containerd/runc processes across all 3 nodes. | **PASS** |
| **GPU6** (Real-hardware recorded closure) | All 3 live NVIDIA nodes (`sm_70`, `sm_75`, `sm_89`) verified end-to-end with zero disruption to production `node03` ORLM (`:9001`, `:9003`) or cluster Ingress (`echo`/`cg`/`192.168.31.57` HTTP 200). | **PASS (NVIDIA)** |

## 3. Real-Hardware Defects Caught & Fixed During GPU6

1. **Kubelet startup sync race (`c7bf16c`)**: `sync_task` previously fired its first tick before `watch_cycle` completed the initial pod `LIST`, prematurely releasing disk-persisted GPU leases on agent restart. Fixed by gating `sync_task` on `desired_synced: AtomicBool` (`WaitForCacheSync`).
2. **Multi-GPU scheduler/kubelet double-subtraction (`ff9fa1d`)**: `kubelet` publishes `allocatable = capacity - ledger_used`, while `scheduler` previously subtracted `bound_objects` from `allocatable` a second time, hiding remaining cards on multi-GPU nodes. Fixed via `node_gpu_capacity_and_used`: `total = capacity`, `effective_used = max(bound_objects_used, capacity - allocatable)`, preserving both immediate anti-oversubscription and `GPU4` teardown-hold safety.
