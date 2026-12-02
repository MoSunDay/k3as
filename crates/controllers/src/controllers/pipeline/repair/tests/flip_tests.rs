//! Stale transient phases after a tag flip-BACK (T8.3/T8.5 blocker): the
//! operator moves `spec.image.tag` back to the already observed one while
//! the previous tag is `Building` / `Publishing` / `Rolling`. The pipeline
//! is converged (`observedTag == spec.image.tag`) with a status that still
//! claims the transient phase; the converged short-circuit alone would
//! freeze that lie (and leak the canary children at their last weight).
//!
//! Real `EmbeddedStorage` + the real [`reconcile`]; terminal children are
//! seeded directly (the Build worker's output) -- no docker, no registry.

use serde_json::json;

use crate::object::resource_version;

use super::fixtures::*;

/// Mid-roll flip-back: the in-flight canary has no target any more. The
/// pass commits `Promoted` for the observed tag, recycles the children and
/// resets the split -- instead of freezing `Rolling` forever -- and the
/// resync over the repaired state writes nothing.
#[tokio::test]
async fn flip_back_during_the_roll_rolls_the_canary_back_instead_of_freezing() {
    let client = client();
    let rolling = roll_v2(&client).await;
    assert_eq!(phase(&rolling), "Rolling");
    assert_eq!(
        weight(&stored(&client, &split_key()).await, "web-stable-canary"),
        50,
        "fixture: the canary takes traffic"
    );
    assert!(!stored(&client, &canary_dep_key()).await.is_null());

    let sp = set_tag(&client, &rolling, "v1").await;
    let repaired = pass(&client, &sp).await;
    assert_eq!(phase(&repaired), "Promoted");
    assert_eq!(repaired["status"]["observedTag"], json!("v1"));
    assert_eq!(reason(&repaired), "Promoted");
    assert_eq!(repaired["status"]["lastBuild"]["name"], json!("web-v1-r00"));
    assert!(
        repaired["status"].get("rollout").is_none(),
        "no rollout in flight"
    );
    assert!(
        repaired["status"].get("pending").is_none(),
        "effects landed"
    );

    assert!(stored(&client, &canary_dep_key()).await.is_null());
    assert!(stored(&client, &canary_svc_key()).await.is_null());
    let split = stored(&client, &split_key()).await;
    assert_eq!(weight(&split, "web-stable"), 100);
    assert_eq!(weight(&split, "web-stable-canary"), 0);
    assert_eq!(
        image(&stored(&client, &dep_key()).await),
        Some("team/web:v1"),
        "the stable image was never touched by the release"
    );
    assert_eq!(
        builds(&client).await.len(),
        2,
        "nothing minted, nothing reclaimed"
    );

    // Converged and terminal: the resync writes nothing.
    let revision = resource_version(&repaired);
    pass(&client, &repaired).await;
    assert_eq!(resource_version(&stored_sp(&client).await), revision);
}

/// Mid-build flip-back: the in-flight child of the OTHER tag keeps running
/// under the Build worker (never cancelled, never promoted through); the
/// status simply tells the truth again -- `Promoted` for the observed tag,
/// `lastBuild` naming that tag's terminal child -- and no new Build is
/// minted. The resync must not mirror the in-flight child back onto the
/// status (`Building` / `Publishing` both).
#[tokio::test]
async fn flip_back_during_a_build_reports_promoted_and_leaves_the_in_flight_child_alone() {
    for transient in ["Building", "Publishing"] {
        let client = client();
        let promoted = create_pipeline(&client, "v1", false, Some("v1")).await;
        create_build(&client, &promoted, "web-v1-r00", "v1", "Succeeded").await;

        // Move to v2: one child is minted and mirrored...
        let sp = set_tag(&client, &promoted, "v2").await;
        let building = pass(&client, &sp).await;
        assert_eq!(phase(&building), "Building");
        let in_flight = builds(&client)
            .await
            .into_iter()
            .find(|b| text(b, "/spec/image/tag") == "v2")
            .expect("one v2 child");
        // ...and the Build worker moves it on while the controller looks away.
        let mut moved = in_flight.clone();
        moved["status"]["phase"] = json!(transient);
        let moved = client
            .update(
                &build_key(name(&in_flight)),
                moved,
                resource_version(&in_flight),
            )
            .await
            .unwrap();
        let mirrored = pass(&client, &building).await;
        assert_eq!(phase(&mirrored), transient, "fixture: mirrored");

        // Flip back to the observed tag mid-build.
        let sp = set_tag(&client, &mirrored, "v1").await;
        let repaired = pass(&client, &sp).await;
        assert_eq!(phase(&repaired), "Promoted", "{transient}");
        assert_eq!(repaired["status"]["observedTag"], json!("v1"));
        assert_eq!(repaired["status"]["lastBuild"]["name"], json!("web-v1-r00"));
        let after = builds(&client).await;
        assert_eq!(
            after.len(),
            2,
            "{transient}: nothing minted, nothing reclaimed"
        );
        let child = after
            .iter()
            .find(|b| text(b, "/spec/image/tag") == "v2")
            .expect("the in-flight child survives");
        assert_eq!(
            resource_version(child),
            resource_version(&moved),
            "{transient}: the in-flight child is not rewritten"
        );
        assert_eq!(
            text(child, "/status/phase"),
            transient,
            "{transient}: still the Build worker's"
        );

        // Converged with a non-terminal child around: zero writes, and the
        // in-flight mirror must not regress `Promoted` to the transient phase.
        let revision = resource_version(&repaired);
        let again = pass(&client, &repaired).await;
        assert_eq!(
            resource_version(&again),
            revision,
            "{transient}: zero writes"
        );
        assert_eq!(phase(&again), "Promoted");
    }
}
