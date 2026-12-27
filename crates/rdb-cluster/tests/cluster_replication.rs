//! Real multi-node in-process ORkv Native Cluster integration tests:
//! - Dynamic Follower join via `reconcile_cluster_peers` (Standalone -> 2-node -> 3-node Leader)
//! - Single-WAL RESP `SET` on Leader replicated to all Followers' local ORkv LSM
//! - HTTP admin plane (`/healthz`, `/readyz`, `/admin/cluster/status`, `/admin/k3as/topology`)
//! - ExtentRuntime placement upsert on dynamic peer join

use std::time::Duration;

use infra::Shutdown;
use rdb::cluster_port::OrkvNodeRole;
use rdb_cluster::{
    build_initial_topology, fetch_cluster_status, fetch_health, fetch_topology, node_status,
    reconcile_cluster_peers, start_rdb_node, stop_rdb_node, RdbNodeConfig, RdbNodeRecord,
    JOIN_STATE_READY,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn encode_resp(args: &[&str]) -> Vec<u8> {
    let mut wire = format!("*{}\r\n", args.len());
    for a in args {
        wire.push_str(&format!("${}\r\n{}\r\n", a.len(), a));
    }
    wire.into_bytes()
}

async fn resp_auth_and_cmd(addr: &str, token: &str, args: &[&str]) -> String {
    let mut stream = TcpStream::connect(addr).await.expect("connect resp");
    let auth_wire = encode_resp(&["AUTH", token]);
    stream.write_all(&auth_wire).await.expect("write auth");
    let mut buf = vec![0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buf))
        .await
        .expect("auth timeout")
        .expect("auth read");
    let auth_reply = String::from_utf8_lossy(&buf[..n]);
    assert!(
        auth_reply.starts_with("+OK"),
        "expected +OK from AUTH, got: {auth_reply:?}"
    );

    let cmd_wire = encode_resp(args);
    stream.write_all(&cmd_wire).await.expect("write resp cmd");
    let n = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buf))
        .await
        .expect("cmd timeout")
        .expect("cmd read");
    String::from_utf8_lossy(&buf[..n]).to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_node_dynamic_join_replicates_resp_and_serves_http_admin() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let shutdown = Shutdown::new();

    // 1. Boot seed node 1 alone (starts Standalone until peer joins).
    let n1_cfg = RdbNodeConfig {
        data_dir: tmp.path().join("node1"),
        node_id: 1,
        node_name: "server-1".into(),
        initial_leader_id: Some(1),
        repl_bind: "127.0.0.1:0".into(),
        resp_bind: "127.0.0.1:0".into(),
        http_bind: "127.0.0.1:0".into(),
        extent_bind: "127.0.0.1:0".into(),
        ..Default::default()
    };
    let n1 = start_rdb_node(n1_cfg, shutdown.clone())
        .await
        .expect("start node1");
    assert_eq!(node_status(&n1).role, OrkvNodeRole::Standalone);
    assert!(!n1.endpoints.repl_addr.is_empty());
    assert!(!n1.endpoints.resp_addr.is_empty());
    assert!(!n1.endpoints.http_addr.is_empty());
    assert!(!n1.endpoints.extent_addr.is_empty());

    // 2. Boot Follower node 2 & node 3 knowing node 1 as seed leader.
    let n1_peer = format!("1@{}|{}", n1.endpoints.repl_addr, n1.endpoints.resp_addr);
    let n2 = start_rdb_node(
        RdbNodeConfig {
            data_dir: tmp.path().join("node2"),
            node_id: 2,
            node_name: "agent-1".into(),
            initial_leader_id: Some(1),
            repl_bind: "127.0.0.1:0".into(),
            resp_bind: "127.0.0.1:0".into(),
            http_bind: "127.0.0.1:0".into(),
            extent_bind: "127.0.0.1:0".into(),
            read_preference: "follower_ok".into(),
            peers: vec![n1_peer.clone()],
            extent_peers: vec![format!("1={}", n1.endpoints.extent_addr)],
            ..Default::default()
        },
        shutdown.clone(),
    )
    .await
    .expect("start node2");
    assert_eq!(node_status(&n2).role, OrkvNodeRole::Follower);

    let n3 = start_rdb_node(
        RdbNodeConfig {
            data_dir: tmp.path().join("node3"),
            node_id: 3,
            node_name: "agent-2".into(),
            initial_leader_id: Some(1),
            repl_bind: "127.0.0.1:0".into(),
            resp_bind: "127.0.0.1:0".into(),
            http_bind: "127.0.0.1:0".into(),
            extent_bind: "127.0.0.1:0".into(),
            read_preference: "follower_ok".into(),
            peers: vec![n1_peer],
            extent_peers: vec![format!("1={}", n1.endpoints.extent_addr)],
            ..Default::default()
        },
        shutdown.clone(),
    )
    .await
    .expect("start node3");
    assert_eq!(node_status(&n3).role, OrkvNodeRole::Follower);

    // 3. Build 3-node topology and reconcile all nodes (Server promotes Standalone -> Leader).
    let mut topo = build_initial_topology(1, "server-1", &n1.endpoints);
    topo.version = 3;
    topo.next_node_id = 4;
    for (nid, name, ep) in [
        (2u64, "agent-1", &n2.endpoints),
        (3u64, "agent-2", &n3.endpoints),
    ] {
        topo.nodes.push(RdbNodeRecord {
            node_id: nid,
            node_name: name.into(),
            role: "follower".into(),
            state: JOIN_STATE_READY.into(),
            repl_addr: ep.repl_addr.clone(),
            resp_addr: ep.resp_addr.clone(),
            http_addr: ep.http_addr.clone(),
            extent_addr: ep.extent_addr.clone(),
            updated_unix: 1,
            ..Default::default()
        });
    }

    let out1 = reconcile_cluster_peers(&n1, &topo).expect("reconcile n1");
    assert!(out1.promoted, "node1 should promote to Leader on peer join");
    assert_eq!(out1.active_peers, 3);
    assert_eq!(out1.extent_peers_upserted, 2);
    assert_eq!(node_status(&n1).role, OrkvNodeRole::Leader);

    let out2 = reconcile_cluster_peers(&n2, &topo).expect("reconcile n2");
    assert!(!out2.promoted);
    assert_eq!(out2.extent_peers_upserted, 2);

    let out3 = reconcile_cluster_peers(&n3, &topo).expect("reconcile n3");
    assert!(!out3.promoted);
    assert_eq!(out3.extent_peers_upserted, 2);

    // 4. Write via RESP on Leader and verify Single-WAL replication onto BOTH Followers!
    let set_reply =
        resp_auth_and_cmd(&n1.endpoints.resp_addr, "", &["SET", "k3as:dist:key", "hello-orkv"])
            .await;
    assert!(
        set_reply.starts_with("+OK"),
        "expected +OK from leader SET, got: {set_reply:?}"
    );
    for (label, ep) in [("node2", &n2.endpoints), ("node3", &n3.endpoints)] {
        let mut got = String::new();
        for _ in 0..50 {
            got = resp_auth_and_cmd(&ep.resp_addr, "", &["GET", "k3as:dist:key"]).await;
            if got.contains("hello-orkv") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            got.contains("hello-orkv"),
            "expected {label} RESP GET to observe replicated value, got: {got:?}"
        );
    }

    // 5. Verify HTTP admin endpoints + client helpers on all nodes.
    let st1 = fetch_cluster_status(&n1.endpoints.http_addr, None)
        .await
        .expect("fetch status n1");
    assert_eq!(st1.node_id, 1);
    assert_eq!(st1.role, OrkvNodeRole::Leader);

    let st2 = fetch_cluster_status(&n2.endpoints.http_addr, None)
        .await
        .expect("fetch status n2");
    assert_eq!(st2.node_id, 2);
    assert_eq!(st2.role, OrkvNodeRole::Follower);

    let h1 = fetch_health(&n1.endpoints.http_addr)
        .await
        .expect("fetch health n1");
    assert_eq!(h1.healthz_status, 200);
    assert_eq!(h1.readyz_status, 200);

    let fetched_topo = fetch_topology(&n1.endpoints.http_addr, None)
        .await
        .expect("fetch topology n1");
    assert_eq!(fetched_topo.nodes.len(), 3);

    // 6. Clean shutdown.
    shutdown.trigger();
    stop_rdb_node(&n3);
    stop_rdb_node(&n2);
    stop_rdb_node(&n1);
}
