//! Commit / effect ordering and the degraded sweep (T8.3/T8.5 blockers):
//! the status CAS is the linearization point of every externally visible
//! effect, and a retention failure never blocks the main flow.
//!
//! Real `EmbeddedStorage` + the real [`reconcile`]; the interleave is the
//! deterministic [`interleave`] client (a concurrent write at a named GET,
//! or a backend whose compare-and-delete fails).

use std::sync::atomic::Ordering;

use serde_json::json;

use crate::controllers::pipeline::{reconcile, BUILD_HISTORY_RETENTION};

use super::fixtures::*;
use crate::controllers::pipeline::test_support::{interleave, Call, Hook, TestClient, Trigger};

/// Another writer lands on the pipeline right after the pass took its
/// fresh snapshot: the status CAS loses, so the stable Deployment is NOT
/// patched (a side effect never precedes its commit) and the stale pass
/// writes no status. The requeue on the fresh object completes the promote.
#[tokio::test]
async fn a_status_cas_lost_to_a_concurrent_write_never_patches_the_stable_deployment() {
    let client = client();
    seed_stable_pair(&client, "team/web:v0").await;
    let sp = create_pipeline(&client, "v1", false, None).await;
    create_build(&client, &sp, "web-v1-r00", "v1", "Succeeded").await;

    let raced = interleave(
        client.clone(),
        Some(Trigger {
            call: Call::Get,
            key: sp_key(),
            hit: 1,
            hook: Hook::Touch,
        }),
    );
    let raced_client: TestClient = raced.clone();
    let err = reconcile(&raced_client, &sp, &cfg())
        .await
        .expect_err("the lost CAS is a Conflict for the requeue");
    assert!(err.is_conflict(), "{err}");
    assert_eq!(
        image(&stored(&client, &dep_key()).await),
        Some("team/web:v0"),
        "no effect without the commit"
    );
    let live = stored_sp(&client).await;
    assert!(
        live["status"].get("phase").is_none(),
        "the stale pass wrote no status: {}",
        live["status"]
    );
    assert_eq!(
        live["metadata"]["annotations"]["init-pro.io/interleaved"],
        json!("true"),
        "fixture: the other writer's update is what landed"
    );

    let promoted = pass(&client, &live).await;
    assert_eq!(phase(&promoted), "Promoted");
    assert_eq!(
        image(&stored(&client, &dep_key()).await),
        Some("team/web:v1")
    );
}

/// The retention sweep's DELETE fails (stuck backend) while the current
/// tag's Succeeded child is pending: the promote still runs to completion
/// (status + stable patch) and only THEN is the sweep error surfaced, so
/// the worker requeues and retries the sweep without a blocked promote.
#[tokio::test]
async fn a_failed_sweep_delete_surfaces_after_the_promote_instead_of_blocking_it() {
    let client = client();
    seed_stable_pair(&client, "team/web:v1").await;
    let sp = create_pipeline(&client, "v2", false, Some("v1")).await;
    for i in 0..BUILD_HISTORY_RETENTION + 1 {
        create_build(&client, &sp, &format!("web-v1-r{i:02}"), "v1", "Succeeded").await;
    }
    create_build(&client, &sp, "web-v2-r00", "v2", "Succeeded").await;
    let stuck = interleave(client.clone(), None);
    let stuck_client: TestClient = stuck.clone();
    stuck.fail_deletes.store(true, Ordering::SeqCst);

    let err = reconcile(&stuck_client, &sp, &cfg())
        .await
        .expect_err("the sweep error surfaces for the requeue");
    assert!(!err.is_conflict(), "{err}");
    let promoted = stored_sp(&client).await;
    assert_eq!(phase(&promoted), "Promoted", "the promote ran anyway");
    assert_eq!(promoted["status"]["observedTag"], json!("v2"));
    assert_eq!(
        image(&stored(&client, &dep_key()).await),
        Some("team/web:v2"),
        "the stable patch ran anyway"
    );
    assert!(promoted["status"].get("pending").is_none());
    assert_eq!(
        builds(&client).await.len(),
        BUILD_HISTORY_RETENTION + 2,
        "nothing was deleted while the backend was stuck"
    );

    // The requeue: converged, nothing protected, the oldest history goes.
    stuck.fail_deletes.store(false, Ordering::SeqCst);
    reconcile(&stuck_client, &promoted, &cfg()).await.unwrap();
    let after = builds(&client).await;
    assert_eq!(after.len(), BUILD_HISTORY_RETENTION, "{after:?}");
    assert!(
        after.iter().all(|b| name(b) != "web-v1-r00"),
        "the oldest child was reclaimed"
    );
    assert!(
        after.iter().any(|b| text(b, "/spec/image/tag") == "v2"),
        "the current tag's child stays"
    );
}
