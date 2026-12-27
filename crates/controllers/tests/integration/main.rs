//! Consolidated integration test harness for `controllers`.
//!
//! Consolidating `tests/*.rs` into a single integration test binary keeps
//! link time and `target/debug/build/` disk footprint small.

mod canary;
mod controllers;
mod cronworkflow;
mod daemonset;
mod endpoints;
mod gc;
mod gc_pipeline_authority;
mod informer;
mod informer_compaction;
mod leaderelection;
mod llm_lifecycle;
mod perf_bench;
mod perf_bench_drain;
mod pipeline;
mod reconcile_index_bench;
mod statefulset;
mod workflow;
