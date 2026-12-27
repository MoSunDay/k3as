//! Lifecycle of one embedded ORkv-backed RDB cluster node (`start_rdb_node` /
//! `stop_rdb_node`) with `OrkvNativeCluster`, `ExtentRuntime`, multi-protocol fronts,
//! and HTTP admin plane.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use infra::Shutdown;
use rdb::cluster_port::{
    open_orkv_native_cluster, orkv_cluster_close, orkv_cluster_make_store_dispatcher,
    orkv_cluster_status, OrkvClusterConfig, OrkvClusterStatus, OrkvNativeCluster, OrkvNodeRole,
    OrkvPeerSpec, ReadPreference, ReplMode,
};
use rdb::extent::runtime::{
    start_extent_runtime, stop_extent_runtime, ExtentRuntime, ExtentRuntimeConfig,
};
use rdb::storage_port::keyspace::KeyspaceLayout;
use rdb::{conf, ds, monitor, resp, s3, sql, state, store, topology};
use tokio::task::JoinHandle;

use crate::config::{advertise_addr_for, RdbBoundEndpoints, RdbNodeConfig, RdbTopology};
use crate::fronts::{listener_local_str, spawn_protocol_listeners};
use crate::http_admin::bind_and_spawn_admin;

/// Live handle to one embedded distributed RDB node.
pub struct RdbNodeHandle {
    pub node_id: u64,
    pub node_name: String,
    pub store: Arc<store::Store>,
    pub cluster: Arc<OrkvNativeCluster>,
    pub shared: Arc<state::Shared>,
    pub extent_rt: Option<Arc<ExtentRuntime>>,
    pub endpoints: RdbBoundEndpoints,
    pub topology_cache: Arc<RwLock<Option<RdbTopology>>>,
    pub(crate) last_reconciled_peers: Mutex<Vec<OrkvPeerSpec>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    closed: AtomicBool,
}

fn recover_sql_floor(shared: &state::Shared) {
    let key_floor = sql::tx::floor::recover(&shared.store);
    let floor = if key_floor > 0 {
        key_floor
    } else {
        sql::tx::floor::scan_max_ts(&shared.store)
    };
    if key_floor == 0 && floor > 0 {
        let mut batch = store::WriteBatch::default();
        sql::tx::floor::stamp(&mut batch, floor);
        let _ = store::ops::batch_write(&shared.store, batch);
    }
    shared.sql_ts.advance_to(floor);
}

fn build_orkv_cluster_cfg(cfg: &RdbNodeConfig, advertise_resp: &str) -> OrkvClusterConfig {
    let peers: Vec<OrkvPeerSpec> = cfg
        .peers
        .iter()
        .filter_map(|raw| OrkvPeerSpec::parse(raw))
        .collect();
    let repl_mode = if cfg.repl_mode.trim().is_empty() {
        ReplMode::SemiSyncQuorumMem
    } else {
        ReplMode::parse_str(&cfg.repl_mode)
    };
    let read_pref = if cfg.read_preference.trim().is_empty() {
        if cfg.initial_leader_id == Some(cfg.node_id) {
            ReadPreference::Leader
        } else {
            ReadPreference::FollowerOk
        }
    } else {
        ReadPreference::parse_str(&cfg.read_preference)
    };
    OrkvClusterConfig {
        node_id: cfg.node_id.max(1),
        cluster_id: 1,
        repl_bind: cfg.repl_bind.clone(),
        advertise_addr: advertise_resp.to_string(),
        repl_mode,
        region_peers: peers,
        read_preference: read_pref,
        io_rate_limit_mbps: 0,
        lease_ms: 1_500,
        heartbeat_timeout_ms: 1_000,
        ack_timeout_ms: 2_000,
        initial_leader_id: cfg.initial_leader_id,
        region_count: cfg.region_count.clamp(1, 1024),
        repl_compression_lz4: true,
        flat_lease_enabled: true,
        transport_lanes_per_peer: 2,
    }
}

fn attach_store_cluster(st: &Arc<store::Store>, cluster: &Arc<OrkvNativeCluster>) {
    match **st {
        store::Store::Orkv(ref orkv_st) => {
            store::orkv_store::attach_write_dispatcher(
                orkv_st,
                orkv_cluster_make_store_dispatcher(Arc::clone(cluster)),
            );
        }
    }
    state::attach_orkv_cluster(st, cluster);
}

fn detach_store_cluster(st: &Arc<store::Store>) {
    match **st {
        store::Store::Orkv(ref orkv_st) => {
            store::orkv_store::detach_write_dispatcher(orkv_st);
        }
    }
    state::detach_orkv_cluster(st);
}


fn spawn_follower_catalog_sync(
    shared: Arc<state::Shared>,
    cluster: Arc<OrkvNativeCluster>,
    shutdown: Shutdown,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut last_lsn: u64 = 0;
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
            }
            let st = orkv_cluster_status(&cluster);
            if matches!(st.role, OrkvNodeRole::Follower | OrkvNodeRole::Learner)
                && st.applied_lsn != last_lsn
            {
                state::hydrate_local_catalog(&shared);
                last_lsn = st.applied_lsn;
            }
        }
    })
}

/// Boot one embedded distributed RDB node on `cfg` with all configured protocol fronts.
pub async fn start_rdb_node(
    cfg: RdbNodeConfig,
    shutdown: Shutdown,
) -> Result<RdbNodeHandle, String> {
    std::fs::create_dir_all(&cfg.data_dir)
        .map_err(|e| format!("create rdb data dir {}: {e}", cfg.data_dir.display()))?;
    let store_path = cfg.data_dir.join("store");
    let store_path_str = store_path
        .to_str()
        .ok_or_else(|| format!("non-UTF8 rdb store path: {}", store_path.display()))?;

    let st = Arc::new(store::open_named_backend(store_path_str, "orkv")?);
    let collector = Arc::new(monitor::new_collector());
    monitor::attach_store(&collector, Arc::clone(&st));

    let resp_listener = if !cfg.resp_bind.trim().is_empty() {
        Some(resp::bind(&cfg.resp_bind)?)
    } else {
        None
    };
    let bound_resp_raw = match &resp_listener {
        Some(l) => listener_local_str(l)?,
        None => String::new(),
    };
    let adv_ip = cfg.advertise_ip.as_deref();
    let adv_resp = advertise_addr_for(&bound_resp_raw, adv_ip);

    let lsm = store::as_orkv_db(&st)
        .map(|db| Arc::clone(&db.lsm))
        .ok_or_else(|| "rdb store is not backed by writable ORkvDb".to_string())?;
    let htap_dir = store::db_path(&st).join("learner_htap");
    let cluster_cfg = build_orkv_cluster_cfg(&cfg, &adv_resp);
    let cluster = open_orkv_native_cluster(lsm, cluster_cfg, Some(Path::new(&htap_dir)))
        .map_err(|e| format!("open OrkvNativeCluster failed: {e}"))?;

    attach_store_cluster(&st, &cluster);
    monitor::attach_cluster(&collector, Arc::clone(&cluster));

    let init_status = orkv_cluster_status(&cluster);
    let adv_repl = advertise_addr_for(&init_status.repl_addr, adv_ip);

    let rdb_conf = conf::Config {
        keyspace_layout: KeyspaceLayout::OrderedNative,
        store_path: store_path_str.to_string(),
        bind: adv_resp.clone(),
        raft_token: cfg.admin_token.clone(),
        extent_bind: cfg.extent_bind.clone(),
        extent_node_id: cfg.node_id.max(1),
        extent_peers: cfg.extent_peers.clone(),
        ..conf::Config::default()
    };

    let is_leader = matches!(
        init_status.role,
        OrkvNodeRole::Leader | OrkvNodeRole::Standalone
    );
    let mut raft_stub = state::stub_raft(&rdb_conf);
    raft_stub.is_leader = is_leader;
    raft_stub.leader_addr = init_status
        .leader_hint
        .clone()
        .unwrap_or_else(|| adv_resp.clone());
    raft_stub.state_label = match init_status.role {
        OrkvNodeRole::Leader | OrkvNodeRole::Standalone => "Leader".to_string(),
        OrkvNodeRole::Follower => "Follower".to_string(),
        OrkvNodeRole::Learner => "Learner".to_string(),
    };
    raft_stub.local_sink = Some(Arc::clone(&st));

    let shared = Arc::new(state::Shared {
        conf: rdb_conf,
        mode: state::Mode::Normal,
        store: Arc::clone(&st),
        topology: Arc::new(RwLock::new(topology::empty())),
        raft: Arc::new(RwLock::new(raft_stub)),
        monitor: collector,
        latch: ds::latch::Latch::new(),
        wait_hub: ds::wait::WaitHub::new(),
        lite: Arc::new(rdb::lite::new_runtime()),
        sql_ts: Arc::new(sql::tx::Oracle::new()),
        migrating: Arc::new(RwLock::new(HashMap::new())),
        importing: Arc::new(RwLock::new(HashMap::new())),
        migrate_busy: Arc::new(AtomicBool::new(false)),
    });
    recover_sql_floor(&shared);
    state::hydrate_local_catalog(&shared);

    ds::expire::spawn_active_expire(Arc::clone(&shared));
    rdb::lite::spawn_background(Arc::clone(&shared));
    rdb::lite::redeliver_loop::spawn_redelivery_sweep(Arc::clone(&shared));
    rdb::lite::delay::spawn_delay_sweep(Arc::clone(&shared));
    rdb::lite::consumer_gc::spawn_consumer_gc(Arc::clone(&shared));
    sql::storage::gc::spawn_gc(Arc::clone(&shared));
    sql::columnar::gc::spawn_columnar_gc(Arc::clone(&shared));
    s3::checkpoint::spawn_publisher(Arc::clone(&shared));
    sql::dist::recover::spawn_recover(Arc::clone(&shared));

    let mut endpoints = RdbBoundEndpoints {
        repl_addr: adv_repl,
        resp_addr: adv_resp,
        ..Default::default()
    };

    let extent_rt = if !cfg.extent_bind.trim().is_empty() {
        let port = Arc::new(state::storage_port(&shared));
        let rt_cfg = ExtentRuntimeConfig {
            bind: cfg.extent_bind.clone(),
            node_id: cfg.node_id.max(1),
            peers: cfg.extent_peers.clone(),
            ..ExtentRuntimeConfig::default()
        };
        match start_extent_runtime(&cfg.data_dir, port, rt_cfg).await {
            Ok(rt) => {
                endpoints.extent_addr = advertise_addr_for(&rt.local_addr, adv_ip);
                state::attach_extent_runtime(&shared.store, Arc::clone(&rt));
                monitor::attach_extent_runtime(&shared.monitor, Arc::clone(&rt));
                Some(rt)
            }
            Err(e) => {
                detach_store_cluster(&st);
                orkv_cluster_close(&cluster);
                return Err(format!("start ExtentRuntime on {}: {e}", cfg.extent_bind));
            }
        }
    } else {
        None
    };

    let mut tasks = match spawn_protocol_listeners(
        &cfg,
        &shared,
        extent_rt.as_ref(),
        resp_listener,
        &mut endpoints,
        &shutdown,
    ) {
        Ok(t) => t,
        Err(e) => {
            if let Some(ref rt) = extent_rt {
                stop_extent_runtime(rt);
                state::detach_extent_runtime(&st);
            }
            detach_store_cluster(&st);
            orkv_cluster_close(&cluster);
            return Err(e);
        }
    };

    tasks.push(spawn_follower_catalog_sync(Arc::clone(&shared), Arc::clone(&cluster), shutdown.clone()));
    let topology_cache = Arc::new(RwLock::new(None));
    if !cfg.http_bind.trim().is_empty() {
        let (http_raw, task) = match bind_and_spawn_admin(
            &cfg.http_bind,
            Arc::clone(&shared),
            Arc::clone(&cluster),
            Arc::clone(&topology_cache),
            cfg.admin_token.clone(),
            shutdown.clone(),
        ) {
            Ok(v) => v,
            Err(e) => {
                for t in tasks {
                    t.abort();
                }
                if let Some(ref rt) = extent_rt {
                    stop_extent_runtime(rt);
                    state::detach_extent_runtime(&st);
                }
                detach_store_cluster(&st);
                orkv_cluster_close(&cluster);
                return Err(e);
            }
        };
        endpoints.http_addr = advertise_addr_for(&http_raw, adv_ip);
        tasks.push(task);
    }

    let initial_peers: Vec<OrkvPeerSpec> = cfg
        .peers
        .iter()
        .filter_map(|raw| OrkvPeerSpec::parse(raw))
        .collect();

    Ok(RdbNodeHandle {
        node_id: cfg.node_id.max(1),
        node_name: cfg.node_name,
        store: st,
        cluster,
        shared,
        extent_rt,
        endpoints,
        topology_cache,
        last_reconciled_peers: Mutex::new(initial_peers),
        tasks: Mutex::new(tasks),
        closed: AtomicBool::new(false),
    })
}

/// Gracefully and idempotently stop listeners, `ExtentRuntime`, and `OrkvNativeCluster`.
pub fn stop_rdb_node(handle: &RdbNodeHandle) {
    if handle.closed.swap(true, Ordering::AcqRel) {
        return;
    }
    let tasks = {
        let mut guard = handle
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut *guard)
    };
    for t in tasks {
        t.abort();
    }
    if let Some(ref rt) = handle.extent_rt {
        stop_extent_runtime(rt);
        state::detach_extent_runtime(&handle.store);
    }
    detach_store_cluster(&handle.store);
    orkv_cluster_close(&handle.cluster);
}

pub fn node_status(handle: &RdbNodeHandle) -> OrkvClusterStatus {
    orkv_cluster_status(&handle.cluster)
}

pub fn node_endpoints(handle: &RdbNodeHandle) -> RdbBoundEndpoints {
    handle.endpoints.clone()
}

pub fn update_cached_topology(handle: &RdbNodeHandle, topo: RdbTopology) {
    *handle
        .topology_cache
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(topo);
}
