//! Consolidated integration test harness for `runtime`.
//!
//! Consolidating `tests/*.rs` into a single integration test binary keeps
//! link time and `target/debug/build/` disk footprint small.

mod cri_integration;
mod supervisor_integration;
