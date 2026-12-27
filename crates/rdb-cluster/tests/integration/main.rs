//! Consolidated integration test harness for `rdb-cluster`.
//!
//! Consolidating `tests/*.rs` into a single integration test binary keeps
//! link time and `target/debug/build/` disk footprint small.

mod cluster_replication;
mod perf_benchmarks;
