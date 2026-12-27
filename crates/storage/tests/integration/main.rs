//! Consolidated integration test harness for `storage`.
//!
//! Consolidating `tests/*.rs` into a single integration test binary keeps
//! link time and `target/debug/build/` disk footprint small.

mod contract;

mod embedded_storage;
mod perf_bench;
mod rdb_storage;
