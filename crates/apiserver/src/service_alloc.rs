//! Version-fenced O(1) ClusterIP & NodePort allocation cache for Service
//! creates (Round-5 optimization: B43 + B44).
//!
//! Previously each `POST /services` ran 3-4 full `/registry/services` scans
//! (`service::prepare`, `service_ip::prepare`, `heal_nodeport_collision`,
//! `heal_clusterip_collision`), degrading batch creation of `N` Services to
//! `O(N^2 log N)`.
//!
//! [`ServiceAllocCache`] caches the active `(used_ips, used_nodeports)` set
//! and monotonic lowest-free search cursors fenced to
//! `store.group_revision("services")`. On any out-of-band Service mutation
//! (DELETE / PUT / PATCH / concurrent CREATE), `group_revision("services")`
//! advances and the snapshot is rebuilt cleanly so freed holes are always
//! reclaimed lowest-first. On an uncontended create where
//! `svc_rev_before == snapshot_rev` and `entry.mod_revision == global_before + 1`,
//! zero concurrent writes occurred between allocation and commit: post-create
//! collision scans are mathematically unnecessary and skipped, and the cache
//! advances in O(1).

use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;
use std::sync::{Arc, RwLock};

use serde_json::{json, Value};
use storage::{KeyPrefix, StorageBackend};

use crate::service::{
    default_type_and_needs_nodeports, explicit_node_port, node_ports_of, protocol_of, ServiceError,
    NODE_PORT_MAX, NODE_PORT_MIN,
};
use crate::service_ip::{cluster_ip_of, ip_of, needs_cluster_ip, ServiceCidr};

/// Linearizability proof token produced by [`ServiceAllocCache::prepare_create`]
/// and checked right after `store.create`.
pub(crate) struct CreateAllocFence {
    /// `group_revision("services")` when the allocation snapshot was verified.
    pub(crate) snapshot_rev: Option<u64>,
    /// ClusterIP validated/allocated for this Service (if any).
    pub(crate) allocated_ip: Option<Ipv4Addr>,
    /// `(protocol, nodePort)` pairs validated/allocated for this Service.
    pub(crate) allocated_nodeports: Vec<(String, u16)>,
}

struct AllocSnapshot {
    group_rev: u64,
    cidr: ServiceCidr,
    used_ips: HashSet<Ipv4Addr>,
    used_nodeports: HashMap<String, HashSet<u16>>,
    /// Lowest host-order IPv4 address (`u64` to avoid `u32::MAX` overflow) that
    /// may be free inside `cidr`. Reset to `cidr.alloc_bounds().0` on rebuild.
    next_ip_cursor: u64,
    /// Lowest nodePort per protocol that may be free. Reset on rebuild.
    next_np_cursor: HashMap<String, u16>,
}

impl AllocSnapshot {
    fn from_entries(
        group_rev: u64,
        cidr: ServiceCidr,
        entries: &[Arc<storage::StoredEntry>],
    ) -> Self {
        let mut used_ips = HashSet::with_capacity(entries.len());
        let mut used_nodeports: HashMap<String, HashSet<u16>> = HashMap::new();
        for e in entries {
            if let Some(ip) = cluster_ip_of(&e.value) {
                used_ips.insert(ip);
            }
            for (proto, np) in node_ports_of(&e.value) {
                used_nodeports.entry(proto).or_default().insert(np);
            }
        }
        let (lo, _) = cidr.alloc_bounds();
        Self {
            group_rev,
            cidr,
            used_ips,
            used_nodeports,
            next_ip_cursor: u64::from(lo),
            next_np_cursor: HashMap::new(),
        }
    }

    fn allocate_nodeports(&self, body: &mut Value) -> Result<Vec<(String, u16)>, ServiceError> {
        let Some(ports) = body
            .pointer_mut("/spec/ports")
            .and_then(Value::as_array_mut)
        else {
            return Ok(Vec::new());
        };
        let mut ours: Vec<(String, u16)> = Vec::with_capacity(ports.len());
        let mut local_cursors: HashMap<String, u16> = HashMap::new();
        for port in ports.iter_mut() {
            let proto = protocol_of(port);
            let explicit = match explicit_node_port(port) {
                None => None,
                Some(Err(e)) => return Err(e),
                Some(Ok(n)) => {
                    if !(NODE_PORT_MIN..=NODE_PORT_MAX).contains(&n) {
                        return Err(ServiceError::Invalid(format!(
                            "nodePort {n} is out of range: must be between \
                             {NODE_PORT_MIN} and {NODE_PORT_MAX}"
                        )));
                    }
                    Some(n)
                }
            };
            let proto_used = self.used_nodeports.get(&proto);
            let chosen = match explicit {
                Some(n) => n,
                None => {
                    let base = self
                        .next_np_cursor
                        .get(&proto)
                        .copied()
                        .unwrap_or(NODE_PORT_MIN);
                    let start = local_cursors.get(&proto).copied().unwrap_or(base).max(base);
                    let found = (start..=NODE_PORT_MAX).find(|p| {
                        let taken_snap = proto_used.is_some_and(|s| s.contains(p));
                        let taken_ours = ours.iter().any(|(pr, np)| *np == *p && pr == &proto);
                        !taken_snap && !taken_ours
                    });
                    let Some(free_port) = found else {
                        return Err(ServiceError::Invalid(format!(
                            "NodePort range {NODE_PORT_MIN}-{NODE_PORT_MAX} exhausted"
                        )));
                    };
                    local_cursors.insert(proto.clone(), free_port + 1);
                    free_port
                }
            };
            if ours.iter().any(|(pr, np)| *np == chosen && pr == &proto) {
                return Err(ServiceError::Invalid(format!(
                    "duplicate nodePort {chosen} for protocol {proto}"
                )));
            }
            if proto_used.is_some_and(|s| s.contains(&chosen)) {
                return Err(ServiceError::Invalid(format!(
                    "nodePort {chosen} for protocol {proto} is already allocated"
                )));
            }
            ours.push((proto, chosen));
            if explicit.is_none() {
                if let Some(obj) = port.as_object_mut() {
                    obj.insert("nodePort".into(), json!(chosen));
                }
            }
        }
        Ok(ours)
    }

    fn allocate_cluster_ip(
        &self,
        body: &mut Value,
        cidr: &ServiceCidr,
    ) -> Result<Option<Ipv4Addr>, ServiceError> {
        let explicit = body
            .pointer("/spec/clusterIP")
            .filter(|v| !v.is_null())
            .and_then(Value::as_str)
            .map(str::to_string);
        let ip = match explicit.as_deref() {
            Some("None") => return Ok(None),
            Some(s) => {
                let ip: Ipv4Addr = s.parse().map_err(|_| {
                    ServiceError::Invalid(format!(
                        "clusterIP {s:?} is not a valid IPv4 address (service CIDR {cidr})"
                    ))
                })?;
                if !cidr.contains(ip) {
                    return Err(ServiceError::Invalid(format!(
                        "clusterIP {ip} is outside the service CIDR {cidr}"
                    )));
                }
                if !cidr.is_allocatable(ip) {
                    return Err(ServiceError::Invalid(format!(
                        "clusterIP {ip} is a network or broadcast address in service CIDR {cidr}"
                    )));
                }
                if self.used_ips.contains(&ip) {
                    return Err(ServiceError::Invalid(format!(
                        "clusterIP {ip} is already allocated"
                    )));
                }
                ip
            }
            None => {
                let (lo, hi) = cidr.alloc_bounds();
                let mut cur = self.next_ip_cursor.max(u64::from(lo));
                let hi64 = u64::from(hi);
                let mut found = None;
                while cur <= hi64 {
                    let cand = ip_of(cur as u32);
                    if !self.used_ips.contains(&cand) {
                        found = Some(cand);
                        break;
                    }
                    cur += 1;
                }
                found.ok_or_else(|| {
                    ServiceError::Invalid(format!("service CIDR {cidr} exhausted"))
                })?
            }
        };
        if explicit.is_none() {
            if let Some(spec) = body.get_mut("spec").and_then(Value::as_object_mut) {
                spec.insert("clusterIP".into(), json!(ip.to_string()));
            }
        }
        Ok(Some(ip))
    }
}

/// Shared version-fenced Service allocator state attached to `AppState`.
pub(crate) struct ServiceAllocCache {
    inner: RwLock<Option<AllocSnapshot>>,
}

impl ServiceAllocCache {
    pub(crate) fn new_shared() -> Arc<Self> {
        Arc::new(Self {
            inner: RwLock::new(None),
        })
    }

    /// Default `spec.type`, validate/allocate NodePorts and ClusterIP for a
    /// `POST /services` create, and return a linearizability fence token.
    pub(crate) async fn prepare_create(
        &self,
        store: &Arc<dyn StorageBackend>,
        body: &mut Value,
        cidr: &ServiceCidr,
    ) -> Result<CreateAllocFence, ServiceError> {
        let needs_np = default_type_and_needs_nodeports(body);
        let needs_ip = needs_cluster_ip(body);
        if !needs_np && !needs_ip {
            let rev = store
                .group_revision("services")
                .await
                .map_err(|e| ServiceError::Storage(e.to_string()))?;
            return Ok(CreateAllocFence {
                snapshot_rev: Some(rev),
                allocated_ip: None,
                allocated_nodeports: Vec::new(),
            });
        }

        let current_rev = store
            .group_revision("services")
            .await
            .map_err(|e| ServiceError::Storage(e.to_string()))?;

        // Fast path: cached snapshot matches live `group_revision("services")`.
        {
            let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
            if let Some(snap) = guard.as_ref() {
                if snap.group_rev == current_rev && snap.cidr == *cidr {
                    let allocated_nodeports = if needs_np {
                        snap.allocate_nodeports(body)?
                    } else {
                        Vec::new()
                    };
                    let allocated_ip = if needs_ip {
                        snap.allocate_cluster_ip(body, cidr)?
                    } else {
                        None
                    };
                    return Ok(CreateAllocFence {
                        snapshot_rev: Some(current_rev),
                        allocated_ip,
                        allocated_nodeports,
                    });
                }
            }
        }

        // Cache miss / invalidation: rebuild once from storage.
        let rev_before = store
            .group_revision("services")
            .await
            .map_err(|e| ServiceError::Storage(e.to_string()))?;
        let (entries, _) = store
            .list_shared_with_revision(&KeyPrefix::new("", "services", None))
            .await
            .map_err(|e| ServiceError::Storage(e.to_string()))?;
        let rev_after = store
            .group_revision("services")
            .await
            .map_err(|e| ServiceError::Storage(e.to_string()))?;

        let snap = AllocSnapshot::from_entries(rev_before, *cidr, &entries);
        let allocated_nodeports = if needs_np {
            snap.allocate_nodeports(body)?
        } else {
            Vec::new()
        };
        let allocated_ip = if needs_ip {
            snap.allocate_cluster_ip(body, cidr)?
        } else {
            None
        };

        let snapshot_rev = if rev_before == rev_after {
            let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
            if guard.as_ref().is_none_or(|g| g.group_rev <= rev_before) {
                *guard = Some(snap);
            }
            Some(rev_before)
        } else {
            None
        };

        Ok(CreateAllocFence {
            snapshot_rev,
            allocated_ip,
            allocated_nodeports,
        })
    }

    /// Incrementally record an uncontended Service create into the cache.
    pub(crate) fn record_created(
        &self,
        expected_rev: u64,
        new_rev: u64,
        cidr: ServiceCidr,
        allocated_ip: Option<Ipv4Addr>,
        allocated_nodeports: &[(String, u16)],
    ) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Some(snap) = guard.as_mut() else {
            return;
        };
        if snap.group_rev != expected_rev || snap.cidr != cidr {
            return;
        }
        if let Some(ip) = allocated_ip {
            snap.used_ips.insert(ip);
            let (lo, hi) = cidr.alloc_bounds();
            let mut cur = snap.next_ip_cursor.max(u64::from(lo));
            let hi64 = u64::from(hi);
            while cur <= hi64 && snap.used_ips.contains(&ip_of(cur as u32)) {
                cur += 1;
            }
            snap.next_ip_cursor = cur;
        }
        for (proto, np) in allocated_nodeports {
            snap.used_nodeports
                .entry(proto.clone())
                .or_default()
                .insert(*np);
            let cur = snap
                .next_np_cursor
                .entry(proto.clone())
                .or_insert(NODE_PORT_MIN);
            while *cur <= NODE_PORT_MAX
                && snap
                    .used_nodeports
                    .get(proto)
                    .is_some_and(|s| s.contains(cur))
            {
                *cur += 1;
            }
        }
        snap.group_rev = new_rev;
    }
}
