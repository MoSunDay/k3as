//! Dynamic wind-down of an in-flight canary (T8.5/Q58; review-closeout r1):
//! the tag FLIP-BACK to the observed tag mid-soak and the abort MID-SOAK,
//! under the real worker + its 2 s resync (the unit tests prove the same
//! moves on the deterministic interleaving client). Harness: `tests/canary.rs`.

use super::release::*;
use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tag_flip_back_mid_soak_rolls_back_canary_and_keeps_observed_tag() {
    let env = boot_env().await;
    let trail = spawn_status_recorder(&env.client);
    // v0 is promoted first: a flip-back needs an observed tag to return to.
    seed_tagged(&env, "v0", fast_release()).await;
    eventually!(45_000, "v0 to promote", async {
        phase_of(&stored_sp(&env).await) == "Promoted"
            && stored_sp(&env)
                .await
                .pointer("/status/observedTag")
                .and_then(Value::as_str)
                == Some("v0")
            && split_at_rest(&env).await
    });
    let v0 = format!("{}/team/web:v0", env.addr);
    let stable = stored(&env.client, &key("apps", "deployments", "web")).await;
    assert_eq!(
        image_of(&stable),
        Some(v0.as_str()),
        "stable image after v0"
    );

    // v1 rolls and parks on 50/50 (soak 600 s).
    patch_spec(&env, |spec| {
        spec["image"]["tag"] = json!("v1");
        spec["release"] = parked_release();
    })
    .await;
    eventually!(60_000, "the v1 release to soak on 50/50", async {
        split_publishes(&env, 50, 50).await
            && rolling_reference(&env)
                .await
                .is_some_and(|r| r.ends_with(":v1"))
    });
    assert!(
        canary_children_exist(&env).await,
        "fixture: the v1 pair is out there"
    );
    let stable = stored(&env.client, &key("apps", "deployments", "web")).await;
    assert_eq!(
        image_of(&stable),
        Some(v0.as_str()),
        "stable image mid-roll"
    );

    // The flip-back: tag -> v0 while `Rolling`.
    patch_spec(&env, |spec| spec["image"]["tag"] = json!("v0")).await;
    eventually!(30_000, "the flip-back to roll the v1 canary back", async {
        let sp = stored_sp(&env).await;
        phase_of(&sp) == "Promoted"
            && sp.pointer("/status/observedTag").and_then(Value::as_str) == Some("v0")
            && !canary_children_exist(&env).await
            && split_at_rest(&env).await
            && sp.pointer("/status/pending").is_none()
    });
    let sp = stored_sp(&env).await;
    assert!(
        sp.pointer("/status/rollout").is_none(),
        "rollout cleared: {sp:?}"
    );
    assert_eq!(ready_reason(&sp), "Promoted", "{}", sp["status"]);
    let message = sp
        .pointer("/status/conditions/0/message")
        .and_then(Value::as_str);
    assert!(
        message.is_some_and(|m| m.contains("flipped back to v0")),
        "condition message: {message:?}"
    );
    assert_eq!(
        sp.pointer("/status/lastBuild/image")
            .and_then(Value::as_str),
        Some(v0.as_str()),
        "lastBuild names v0"
    );
    let stable = stored(&env.client, &key("apps", "deployments", "web")).await;
    assert_eq!(
        image_of(&stable),
        Some(v0.as_str()),
        "stable image untouched by the flip-back"
    );
    let ts = stored_split(&env).await;
    assert_eq!(weight(&ts, "web-stable"), Some(100), "split: {ts:?}");
    assert_eq!(weight(&ts, "web-stable-canary"), Some(0), "split: {ts:?}");
    assert_eq!(
        build_tags(&env).await,
        ["v0", "v1"],
        "no rebuild of either tag"
    );
    assert!(
        trail.saw("Rolling", "Progressing"),
        "the v1 release was really rolling: {:?}",
        trail.0.lock().unwrap()
    );

    // Idempotent: two resyncs over the settled state write NOTHING (no
    // status churn on the pipeline, no split write, children stay gone).
    let sp_rv = controllers::object::resource_version(&sp).unwrap();
    let ts_rv = controllers::object::resource_version(&ts).unwrap();
    tokio::time::sleep(Duration::from_millis(4_500)).await;
    let after = stored_sp(&env).await;
    assert_eq!(
        controllers::object::resource_version(&after),
        Some(sp_rv),
        "status churn on resync: {}",
        after["status"]
    );
    let ts_after = stored_split(&env).await;
    assert_eq!(
        controllers::object::resource_version(&ts_after),
        Some(ts_rv),
        "split churn on resync: {ts_after:?}"
    );
    assert!(!canary_children_exist(&env).await, "children stay recycled");
    assert_eq!(build_tags(&env).await, ["v0", "v1"], "still no rebuild");
    assert_eq!(phase_of(&after), "Promoted", "phase stays");
}

/// Q58 dynamic abort MID-SOAK: `spec.release.abort=true` lands while the
/// release soaks on 50/50 (the unit-level abort test above aborts before
/// any Build exists). The abort's commit point (`Aborted` + rollback
/// marker BEFORE any delete) drains the split FIRST, recycles the parked
/// pair and keeps the stable image; with the flag still set the 2 s resync
/// re-enters `abort` forever, so the settled state must hold -- no
/// intermediate weight re-published, no child resurrected, nothing built.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abort_mid_soak_flips_traffic_back_to_stable_and_stays_settled() {
    let env = boot_env().await;
    let trail = spawn_status_recorder(&env.client);
    seed(&env, parked_release()).await;
    eventually!(60_000, "the v1 release to soak on 50/50", async {
        split_publishes(&env, 50, 50).await
            && rolling_reference(&env)
                .await
                .is_some_and(|r| r.ends_with(":v1"))
    });
    assert!(
        canary_children_exist(&env).await,
        "fixture: the v1 pair is out there"
    );

    patch_spec(&env, |spec| spec["release"]["abort"] = json!(true)).await;
    eventually!(30_000, "the mid-soak abort to settle", async {
        let sp = stored_sp(&env).await;
        phase_of(&sp) == "Aborted"
            && !canary_children_exist(&env).await
            && split_at_rest(&env).await
            && sp.pointer("/status/pending").is_none()
    });
    let settled = stored_sp(&env).await;
    assert_eq!(ready_reason(&settled), "Aborted", "{}", settled["status"]);
    assert!(
        settled.pointer("/status/observedTag").is_none(),
        "{}",
        settled["status"]
    );
    assert!(
        settled.pointer("/status/rollout").is_none(),
        "{}",
        settled["status"]
    );
    let stable = stored(&env.client, &key("apps", "deployments", "web")).await;
    assert_eq!(
        image_of(&stable),
        Some("team/web:v0"),
        "stable image untouched by the abort"
    );
    let ts = stored_split(&env).await;
    assert_eq!(weight(&ts, "web-stable"), Some(100), "split: {ts:?}");
    assert_eq!(weight(&ts, "web-stable-canary"), Some(0), "split: {ts:?}");
    assert_eq!(build_tags(&env).await, ["v1"], "the abort mints nothing");
    assert_eq!(build_tags(&env).await.len(), 1, "and rebuilds nothing");

    // Settled across resyncs: the flag is still set, so every pass re-runs
    // the abort over the recycled release. It must stay a no-op on the
    // cluster: same phase, children gone, split untouched (same revision),
    // no new Build, and the status CONTENT unchanged. The pipeline's own
    // revision is sampled and reported, not asserted: the repeated abort
    // re-stamps the Ready condition with `now()` (1 s resolution), which
    // `semantic_eq` does not strip -- see the eprintln below for the
    // observed write cadence.
    let ts_rv = controllers::object::resource_version(&ts).unwrap();
    let rvs = sample_rvs(&env.client, &sp_key(), 4_500).await;
    eprintln!(
        "abort resync cadence: {} pipeline writes over 4.5 s (rvs {rvs:?})",
        rvs.len()
    );
    let after = stored_sp(&env).await;
    assert_eq!(phase_of(&after), "Aborted", "{}", after["status"]);
    assert_eq!(
        status_without_stamps(&after),
        status_without_stamps(&settled),
        "status content drifted across resyncs"
    );
    assert_eq!(ready_reason(&after), "Aborted", "{}", after["status"]);
    assert!(
        after.pointer("/status/pending").is_none(),
        "{}",
        after["status"]
    );
    assert!(
        after.pointer("/status/observedTag").is_none(),
        "{}",
        after["status"]
    );
    assert!(
        !canary_children_exist(&env).await,
        "children stay recycled on resync"
    );
    assert!(split_at_rest(&env).await, "split stays at rest on resync");
    let ts_after = stored_split(&env).await;
    assert_eq!(
        controllers::object::resource_version(&ts_after),
        Some(ts_rv),
        "the repeated abort rewrote the split: {ts_after:?}"
    );
    assert_eq!(build_tags(&env).await, ["v1"], "still nothing built");
    assert!(
        trail.saw("Rolling", "Progressing"),
        "the release was really rolling before the abort: {:?}",
        trail.0.lock().unwrap()
    );
    assert!(
        trail.only(&["Building", "Publishing", "Rolling", "Aborted"]),
        "unexpected phase on the way: {:?}",
        trail.0.lock().unwrap()
    );
}
