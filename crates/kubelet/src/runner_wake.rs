//! Event-driven wakeup & bounded fast follow-up policy for `runner::sync_task`.
//!
//! Splits watch-to-sync signaling and fast multi-step convergence (Sandbox ->
//! Container -> Running status within milliseconds instead of waiting multiple
//! 2s `sync_period` ticks) out of `runner.rs`.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::Notify;

use crate::objects::{self, PodView};
use crate::sync::Action;

/// Maximum consecutive fast follow-up passes per wake event. Covers the full
/// lifecycle (`EnsureImage -> CreateSandbox -> CreateStartContainer -> Running`
/// or `RemoveContainer -> StopRemoveSandbox -> Prune`) while guaranteeing a
/// misbehaving backend can never spin-loop.
pub(crate) const MAX_FAST_CHAIN: u32 = 4;

/// Brief yield between chained fast follow-up passes so spawned engine/CRI
/// state transitions settle before the next snapshot.
pub(crate) const FAST_FOLLOWUP_DELAY: Duration = Duration::from_millis(2);

/// Fold one watch event into the desired pod map, returning `true` only when
/// the semantic `PodView` map actually changed. Status-only `MODIFIED` echoes
/// from the kubelet itself leave `PodView` equal and return `false`, avoiding
/// feedback wake loops.
pub(crate) fn apply_event(
    typ: &str,
    obj: &Value,
    node_name: &str,
    map: &mut BTreeMap<String, PodView>,
) -> bool {
    let Some(key) = objects::pod_key(obj) else {
        return false;
    };
    let ours = objects::pod_node(obj).as_deref() == Some(node_name);
    if typ == "DELETED" {
        if !ours {
            return map.remove(&key).is_some();
        }
        let Some(mut view) = objects::pod_view(obj) else {
            return false;
        };
        view.deleted = true;
        return upsert_changed(map, key, view);
    }
    if typ != "ADDED" && typ != "MODIFIED" {
        return false;
    }
    let Some(view) = objects::pod_view(obj) else {
        return false;
    };
    if ours {
        upsert_changed(map, key, view)
    } else {
        map.remove(&key).is_some()
    }
}

fn upsert_changed(map: &mut BTreeMap<String, PodView>, key: String, view: PodView) -> bool {
    if map.get(&key) == Some(&view) {
        return false;
    }
    map.insert(key, view);
    true
}

/// Pure fast-followup decision: chain another immediate pass ONLY when at
/// least one CRI action succeeded (progress was made). Empty plans and
/// all-error outcomes return `false` so failures back off to `sync_period`.
pub(crate) fn should_fast_followup(outcomes: &[(Action, Result<(), String>)]) -> bool {
    outcomes.iter().any(|(_, res)| res.is_ok())
}

/// Wait for the next sync trigger: either a bounded fast follow-up delay, a
/// watch `Notify`, or the periodic `tick`. Returns `false` on shutdown.
pub(crate) async fn wait_next_trigger(
    tick: &mut tokio::time::Interval,
    wake: &Notify,
    shutdown: &infra::Shutdown,
    fast_followup: bool,
    fast_chain: &mut u32,
) -> bool {
    if fast_followup && *fast_chain < MAX_FAST_CHAIN {
        *fast_chain += 1;
        return tokio::select! {
            _ = shutdown.cancelled() => false,
            _ = tokio::time::sleep(FAST_FOLLOWUP_DELAY) => true,
            _ = wake.notified() => {
                *fast_chain = 0;
                true
            }
        };
    }
    *fast_chain = 0;
    tokio::select! {
        _ = shutdown.cancelled() => false,
        _ = tick.tick() => true,
        _ = wake.notified() => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Instant;

    #[test]
    fn apply_event_ignores_status_only_modified_echo() {
        let mut map = BTreeMap::new();
        let pod = json!({
            "metadata": {"name": "web", "namespace": "default", "uid": "u1"},
            "spec": {"nodeName": "n1", "containers": [{"name": "c", "image": "img:1"}]},
            "status": {"phase": "Pending"}
        });
        assert!(apply_event("ADDED", &pod, "n1", &mut map));

        let status_only = json!({
            "metadata": {"name": "web", "namespace": "default", "uid": "u1"},
            "spec": {"nodeName": "n1", "containers": [{"name": "c", "image": "img:1"}]},
            "status": {"phase": "Running"}
        });
        assert!(
            !apply_event("MODIFIED", &status_only, "n1", &mut map),
            "status-only MODIFIED must not trigger a wakeup loop"
        );

        let deleting = json!({
            "metadata": {"name": "web", "namespace": "default", "uid": "u1", "deletionTimestamp": "2026-01-01T00:00:00Z"},
            "spec": {"nodeName": "n1", "containers": [{"name": "c", "image": "img:1"}]}
        });
        assert!(apply_event("MODIFIED", &deleting, "n1", &mut map));
    }

    #[test]
    fn should_fast_followup_requires_at_least_one_ok_outcome() {
        let act = Action::EnsureImage("img:1".into());
        assert!(!should_fast_followup(&[]));
        assert!(!should_fast_followup(&[(act.clone(), Err("boom".into()))]));
        assert!(should_fast_followup(&[(act.clone(), Ok(()))]));
        assert!(should_fast_followup(&[
            (act.clone(), Err("partial".into())),
            (act, Ok(())),
        ]));
    }

    #[tokio::test]
    async fn wait_next_trigger_wakes_immediately_on_notify_and_caps_fast_chain() {
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        tick.tick().await; // consume immediate first tick
        let wake = Notify::new();
        let shutdown = infra::Shutdown::new();
        let mut chain = 0;

        // Pre-stored permit wakes immediately even with a 60s tick period.
        wake.notify_one();
        let t0 = Instant::now();
        assert!(wait_next_trigger(&mut tick, &wake, &shutdown, false, &mut chain).await);
        assert!(t0.elapsed() < Duration::from_millis(50));

        // Fast chain runs up to MAX_FAST_CHAIN times then stops fast-chaining.
        for expected in 1..=MAX_FAST_CHAIN {
            assert!(wait_next_trigger(&mut tick, &wake, &shutdown, true, &mut chain).await);
            assert_eq!(chain, expected);
        }
        assert_eq!(chain, MAX_FAST_CHAIN);
    }
}
