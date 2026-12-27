//! Real BEFORE vs AFTER performance benchmarks for `crates/rdb-cluster` (`07-4`):
//! 1. Follower SQL catalog fingerprint-gated sync vs unconditional
//!    `hydrate_local_catalog` under non-DDL write load.
//! 2. HTTP Admin Keep-Alive batch reuse (`http_get_batch_keepalive`) vs cold
//!    per-request TCP dials.

use infra::Shutdown;
use rdb::{state, store};
use rdb_cluster::{
    catalog_fingerprint, http_get_batch_keepalive, http_get_json, start_rdb_node, stop_rdb_node,
    sync_follower_catalog_if_changed, RdbNodeConfig,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bench_follower_catalog_fingerprint_gate_and_http_admin_keepalive() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let shutdown = Shutdown::new();
    let n1 = start_rdb_node(
        RdbNodeConfig {
            data_dir: tmp.path().join("cat-bench"),
            node_id: 1,
            node_name: "bench-node".into(),
            initial_leader_id: Some(1),
            repl_bind: "127.0.0.1:0".into(),
            resp_bind: "127.0.0.1:0".into(),
            http_bind: "127.0.0.1:0".into(),
            ..Default::default()
        },
        shutdown.clone(),
    )
    .await
    .expect("start node");

    // Seed 20 SQL catalog entries + 2,000 non-DDL KV keys (realistic mixed workload).
    let mut wb = store::WriteBatch::default();
    for i in 0..20 {
        let mut k = state::EMBEDDED_CATALOG_PREFIX.to_vec();
        k.extend_from_slice(format!("sql_catalog/default/tbl_{i:02}").as_bytes());
        let val = format!(
            r#"{{"name":"tbl_{i:02}","columns":[{{"name":"id","ty":"INT"}},{{"name":"v","ty":"TEXT"}}]}}"#
        );
        wb.put(k, val.as_bytes());
    }
    for i in 0..2_000 {
        wb.put(
            format!("kv:hot:{i:05}").into_bytes(),
            b"payload-value-1234567890",
        );
    }
    store::ops::batch_write(&n1.store, wb).expect("seed batch");

    let mut fp = catalog_fingerprint(&n1.store);
    state::hydrate_local_catalog(&n1.shared);
    assert!(!sync_follower_catalog_if_changed(&n1.shared, &mut fp));

    // BEFORE: 200 sync ticks calling unconditional `hydrate_local_catalog` on non-DDL traffic.
    let iters = 200usize;
    let t_before = std::time::Instant::now();
    for _ in 0..iters {
        state::hydrate_local_catalog(&n1.shared);
    }
    let dur_before = t_before.elapsed();

    // AFTER: 200 sync ticks using zero-allocation FNV-1a fingerprint gate.
    let t_after = std::time::Instant::now();
    let mut hydrated_cnt = 0usize;
    for _ in 0..iters {
        if sync_follower_catalog_if_changed(&n1.shared, &mut fp) {
            hydrated_cnt += 1;
        }
    }
    let dur_after = t_after.elapsed();
    assert_eq!(hydrated_cnt, 0);

    // Lossless check: a real DDL write immediately triggers hydration on the very next call!
    let mut ddl_k = state::EMBEDDED_CATALOG_PREFIX.to_vec();
    ddl_k.extend_from_slice(b"sql_catalog/default/tbl_new");
    let mut ddl_wb = store::WriteBatch::default();
    ddl_wb.put(ddl_k, br#"{"name":"tbl_new"}"#);
    store::ops::batch_write(&n1.store, ddl_wb).expect("ddl write");
    assert!(sync_follower_catalog_if_changed(&n1.shared, &mut fp));
    {
        let r = n1.shared.raft.read().unwrap();
        assert!(r.kv.contains_key("sql_catalog/default/tbl_new"));
    }

    let speedup = dur_before.as_secs_f64() / dur_after.as_secs_f64().max(1e-9);
    println!(
        "[BENCH 07-4 follower catalog sync x{iters} ticks] BEFORE={dur_before:?} AFTER={dur_after:?} speedup={speedup:.1}x"
    );

    // HTTP Admin Keep-Alive 64-req batch vs 64 cold TCP connections.
    let paths: Vec<&str> = vec!["/healthz"; 64];
    let t_ka_before = std::time::Instant::now();
    for _ in 0..64 {
        let (code, _) = http_get_json(&n1.endpoints.http_addr, "/healthz", None)
            .await
            .unwrap();
        assert_eq!(code, 200);
    }
    let dur_ka_before = t_ka_before.elapsed();

    let t_ka_after = std::time::Instant::now();
    let batch = http_get_batch_keepalive(&n1.endpoints.http_addr, &paths, None)
        .await
        .unwrap();
    let dur_ka_after = t_ka_after.elapsed();
    assert_eq!(batch.len(), 64);
    assert!(batch.iter().all(|(c, _)| *c == 200));
    let ka_speedup = dur_ka_before.as_secs_f64() / dur_ka_after.as_secs_f64().max(1e-9);
    println!(
        "[BENCH 07-4 HTTP admin Keep-Alive x64 reqs] BEFORE={dur_ka_before:?} AFTER={dur_ka_after:?} speedup={ka_speedup:.1}x"
    );

    // Verify replicated SQL DML floor advances Follower MVCC read clock even
    // when no DDL catalog entry changed (zero heavy rebuild, zero stale reads).
    let mut floor_wb = store::WriteBatch::default();
    rdb::sql::tx::floor::stamp(&mut floor_wb, 777);
    store::ops::batch_write(&n1.store, floor_wb).expect("stamp floor");
    assert!(
        !sync_follower_catalog_if_changed(&n1.shared, &mut fp),
        "DML-only floor advance must not trigger full catalog rebuild"
    );
    assert!(
        n1.shared.sql_ts.now() >= 777,
        "Follower sql_ts must advance past replicated floor 777"
    );

    shutdown.trigger();
    stop_rdb_node(&n1);
    assert!(
        speedup >= 5.0,
        "expected large fingerprint speedup, got {speedup:.1}x"
    );
    assert!(
        ka_speedup >= 2.0,
        "expected keep-alive speedup, got {ka_speedup:.1}x"
    );
}
