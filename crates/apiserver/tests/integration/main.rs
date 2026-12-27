//! Consolidated integration test harness for `apiserver`.
//!
//! Consolidating `tests/*.rs` into a single integration test binary keeps
//! link time and `target/debug/build/` disk footprint small.

mod argoproj_support;
mod delete_fault_support;
mod dry_run_support;
mod node_status_apply_support;
mod patch_conflict_support;
mod put_cas_support;

mod anyhome_pod_mounts;
mod apply_object_identity;
mod argoproj_crud;
mod argoproj_ssa;
mod binding;
mod delete_cas_retries;
mod delete_dry_run_parity;
mod delete_grace_period;
mod delete_marker_persistence;
mod delete_options_body;
mod delete_rv_precondition;
mod delete_tunnel_state;
mod deletion_timestamp_apply;
mod deletion_timestamp_create;
mod deletion_timestamp_guard;
mod discovery_http;
mod drain_deadline;
mod dry_run_subresources;
mod dry_run_writes;
mod finalizer_completion;
mod finalizers;
mod llm_crud_status;
mod node_status;
mod node_status_apply;
mod node_status_apply_ownership;
mod node_status_patch_conflict;
mod orphan_marker_preserve;
mod orphan_marker_rollback;
mod patch_conflict_retry;
mod patch_object_shape;
mod patch_rv_precondition;
mod perf_bench;
mod perf_bench_index;
mod pod_status;
mod post_create_identity;
mod put_cas_interleave;
mod put_patch_identity;
mod put_rv_precondition;
mod rest_apply;
mod rest_crud;
mod rest_watch;
mod service_nodeport;
mod tunnel_auth;
mod uid_fence;
