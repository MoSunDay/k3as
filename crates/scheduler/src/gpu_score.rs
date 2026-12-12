//! Configurable pure GPU placement scoring plugin (TODO **02-3**).
//!
//! Supports `BinPack` (default: pack tightly onto smaller/partially-used GPU
//! nodes so multi-GPU nodes stay unfragmented for PP `Llm` workloads) and
//! `VramHeadroom` (prefer nodes with largest per-card VRAM and free ratio).
#![forbid(unsafe_code)]

use serde_json::Value;

use crate::gpu_policy::{extract_gpu_requirements, node_gpu_profile};
use crate::plugin::{NodeInfo, Score, Snapshot};
use crate::resources;

/// Configurable GPU placement scoring preference.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GpuScoringStrategy {
    /// Default: pack tightly onto smaller/partially-used GPU nodes so multi-GPU
    /// nodes stay whole for pipeline-parallel (`Llm`) workloads.
    #[default]
    BinPack,
    /// Prefer nodes with the largest per-card VRAM headroom and free GPU ratio.
    VramHeadroom,
}

/// Pure GPU scoring plugin (`BinPack` vs `VramHeadroom`).
/// Non-GPU workloads score `0` on every node (zero CPU placement distortion).
pub struct GpuTopologyScore {
    strategy: GpuScoringStrategy,
}

impl GpuTopologyScore {
    pub fn new(strategy: GpuScoringStrategy) -> Self {
        Self { strategy }
    }
}

impl Score for GpuTopologyScore {
    fn name(&self) -> &'static str {
        "GpuTopology"
    }
    fn weight(&self) -> i64 {
        2
    }
    fn score(&self, pod: &Value, info: &NodeInfo, _snap: &Snapshot) -> i64 {
        let req = extract_gpu_requirements(pod);
        if !req.is_gpu_workload() {
            return 0;
        }
        let alloc = resources::node_allocatable_strict(&info.node, &req.resource);
        if alloc <= 0.0 {
            return 0;
        }
        let used = resources::node_requested(info, &req.resource);
        let want = req.count.max(1) as f64;
        let free_before = (alloc - used).max(0.0);
        let free_after = (free_before - want).max(0.0);
        let profile = node_gpu_profile(&info.node);
        let card_vram = profile.min_nonzero_vram_mib().max(profile.max_vram_mib());

        match self.strategy {
            GpuScoringStrategy::BinPack => {
                let pack_ratio = (1.0 - free_after / alloc).clamp(0.0, 1.0);
                let vram_tightness = if card_vram == 0 {
                    0.5
                } else {
                    (1.0 - (card_vram as f64 / 65536.0).clamp(0.0, 1.0)).clamp(0.0, 1.0)
                };
                (pack_ratio * 85.0 + vram_tightness * 15.0)
                    .round()
                    .clamp(0.0, 100.0) as i64
            }
            GpuScoringStrategy::VramHeadroom => {
                let vram_ratio = (card_vram as f64 / 65536.0).clamp(0.0, 1.0);
                let free_ratio = (free_before / alloc).clamp(0.0, 1.0);
                (vram_ratio * 70.0 + free_ratio * 30.0)
                    .round()
                    .clamp(0.0, 100.0) as i64
            }
        }
    }
}
