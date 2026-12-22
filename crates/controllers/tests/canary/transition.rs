//! Dynamic tag TRANSITION under an in-flight canary (T8.5/Q58; review-fix
//! r2): the v1 release is rolled back through the abort's commit point
//! before the v2 tag is decided, then v2 re-steps from a clean slate.
//! Harness: `tests/canary.rs`.

use super::release::*;
use super::*;

/// Review-fix r2 (T8.5/Q58) dynamic tag TRANSITION: the operator bumps the
/// tag to v2 while the v1 release soaks mid-step. `converge` must not
/// decide the new tag over the `Rolling` status (the old code cleared the
/// pinned rollout and left the children parked on their last weight):
/// `transition_needed` -> `rollback_transition` winds the v1 release down
/// through the abort's commit point FIRST (`Aborted` + `RolledBack`, split
/// drained before the deletes), and only the NEXT pass mints the v2 Build
/// and re-steps the weights from the new revision. Sampled throughout the
/// move: at most ONE owned canary pair, no split weight on an absent canary
/// Service, no backend other than the stable/canary pair, and once the v2
/// Build exists the canary never carries the v1 revision again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tag_transition_mid_soak_supersedes_canary() {
    // The v2 build sleeps 2 s: the window "v1 pair recycled, v2 canary not
    // yet created" is then long enough to be sampled deterministically.
    let env = boot_env_for(":v2").await;
    let trail = spawn_status_recorder(&env.client);
    seed(&env, parked_release()).await;
    eventually!(60_000, "the v1 release to soak on 50/50", async {
        split_publishes(&env, 50, 50).await
            && rolling_reference(&env)
                .await
                .is_some_and(|r| r.ends_with(":v1"))
    });
    let stable = stored(&env.client, &key("apps", "deployments", "web")).await;
    assert_eq!(
        image_of(&stable),
        Some("team/web:v0"),
        "fixture: stable image before v2"
    );

    // The transition: v2 with a 5 s first soak so the re-stepped 50/50 of
    // the NEW revision is observable before it promotes.
    patch_spec(&env, |spec| {
        spec["image"]["tag"] = json!("v2");
        spec["release"] = json!({
            "trafficSplit": "web", "stableService": "web-stable",
            "steps": [{"weight": 50, "pauseSeconds": 5}, {"weight": 100, "pauseSeconds": 0}],
        });
    })
    .await;

    let deadline = Instant::now() + Duration::from_secs(90);
    let (mut saw_recycled, mut saw_v2_at_50) = (false, false);
    loop {
        let sp = stored_sp(&env).await;
        let ts = stored_split(&env).await;
        let deps = owned_canaries(&env, "apps", "deployments", "/spec/selector/matchLabels").await;
        let svcs = owned_canaries(&env, "", "services", "/spec/selector").await;
        assert!(
            deps.len() <= 1 && svcs.len() <= 1,
            "two concurrent canary pairs: {deps:?} / {svcs:?}"
        );
        let v2_built = build_tags(&env).await.iter().any(|t| t == "v2");
        if let Some(dep) = deps.first() {
            let revision = dep
                .pointer("/spec/template/metadata/labels/init-pro.io~1revision")
                .and_then(Value::as_str);
            if v2_built {
                assert_ne!(
                    revision,
                    Some("v1"),
                    "the recycled v1 canary came back: {dep:?}"
                );
            }
        }
        if svcs.is_empty() {
            assert!(
                matches!(weight(&ts, "web-stable-canary"), None | Some(0)),
                "weight on an absent canary Service: {ts:?}"
            );
        }
        let backends: Vec<&str> = ts
            .pointer("/spec/backends")
            .and_then(Value::as_array)
            .map(|bs| bs.iter().filter_map(|b| b["service"].as_str()).collect())
            .unwrap_or_default();
        assert!(
            backends
                .iter()
                .all(|s| ["web-stable", "web-stable-canary"].contains(s)),
            "orphan split backends: {backends:?}"
        );
        saw_recycled |= deps.is_empty() && svcs.is_empty();
        saw_v2_at_50 |= split_publishes(&env, 50, 50).await
            && rolling_reference(&env)
                .await
                .is_some_and(|r| r.ends_with(":v2"));
        if phase_of(&sp) == "Promoted"
            && sp.pointer("/status/observedTag").and_then(Value::as_str) == Some("v2")
            && split_at_rest(&env).await
            && sp.pointer("/status/pending").is_none()
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the v2 release to promote: {} {ts:?}",
            sp["status"]
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let trail_seen = trail.0.lock().unwrap().clone();
    assert!(
        trail.saw("Rolling", "Progressing") && trail.saw("Aborted", "RolledBack"),
        "the v1 release was rolled back through the abort commit point: {trail_seen:?}"
    );
    assert!(
        saw_recycled,
        "the v1 pair was never fully recycled before the v2 roll"
    );
    assert!(saw_v2_at_50, "the v2 release never re-stepped from 50/50");
    assert!(
        trail.only(&["Building", "Publishing", "Rolling", "Aborted", "Promoted"]),
        "unexpected phase on the way: {trail_seen:?}"
    );

    // Final state: Promoted on v2, stable image v2, the retained canary
    // pair is the v2 revision at weight 0, no marker, no stale rollout.
    let v2 = format!("{}/team/web:v2", env.addr);
    let sp = stored_sp(&env).await;
    assert!(sp.pointer("/status/pending").is_none(), "{}", sp["status"]);
    assert!(sp.pointer("/status/rollout").is_none(), "{}", sp["status"]);
    assert_eq!(ready_reason(&sp), "Promoted", "{}", sp["status"]);
    let stable = stored(&env.client, &key("apps", "deployments", "web")).await;
    assert_eq!(
        image_of(&stable),
        Some(v2.as_str()),
        "stable image after the transition"
    );
    let canary = stored(&env.client, &key("apps", "deployments", "web-canary")).await;
    assert_eq!(
        image_of(&canary),
        Some(v2.as_str()),
        "canary image: {canary:?}"
    );
    assert_eq!(
        canary
            .pointer("/spec/template/metadata/labels/init-pro.io~1revision")
            .and_then(Value::as_str),
        Some("v2"),
        "canary revision: {canary:?}"
    );
    let ts = stored_split(&env).await;
    assert_eq!(weight(&ts, "web-stable"), Some(100), "split: {ts:?}");
    assert_eq!(weight(&ts, "web-stable-canary"), Some(0), "split: {ts:?}");
    assert_eq!(
        build_tags(&env).await,
        ["v1", "v2"],
        "exactly one Build per tag"
    );
    assert_eq!(
        owned_canaries(&env, "apps", "deployments", "/spec/selector/matchLabels")
            .await
            .len(),
        1,
        "one canary Deployment"
    );
    assert_eq!(
        owned_canaries(&env, "", "services", "/spec/selector")
            .await
            .len(),
        1
    );
}
