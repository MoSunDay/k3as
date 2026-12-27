//! Consolidated integration test harness for `kubelet`.
//!
//! Consolidating `tests/*.rs` into a single integration test binary keeps
//! link time and `target/debug/build/` disk footprint small.

mod support;

mod agents_runner_integration;
mod http_chunked;
mod kubelet_http_integration;
mod llms_hotswap_drain;
mod llms_lifecycle;
mod perf_bench;
mod sync_drain;
mod sync_plan;
mod sync_plan_incarnation;
