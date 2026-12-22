//! Unit tests and core microbenchmark for `service_alloc.rs` + B43/B44 fixes.

use crate::service::ServiceError;
use crate::service_ip::*;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::Arc;
use storage::{EmbeddedStorage, Key, StorageBackend, StoredEntry};

fn svc(ty: Option<&str>, spec: Value) -> Value {
    let mut spec = spec;
    if let Some(t) = ty {
        spec["type"] = json!(t);
    }
    json!({ "apiVersion": "v1", "kind": "Service",
            "metadata": { "name": "s", "namespace": "default" }, "spec": spec })
}

fn cluster_ip(v: &Value) -> Option<String> {
    v.pointer("/spec/clusterIP")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn invalid(err: &ServiceError, needle: &str) -> bool {
    matches!(err, ServiceError::Invalid(m) if m.contains(needle))
}

fn default_cidr() -> ServiceCidr {
    ServiceCidr::parse(DEFAULT_SERVICE_CIDR).unwrap()
}

fn our_key() -> Key {
    Key::new("", "services", "default", "s")
}

#[test]
fn explicit_network_and_broadcast_rejected_for_prefix_lt_31() {
    let cidr = default_cidr();
    for bad in ["10.43.0.0", "10.43.255.255"] {
        let mut body = svc(
            Some("ClusterIP"),
            json!({ "ports": [{ "port": 80 }], "clusterIP": bad }),
        );
        let err = default_cluster_ip(&mut body, &mut BTreeSet::new(), &cidr).unwrap_err();
        assert!(invalid(&err, "network or broadcast"), "{bad}: {err:?}");
    }
    // RFC 3021 /31 and /32 allow every address in the block.
    let p31 = ServiceCidr::parse("10.43.1.0/31").unwrap();
    for ok in ["10.43.1.0", "10.43.1.1"] {
        let mut body = svc(
            Some("ClusterIP"),
            json!({ "ports": [{ "port": 80 }], "clusterIP": ok }),
        );
        assert!(default_cluster_ip(&mut body, &mut BTreeSet::new(), &p31).is_ok());
    }
}

#[tokio::test]
async fn service_alloc_cache_reclaims_deleted_hole_lowest_first_and_validates_b43() {
    let store: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let cache = crate::service_alloc::ServiceAllocCache::new_shared();
    let cidr = default_cidr();

    for (name, expected_ip) in [("s1", "10.43.0.1"), ("s2", "10.43.0.2")] {
        let mut body = svc(None, json!({ "ports": [{ "port": 80 }] }));
        body["metadata"]["name"] = json!(name);
        let fence = cache
            .prepare_create(&store, &mut body, &cidr)
            .await
            .unwrap();
        assert_eq!(cluster_ip(&body).as_deref(), Some(expected_ip));
        let entry = store
            .create(&Key::new("", "services", "default", name), body)
            .await
            .unwrap();
        cache.record_created(
            fence.snapshot_rev.unwrap(),
            entry.mod_revision,
            cidr,
            fence.allocated_ip,
            &fence.allocated_nodeports,
        );
    }

    // Delete s1 -> group_revision advances -> cache rebuilds and reclaims 10.43.0.1.
    store
        .delete(&Key::new("", "services", "default", "s1"), None)
        .await
        .unwrap();
    let mut s3 = svc(None, json!({ "ports": [{ "port": 80 }] }));
    let fence = cache.prepare_create(&store, &mut s3, &cidr).await.unwrap();
    assert_eq!(cluster_ip(&s3).as_deref(), Some("10.43.0.1"));
    assert_eq!(fence.allocated_ip, Some("10.43.0.1".parse().unwrap()));

    // Network/broadcast rejected via ServiceAllocCache path too.
    for bad in ["10.43.0.0", "10.43.255.255"] {
        let mut body = svc(
            Some("ClusterIP"),
            json!({ "ports": [{ "port": 80 }], "clusterIP": bad }),
        );
        let err = cache
            .prepare_create(&store, &mut body, &cidr)
            .await
            .err()
            .expect("must reject network/broadcast");
        assert!(invalid(&err, "network or broadcast"), "{bad}: {err:?}");
    }
}

struct FailingListStore;

type BoxFut<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

fn fail_fut<'a, T: Send + 'a>() -> BoxFut<'a, Result<T, storage::StorageError>> {
    Box::pin(async { Err(storage::StorageError::Backend("injected".into())) })
}

impl StorageBackend for FailingListStore {
    fn create<'a, 'b, 'c>(
        &'a self,
        _: &'b Key,
        _: Value,
    ) -> BoxFut<'c, Result<StoredEntry, storage::StorageError>>
    where
        'a: 'c,
        'b: 'c,
        Self: 'c,
    {
        fail_fut()
    }
    fn get<'a, 'b, 'c>(
        &'a self,
        _: &'b Key,
    ) -> BoxFut<'c, Result<Option<StoredEntry>, storage::StorageError>>
    where
        'a: 'c,
        'b: 'c,
        Self: 'c,
    {
        fail_fut()
    }
    fn list<'a, 'b, 'c>(
        &'a self,
        _: &'b storage::KeyPrefix,
    ) -> BoxFut<'c, Result<Vec<StoredEntry>, storage::StorageError>>
    where
        'a: 'c,
        'b: 'c,
        Self: 'c,
    {
        fail_fut()
    }
    fn list_with_revision<'a, 'b, 'c>(
        &'a self,
        _: &'b storage::KeyPrefix,
    ) -> BoxFut<'c, Result<(Vec<StoredEntry>, storage::Revision), storage::StorageError>>
    where
        'a: 'c,
        'b: 'c,
        Self: 'c,
    {
        fail_fut()
    }
    fn update<'a, 'b, 'c>(
        &'a self,
        _: &'b Key,
        _: Value,
        _: Option<storage::Revision>,
    ) -> BoxFut<'c, Result<StoredEntry, storage::StorageError>>
    where
        'a: 'c,
        'b: 'c,
        Self: 'c,
    {
        fail_fut()
    }
    fn delete<'a, 'b, 'c>(
        &'a self,
        _: &'b Key,
        _: Option<storage::Revision>,
    ) -> BoxFut<'c, Result<Option<StoredEntry>, storage::StorageError>>
    where
        'a: 'c,
        'b: 'c,
        Self: 'c,
    {
        fail_fut()
    }
    fn current_revision<'a, 'c>(
        &'a self,
    ) -> BoxFut<'c, Result<storage::Revision, storage::StorageError>>
    where
        'a: 'c,
        Self: 'c,
    {
        fail_fut()
    }
    fn watch<'a, 'b, 'c>(
        &'a self,
        _: &'b storage::KeyPrefix,
        _: Option<storage::Revision>,
    ) -> BoxFut<'c, Result<storage::Watch, storage::StorageError>>
    where
        'a: 'c,
        'b: 'c,
        Self: 'c,
    {
        fail_fut()
    }
    fn compact<'a, 'c>(
        &'a self,
        _: storage::Revision,
    ) -> BoxFut<'c, Result<storage::Revision, storage::StorageError>>
    where
        'a: 'c,
        Self: 'c,
    {
        fail_fut()
    }
}

#[tokio::test]
async fn prepare_and_validate_fail_closed_on_storage_error() {
    let store: Arc<dyn StorageBackend> = Arc::new(FailingListStore);
    let cache = crate::service_alloc::ServiceAllocCache::new_shared();
    let cidr = default_cidr();

    let mut np = svc(Some("NodePort"), json!({ "ports": [{ "port": 80 }] }));
    assert!(matches!(
        crate::service::prepare(&store, &mut np).await,
        Err(ServiceError::Storage(_))
    ));
    let mut cip = svc(Some("ClusterIP"), json!({ "ports": [{ "port": 80 }] }));
    assert!(matches!(
        prepare(&store, &mut cip, &cidr).await,
        Err(ServiceError::Storage(_))
    ));
    assert!(matches!(
        cache.prepare_create(&store, &mut cip, &cidr).await,
        Err(ServiceError::Storage(_))
    ));
    assert!(matches!(
        validate_on_write(&store, &our_key(), None, &mut cip, &cidr).await,
        Err(ServiceError::Storage(_))
    ));
    // Short-circuit: ClusterIP service needs no NodePort storage scan.
    let mut cip_only = svc(None, json!({ "ports": [{ "port": 80 }] }));
    assert!(crate::service::prepare(&store, &mut cip_only).await.is_ok());
    // Short-circuit: headless service needs no ClusterIP storage scan.
    let mut headless = svc(
        Some("ClusterIP"),
        json!({ "ports": [{ "port": 80 }], "clusterIP": "None" }),
    );
    assert!(prepare(&store, &mut headless, &cidr).await.is_ok());
}

#[tokio::test]
#[ignore]
async fn bench_service_alloc_1000_services() {
    let total = 1000usize;
    let cidr = default_cidr();

    // Legacy path: full list scans on prepare + post-create collision heal.
    let legacy_store: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let t0 = std::time::Instant::now();
    for i in 0..total {
        let mut body = if i % 10 == 0 {
            svc(Some("NodePort"), json!({ "ports": [{ "port": 80 }] }))
        } else {
            svc(None, json!({ "ports": [{ "port": 80 }] }))
        };
        let name = format!("s-{i}");
        body["metadata"]["name"] = json!(&name);
        crate::service::prepare(&legacy_store, &mut body)
            .await
            .unwrap();
        prepare(&legacy_store, &mut body, &cidr).await.unwrap();
        let key = Key::new("", "services", "default", &name);
        let entry = legacy_store.create(&key, body).await.unwrap();
        let entry = crate::service::heal_nodeport_collision(&legacy_store, &key, entry).await;
        let _ = heal_clusterip_collision(&legacy_store, &key, entry, &cidr).await;
    }
    let legacy_ms = t0.elapsed().as_secs_f64() * 1000.0;

    // Optimized path: version-fenced ServiceAllocCache + zero-contention fence.
    let fast_store: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let cache = crate::service_alloc::ServiceAllocCache::new_shared();
    let t1 = std::time::Instant::now();
    for i in 0..total {
        let mut body = if i % 10 == 0 {
            svc(Some("NodePort"), json!({ "ports": [{ "port": 80 }] }))
        } else {
            svc(None, json!({ "ports": [{ "port": 80 }] }))
        };
        let name = format!("s-{i}");
        body["metadata"]["name"] = json!(&name);
        let fence = cache
            .prepare_create(&fast_store, &mut body, &cidr)
            .await
            .unwrap();
        let gb = fast_store.current_revision().await.unwrap();
        let sc = fast_store.group_revision("services").await.unwrap();
        let key = Key::new("", "services", "default", &name);
        let entry = fast_store.create(&key, body).await.unwrap();
        assert_eq!(Some(sc), fence.snapshot_rev);
        assert_eq!(entry.mod_revision, gb + 1);
        cache.record_created(
            sc,
            entry.mod_revision,
            cidr,
            fence.allocated_ip,
            &fence.allocated_nodeports,
        );
    }
    let fast_ms = t1.elapsed().as_secs_f64() * 1000.0;
    let speedup = legacy_ms / fast_ms.max(0.001);
    println!(
        "BENCH_JSON: {{\"bench\":\"service_alloc_1000_services\",\"total\":{total},\"before_ms\":{legacy_ms:.3},\"after_ms\":{fast_ms:.3},\"speedup\":{speedup:.1}}}"
    );
}
