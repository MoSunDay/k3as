//! The terminal step of the deletion cleanup (T8.5 review follow-up P2,
//! Q58): letting the `Terminating` pipeline go is itself resumable.
//!
//! Dropping `init-pro.io/canary-cleanup` and the terminal delete are two
//! writes. A pass that meets a `Terminating` object whose finalizers are
//! already empty -- ours was dropped, the delete did not land (crash,
//! backend failure), or a legacy object never held it -- CONTINUES to the
//! delete (the pre-fix controller returned and stranded the object); only
//! FOREIGN finalizers hand it to their holder. The delete is a
//! compare-and-delete on the revision the drop / live read returned: a
//! concurrent write on a newer revision (a re-added finalizer) is never
//! deleted, the Conflict requeues, the next pass re-decides.
//!
//! Real `EmbeddedStorage` + the real [`reconcile`]; the interleaving
//! client injects the crash / the concurrent write at a named call.

use serde_json::{json, Value};

use crate::controllers::pipeline::reconcile;
use crate::controllers::pipeline::test_support::{interleave, Call, Hook, TestClient, Trigger};
use crate::object::resource_version;

use super::fixtures::*;

const FINALIZER: &str = "init-pro.io/canary-cleanup";
const FOREIGN: &str = "other.example/hold";

/// The apiserver's view of a DELETE on a finalizer-held object.
async fn mark_deleting(client: &TestClient, sp: &Value) -> Value {
    let mut next = sp.clone();
    next["metadata"]["deletionTimestamp"] = json!("2026-01-01T00:00:00Z");
    client
        .update(&sp_key(), next, resource_version(sp))
        .await
        .unwrap()
}

/// Nothing owned, nothing published: a converged pipeline on `v1` whose
/// finalizer list is exactly `finalizers` before the DELETE stamps it.
async fn deleting_pipeline(client: &TestClient, finalizers: Value) -> Value {
    seed_stable_pair(client, "team/web:v1").await;
    let sp = create_pipeline(client, "v1", false, Some("v1")).await;
    let mut held = sp.clone();
    held["metadata"]["finalizers"] = finalizers;
    mark_deleting(client, &held).await
}

fn finalizers_of(sp: &Value) -> Value {
    sp.pointer("/metadata/finalizers")
        .cloned()
        .unwrap_or(Value::Null)
}

/// The literal regression: a deleting pipeline seeded with `finalizers: []`
/// (ours already dropped, the terminal delete never landed) is released by
/// the next pass -- no owned finalizer, no holder, nothing owed.
#[tokio::test]
async fn a_deleting_pipeline_whose_finalizers_are_already_empty_is_released() {
    let client = client();
    let deleting = deleting_pipeline(&client, json!([])).await;
    assert_eq!(
        finalizers_of(&deleting),
        json!([]),
        "fixture: nobody holds it"
    );
    let stable = stored(&client, &dep_key()).await;

    assert!(
        pass(&client, &deleting).await.is_null(),
        "the terminal delete landed: no holder is left to wait for"
    );
    assert!(
        builds(&client).await.is_empty(),
        "nothing minted on the way out"
    );
    assert_eq!(
        resource_version(&stored(&client, &dep_key()).await),
        resource_version(&stable),
        "the stable Deployment is never touched"
    );
    // An absent / `null` list reads the same way (nothing would keep it).
    let bare = super::fixtures::client();
    let absent = deleting_pipeline(&bare, Value::Null).await;
    assert_eq!(
        finalizers_of(&absent),
        Value::Null,
        "fixture: no list at all"
    );
    assert!(pass(&bare, &absent).await.is_null());
}

/// The worker dies RIGHT AFTER the finalizer drop landed (between the two
/// writes): the object is `Terminating` with `finalizers: []`. The resync
/// must finish the delete instead of reading "no finalizer of ours" as
/// "somebody else's".
#[tokio::test]
async fn a_crash_right_after_the_finalizer_drop_is_resumed_by_the_next_pass() {
    let client = client();
    let deleting = deleting_pipeline(&client, json!([FINALIZER])).await;

    let dying = interleave(
        client.clone(),
        Some(Trigger {
            call: Call::Update,
            key: sp_key(),
            hit: 1,
            hook: Hook::Crash,
        }),
    );
    let dying_client: TestClient = dying.clone();
    reconcile(&dying_client, &deleting, &cfg())
        .await
        .expect_err("the crash surfaces to the caller");
    let stranded = stored_sp(&client).await;
    assert_eq!(finalizers_of(&stranded), json!([]), "the drop landed");
    assert_eq!(
        stranded["metadata"]["deletionTimestamp"],
        json!("2026-01-01T00:00:00Z"),
        "still Terminating: the delete never ran"
    );

    assert!(
        pass(&client, &stranded).await.is_null(),
        "the resync finishes the terminal delete"
    );
}

/// The same resume when the terminal delete itself is what failed (a stuck
/// backend): the error surfaces for the requeue, the object stays
/// `Terminating` with `finalizers: []`, and the retry completes it.
#[tokio::test]
async fn a_failed_terminal_delete_is_retried_instead_of_stranding_the_object() {
    let client = client();
    let deleting = deleting_pipeline(&client, json!([FINALIZER])).await;
    let stuck = interleave(client.clone(), None);
    let stuck_client: TestClient = stuck.clone();
    stuck
        .fail_deletes
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let err = reconcile(&stuck_client, &deleting, &cfg())
        .await
        .expect_err("the failed terminal delete surfaces for the requeue");
    assert!(!err.is_conflict(), "{err}");
    let stranded = stored_sp(&client).await;
    assert_eq!(finalizers_of(&stranded), json!([]), "the drop landed");
    assert_eq!(
        stranded["metadata"]["deletionTimestamp"],
        json!("2026-01-01T00:00:00Z"),
        "held until the delete lands"
    );

    stuck
        .fail_deletes
        .store(false, std::sync::atomic::Ordering::SeqCst);
    reconcile(&stuck_client, &stranded, &cfg()).await.unwrap();
    assert!(
        stored_sp(&client).await.is_null(),
        "the requeue finishes the delete"
    );
}

/// The terminal delete is a compare-and-delete: another writer lands a
/// NEW finalizer on the object right after our drop stored `finalizers:
/// []` (the apiserver refuses that on a terminating object, a direct
/// storage writer -- Q19 -- can do it). Our delete, CASed on the drop's
/// revision, loses: the Conflict requeues, the NEWER revision survives
/// with its holder, and the next pass -- no finalizer of ours, a foreign
/// one present -- leaves it to that holder.
#[tokio::test]
async fn a_terminal_delete_that_races_a_re_added_finalizer_never_deletes_the_newer_revision() {
    let client = client();
    let deleting = deleting_pipeline(&client, json!([FINALIZER])).await;

    let raced = interleave(
        client.clone(),
        Some(Trigger {
            call: Call::Update,
            key: sp_key(),
            hit: 1,
            hook: Hook::Rewrite(json!({"metadata": {"finalizers": [FOREIGN]}})),
        }),
    );
    let raced_client: TestClient = raced.clone();
    let err = reconcile(&raced_client, &deleting, &cfg())
        .await
        .expect_err("the stale-revision delete is refused");
    assert!(err.is_conflict(), "requeue, never a blind retry: {err}");
    let survivor = stored_sp(&client).await;
    assert!(!survivor.is_null(), "the newer revision is never deleted");
    assert_eq!(
        finalizers_of(&survivor),
        json!([FOREIGN]),
        "its holder keeps it"
    );
    assert_eq!(
        survivor["metadata"]["deletionTimestamp"],
        json!("2026-01-01T00:00:00Z"),
        "still Terminating for the holder"
    );

    // The requeue: nothing of ours, a foreign holder -> nothing written.
    let revision = resource_version(&survivor);
    let again = pass(&client, &survivor).await;
    assert_eq!(resource_version(&again), revision, "left to its holder");
    assert_eq!(finalizers_of(&again), json!([FOREIGN]));
}
