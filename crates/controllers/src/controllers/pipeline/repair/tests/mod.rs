//! Tests for the commit-point residuals (TODO **T8.3**/**T8.5**, decisions
//! **Q56**/**Q58**): the crash / resume protocol behind `status.pending`,
//! the repair of the stale transient phases a tag flip-back leaves behind,
//! the supersede of a promotion the spec moved away from (Pipeline P2), and
//! the commit / degraded-sweep ordering.
//!
//! Shared fixtures live in [`fixtures`], the deterministic interleaving
//! client in [`crate::controllers::pipeline::test_support`]; the cases are in
//! [`resume_tests`] (resume), [`flip_tests`] (stale transient phase),
//! [`supersede_tests`] (pending marker + spec flip), [`commit_tests`]
//! (ordering), and -- final review P2 a / b -- [`identity_tests`] (release
//! config removed / legacy status without pinned names) and
//! [`rename_tests`] (release names renamed mid-roll), over the operator
//! edits of [`identity_fixtures`]. The T8.5 review fixes are
//! [`transition_tests`] (tag transition under an in-flight release),
//! [`zero_tests`] (split reset committed before the canary Deployment
//! mutation; the roll's finalizer), [`delete_tests`] (deletion cleanup) and
//! [`finalize_tests`] (the resumable, revision-guarded terminal delete).

mod commit_tests;
mod delete_tests;
mod finalize_tests;
mod fixtures;
mod flip_tests;
mod identity_fixtures;
mod identity_tests;
mod rename_tests;
mod resume_tests;
mod supersede_tests;
mod transition_tests;
mod zero_tests;
