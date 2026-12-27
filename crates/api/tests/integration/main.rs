//! Consolidated integration test harness for `api`.
//!
//! Consolidating `tests/*.rs` into a single integration test binary keeps
//! link time and `target/debug/build/` disk footprint small.

mod apply;
mod argoproj_fidelity;
mod json_fidelity;
