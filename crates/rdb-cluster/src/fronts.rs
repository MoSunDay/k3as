//! Multi-protocol listener binding & cancellable task spawning for an embedded
//! `k3as` RDB node (RESP, MySQL, PGWire, Hrana, S3+Extent, ES, Kafka, AMQP).

use std::future::Future;
use std::sync::Arc;

use infra::Shutdown;
use rdb::extent::runtime::ExtentRuntime;
use rdb::{amqp, es, kafka, resp, s3, sql, state};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use crate::config::{advertise_addr_for, RdbBoundEndpoints, RdbNodeConfig};

pub(crate) fn spawn_cancellable<F>(shutdown: Shutdown, fut: F) -> JoinHandle<()>
where
    F: Future + Send + 'static,
{
    tokio::spawn(async move {
        tokio::select! {
            _ = shutdown.cancelled() => {}
            _ = fut => {}
        }
    })
}

pub(crate) fn listener_local_str(l: &TcpListener) -> Result<String, String> {
    l.local_addr()
        .map(|a| a.to_string())
        .map_err(|e| format!("listener local_addr: {e}"))
}

/// Bind and spawn all optional protocol listeners configured on `cfg`, recording
/// every resolved advertisable endpoint onto `endpoints`.
pub(crate) fn spawn_protocol_listeners(
    cfg: &RdbNodeConfig,
    shared: &Arc<state::Shared>,
    extent_rt: Option<&Arc<ExtentRuntime>>,
    resp_listener: Option<TcpListener>,
    endpoints: &mut RdbBoundEndpoints,
    shutdown: &Shutdown,
) -> Result<Vec<JoinHandle<()>>, String> {
    let adv_ip = cfg.advertise_ip.as_deref();
    let mut tasks = Vec::new();

    if let Some(l) = resp_listener {
        tasks.push(spawn_cancellable(
            shutdown.clone(),
            resp::serve(l, Arc::clone(shared)),
        ));
    }
    if !cfg.mysql_bind.trim().is_empty() {
        let l = sql::front::bind(&cfg.mysql_bind)?;
        endpoints.mysql_addr = advertise_addr_for(&listener_local_str(&l)?, adv_ip);
        tasks.push(spawn_cancellable(
            shutdown.clone(),
            sql::front::serve(l, Arc::clone(shared)),
        ));
    }
    if !cfg.pg_bind.trim().is_empty() {
        let l = sql::pg::bind(&cfg.pg_bind)?;
        endpoints.pg_addr = advertise_addr_for(&listener_local_str(&l)?, adv_ip);
        tasks.push(spawn_cancellable(
            shutdown.clone(),
            sql::pg::serve(l, Arc::clone(shared)),
        ));
    }
    if !cfg.hrana_bind.trim().is_empty() {
        let l = sql::hrana::bind(&cfg.hrana_bind)?;
        endpoints.hrana_addr = advertise_addr_for(&listener_local_str(&l)?, adv_ip);
        tasks.push(spawn_cancellable(
            shutdown.clone(),
            sql::hrana::serve(l, Arc::clone(shared)),
        ));
    }
    if !cfg.s3_bind.trim().is_empty() {
        let l = s3::http::bind(&cfg.s3_bind)?;
        endpoints.s3_addr = advertise_addr_for(&listener_local_str(&l)?, adv_ip);
        if let Some(rt) = extent_rt {
            let s3_root = cfg.data_dir.join("s3");
            let obj_st =
                s3::object::open(&s3_root).map_err(|e| format!("open s3 object store: {e}"))?;
            tasks.push(spawn_cancellable(
                shutdown.clone(),
                s3::http::serve_with_cluster(
                    l,
                    obj_st,
                    cfg.admin_token.clone(),
                    Arc::clone(&rt.s3_backend),
                ),
            ));
        } else {
            tasks.push(spawn_cancellable(
                shutdown.clone(),
                s3::http::serve(l, Arc::clone(shared)),
            ));
        }
    }
    if !cfg.es_bind.trim().is_empty() {
        let l = es::http::bind(&cfg.es_bind)?;
        endpoints.es_addr = advertise_addr_for(&listener_local_str(&l)?, adv_ip);
        tasks.push(spawn_cancellable(
            shutdown.clone(),
            es::http::serve(l, Arc::clone(shared), cfg.admin_token.clone()),
        ));
    }
    if !cfg.kafka_bind.trim().is_empty() {
        let l = kafka::bind(&cfg.kafka_bind)?;
        endpoints.kafka_addr = advertise_addr_for(&listener_local_str(&l)?, adv_ip);
        tasks.push(spawn_cancellable(
            shutdown.clone(),
            kafka::serve(l, Arc::clone(shared)),
        ));
    }
    if !cfg.amqp_bind.trim().is_empty() {
        let l = amqp::bind(&cfg.amqp_bind)?;
        endpoints.amqp_addr = advertise_addr_for(&listener_local_str(&l)?, adv_ip);
        tasks.push(spawn_cancellable(
            shutdown.clone(),
            amqp::serve(l, Arc::clone(shared)),
        ));
    }
    Ok(tasks)
}
