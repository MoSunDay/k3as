//! Live Endpoints-backed upstream resolution (Sprint 18 / **S4**, Q28 —
//! recorded S7): views + lenient parsing + state fold + peer resolution for
//! the NodePort service plane and the Ingress gateway (Q32), fed by the
//! [`crate::endpoints_watch`] reflectors. Empty/missing Endpoints -> zero
//! peers -> the gateway gate answers 503 ([`crate::gate`]).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use serde_json::Value;
use storage::{StoredEntry, WatchEvent};
use tokio::sync::watch;

use crate::route::{PortRef, UpstreamRef};

/// A Service port view (`spec.ports[]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SvcPort {
    pub name: Option<String>,
    pub protocol: Option<String>,
    /// The Service port number.
    pub port: u16,
    /// `targetPort`; absent = identity (the Service port number).
    pub target_port: Option<TargetPort>,
    /// Allocated nodePort (Sprint 18 / S3) for NodePort-type Services.
    pub node_port: Option<u16>,
}

/// A `targetPort`: numeric or a port name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetPort {
    Number(u16),
    Named(String),
}

/// A Service view, keyed `ns/name` in [`ResolverState`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceView {
    pub namespace: String,
    pub name: String,
    /// `spec.type` (defaulted `ClusterIP` when absent).
    pub kind_type: String,
    pub ports: Vec<SvcPort>,
    /// `status.loadBalancer.ingress[0].ip` — the announced VIP for
    /// `LoadBalancer`-type Services (**T5.6 / T4.3 Scope B**, Q41);
    /// `None` while unannounced.
    pub ingress_ip: Option<String>,
    /// `spec.clusterIP` parsed as IPv4 (T4.3 Scope C, Q44); `None` for
    /// headless Services ("None"), absent, or unparseable values.
    pub cluster_ip: Option<Ipv4Addr>,
}

/// Endpoints port entry; `port` is the resolved container port.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EpPort {
    pub name: Option<String>,
    pub port: u16,
}

/// One Endpoints subset (`notReadyAddresses` are skipped: not serving).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct EpSubset {
    pub addresses: Vec<String>,
    /// Pre-parsed IPv4/IPv6 addresses populated at Endpoints parse time (B50a)
    /// so hot-path resolution avoids repeating `String::parse::<IpAddr>()`.
    pub parsed_ips: Vec<IpAddr>,
    pub ports: Vec<EpPort>,
}

/// An Endpoints view, keyed `ns/name` in [`ResolverState`].
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct EndpointsView {
    pub subsets: Vec<EpSubset>,
}

/// The folded cluster view: Services + Endpoints keyed `ns/name`.
#[derive(Clone, Debug, Default)]
pub struct ResolverState {
    pub services: crate::cow_map::CowMap<ServiceView>,
    pub endpoints: crate::cow_map::CowMap<EndpointsView>,
    /// `TrafficSplit` views keyed `ns/name` (T8.2, Q57) — folded by
    /// [`crate::traffic_watch`], consumed by [`crate::split`].
    pub splits: crate::cow_map::CowMap<crate::split::SplitView>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Resource {
    Services,
    Endpoints,
}

fn as_u16(v: &Value) -> Option<u16> {
    v.as_u64().and_then(|n| u16::try_from(n).ok())
}

fn nonempty_str(v: &Value, key: &str) -> Option<String> {
    let s = v.get(key).and_then(Value::as_str)?;
    (!s.is_empty()).then(|| s.to_string())
}

fn parse_target_port(v: &Value) -> Option<TargetPort> {
    match v {
        Value::Number(_) => Some(TargetPort::Number(as_u16(v)?)),
        Value::String(s) if !s.is_empty() => match s.parse::<u16>() {
            Ok(n) => Some(TargetPort::Number(n)),
            Err(_) => Some(TargetPort::Named(s.clone())),
        },
        _ => None,
    }
}

fn parse_svc_port(p: &Value) -> Option<SvcPort> {
    Some(SvcPort {
        name: nonempty_str(p, "name"),
        protocol: nonempty_str(p, "protocol"),
        port: as_u16(p.get("port")?)?,
        target_port: p.get("targetPort").and_then(parse_target_port),
        node_port: p.get("nodePort").and_then(as_u16),
    })
}

/// Parse a stored Service document; `None` = malformed (skip it).
pub fn parse_service(value: &Value) -> Option<ServiceView> {
    let meta = value.get("metadata")?;
    let name = nonempty_str(meta, "name")?;
    let namespace = nonempty_str(meta, "namespace").unwrap_or_else(|| "default".into());
    let spec = value.get("spec")?;
    let kind_type = nonempty_str(spec, "type").unwrap_or_else(|| "ClusterIP".into());
    let ports = spec
        .get("ports")
        .and_then(Value::as_array)
        .map(|ps| ps.iter().filter_map(parse_svc_port).collect())
        .unwrap_or_default();
    let ingress_ip = value
        .pointer("/status/loadBalancer/ingress")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|i| i.get("ip"))
        .and_then(Value::as_str)
        .filter(|ip| !ip.is_empty())
        .map(str::to_string);
    // Q44 (T4.3 Scope C): headless "None"/empty/unparseable -> None.
    let cluster_ip = spec
        .get("clusterIP")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && *s != "None")
        .and_then(|s| s.parse::<Ipv4Addr>().ok());
    Some(ServiceView {
        namespace,
        name,
        kind_type,
        ports,
        ingress_ip,
        cluster_ip,
    })
}

fn parse_ep_subset(s: &Value) -> EpSubset {
    let arr = |k: &str| s.get(k).and_then(Value::as_array).into_iter().flatten();
    let addresses: Vec<String> = arr("addresses")
        .filter_map(|a| nonempty_str(a, "ip"))
        .collect();
    let parsed_ips: Vec<IpAddr> = addresses
        .iter()
        .filter_map(|ip| ip.parse::<IpAddr>().ok())
        .collect();
    EpSubset {
        // `notReadyAddresses` intentionally skipped.
        addresses,
        parsed_ips,
        ports: arr("ports")
            .filter_map(|p| {
                Some(EpPort {
                    name: nonempty_str(p, "name"),
                    port: as_u16(p.get("port")?)?,
                })
            })
            .collect(),
    }
}

/// Parse a stored Endpoints document; `None` = malformed (skip it).
pub fn parse_endpoints(value: &Value) -> Option<EndpointsView> {
    nonempty_str(value.get("metadata")?, "name")?;
    let subsets = value
        .get("subsets")
        .and_then(Value::as_array)
        .map(|ss| ss.iter().map(parse_ep_subset).collect())
        .unwrap_or_default();
    Some(EndpointsView { subsets })
}

pub(crate) fn ns_name_of(value: &Value) -> Option<String> {
    let meta = value.get("metadata")?;
    let name = nonempty_str(meta, "name")?;
    let ns = nonempty_str(meta, "namespace").unwrap_or_else(|| "default".into());
    Some(format!("{ns}/{name}"))
}

/// `ns/name` from a `/registry/<resource>/<ns>/<name>` storage path (delete
/// events without a `prev` payload): last two segments, informer-style.
pub(crate) fn ns_name_from_path(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/registry/").unwrap_or(path);
    let segs: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
    match segs.len() {
        0 | 1 => None,
        n => Some(format!("{}/{}", segs[n - 2], segs[n - 1])),
    }
}

/// Replace one resource's map wholesale (the re-LIST step).
pub(crate) fn replace_all(
    state: &mut ResolverState,
    resource: Resource,
    entries: &[Arc<StoredEntry>],
) -> bool {
    match resource {
        Resource::Services => state.services.replace_from_iter(
            entries
                .iter()
                .filter_map(|e| Some((ns_name_of(&e.value)?, parse_service(&e.value)?))),
        ),
        Resource::Endpoints => state.endpoints.replace_from_iter(
            entries
                .iter()
                .filter_map(|e| Some((ns_name_of(&e.value)?, parse_endpoints(&e.value)?))),
        ),
    }
}

fn insert_or_drop<V: PartialEq + Clone>(
    map: &mut crate::cow_map::CowMap<V>,
    key: String,
    view: Option<V>,
) -> bool {
    match view {
        Some(v) => map.insert(key, v),
        None => map.remove(&key),
    }
}

/// Apply one watch event (idempotent; a malformed Put drops the key rather
/// than poisoning it). Returns `true` iff the folded view semantically changed.
pub(crate) fn fold_event(state: &mut ResolverState, resource: Resource, ev: &WatchEvent) -> bool {
    match ev {
        WatchEvent::Put(e) => {
            let Some(key) = ns_name_of(&e.value).or_else(|| ns_name_from_path(&e.key)) else {
                return false;
            };
            match resource {
                Resource::Services => {
                    insert_or_drop(&mut state.services, key, parse_service(&e.value))
                }
                Resource::Endpoints => {
                    insert_or_drop(&mut state.endpoints, key, parse_endpoints(&e.value))
                }
            }
        }
        WatchEvent::Delete { key, prev, .. } => {
            let k = prev
                .as_ref()
                .and_then(|p| ns_name_of(&p.value))
                .or_else(|| ns_name_from_path(key));
            match k {
                Some(k) => match resource {
                    Resource::Services => state.services.remove(&k),
                    Resource::Endpoints => state.endpoints.remove(&k),
                },
                None => false,
            }
        }
    }
}

/// Lookup: exact `ns/name` (fail-closed — never falls back across namespaces,
/// B49), or bare name (`default/<name>` first, else first `BTreeMap` match).
fn find_service<'a>(
    state: &'a ResolverState,
    service: &str,
) -> Option<(&'a String, &'a ServiceView)> {
    if let Some(hit) = state.services.get_key_value(service) {
        return Some(hit);
    }
    if service.contains('/') {
        return None;
    }
    let def = format!("default/{service}");
    if let Some(hit) = state.services.get_key_value(&def) {
        return Some(hit);
    }
    state.services.iter().find(|(_, v)| v.name == service)
}

/// Resolve one upstream against a state snapshot (pure; unit-testable).
pub fn resolve_with_state(state: &ResolverState, upstream: &UpstreamRef) -> Vec<SocketAddr> {
    let Some((key, svc)) = find_service(state, &upstream.service) else {
        return Vec::new();
    };
    let svc_port = match &upstream.port {
        PortRef::Number(n) => svc.ports.iter().find(|p| p.port == *n),
        PortRef::Named(n) => svc.ports.iter().find(|p| p.name.as_deref() == Some(n)),
    };
    let Some(svc_port) = svc_port else {
        return Vec::new();
    };
    // Absent targetPort = identity (the Service port number), k8s semantics.
    let target = svc_port
        .target_port
        .clone()
        .unwrap_or(TargetPort::Number(svc_port.port));
    let Some(ep) = state.endpoints.get(key) else {
        return Vec::new(); // missing Endpoints -> proxy 503
    };
    let mut peers = Vec::new();
    for subset in &ep.subsets {
        let Some(entry) = subset.ports.iter().find(|e| match &target {
            TargetPort::Number(p) => e.port == *p,
            TargetPort::Named(n) => e.name.as_deref() == Some(n),
        }) else {
            continue;
        };
        if !subset.parsed_ips.is_empty() {
            for &ip in &subset.parsed_ips {
                peers.push(SocketAddr::new(ip, entry.port));
            }
        } else {
            for ip in &subset.addresses {
                if let Ok(ip) = ip.parse::<IpAddr>() {
                    peers.push(SocketAddr::new(ip, entry.port));
                }
            }
        }
    }
    peers
}

/// Resolve a backend Service for a TrafficSplit (T8.2, Q57): the entry
/// Service's port first, then a single-port fallback for backend Services
/// whose port number drifted from the entry's.
pub fn resolve_backend(state: &ResolverState, upstream: &UpstreamRef) -> Vec<SocketAddr> {
    let peers = resolve_with_state(state, upstream);
    if !peers.is_empty() {
        return peers;
    }
    let Some((_, svc)) = find_service(state, &upstream.service) else {
        return Vec::new();
    };
    match svc.ports.as_slice() {
        [only] => resolve_with_state(
            state,
            &UpstreamRef {
                service: upstream.service.clone(),
                port: PortRef::Number(only.port),
            },
        ),
        _ => Vec::new(),
    }
}

/// Cheaply-clonable live resolver: watch receivers over the folded state —
/// Services + Endpoints (S4, Q28) and, since the openrusty rewrite (Q32),
/// the folded `networking.k8s.io/v1` Ingress set
/// ([`crate::ingress_watch::IngressMap`]) the Ingress gateway compiles.
#[derive(Clone, Debug)]
pub struct EndpointsResolver {
    pub(crate) rx: watch::Receiver<Arc<ResolverState>>,
    pub(crate) ingresses: watch::Receiver<Arc<crate::ingress_watch::IngressMap>>,
}

impl EndpointsResolver {
    /// The current state snapshot.
    pub fn snapshot(&self) -> Arc<ResolverState> {
        self.rx.borrow().clone()
    }

    /// Subscribe to Services + Endpoints folds (NodePort reconcile).
    pub fn subscribe(&self) -> watch::Receiver<Arc<ResolverState>> {
        self.rx.clone()
    }

    /// The current folded Ingress set.
    pub fn ingress_table(&self) -> Arc<crate::ingress_watch::IngressMap> {
        self.ingresses.borrow().clone()
    }

    /// Subscribe to Ingress folds (gateway recompiles on change).
    pub fn subscribe_ingresses(&self) -> watch::Receiver<Arc<crate::ingress_watch::IngressMap>> {
        self.ingresses.clone()
    }
}

#[cfg(test)]
mod tests;
