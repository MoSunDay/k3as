//! Consolidated integration test harness for `router`.
//!
//! Consolidating `tests/*.rs` into a single integration test binary keeps
//! link time and `target/debug/build/` disk footprint small.

mod game_gateway;
mod ingress_gateway;
mod ingress_tls;
mod llm_full_stack_e2e;
mod llm_gateway_e2e;
mod llm_http_watch_e2e;
mod llm_kv_scheduler;
mod nodeport_plane;
mod perf_bench;
mod reflector_perf;
