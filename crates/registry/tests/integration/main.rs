//! Consolidated integration test harness for `registry`.
//!
//! Consolidating `tests/*.rs` into a single integration test binary keeps
//! link time and `target/debug/build/` disk footprint small.

mod support;

mod push_client;
mod v2_http;
mod v2_manifest;
