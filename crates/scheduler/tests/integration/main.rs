//! Consolidated integration test harness for `scheduler`.
//!
//! Consolidating `tests/*.rs` into a single integration test binary keeps
//! link time and `target/debug/build/` disk footprint small.

mod gpu_scheduling;
mod llm_scheduling;
mod perf_bench;
mod scheduler;
