//! ClusterIP allocation at Service create time (TODO **T4.3 Scope C**,
//! decision **Q44**) + the write-path immutable-or-validate admission
//! (**S52-D0**, the T4.3 Scope C follow-up).
//!
//! Allocation rides the apiserver and mirrors the NodePort CAS self-heal
//! precedent in [`crate::service`]: on Service create a missing
//! `spec.clusterIP` is allocated lowest-free from `--service-cidr` (default
//! [`DEFAULT_SERVICE_CIDR`], the k3s default); an explicit clusterIP is
//! validated (IPv4, inside the CIDR, not already taken); a double
//! allocation lost to a concurrent writer between LIST and CREATE is
//! healed post-create via CAS retry ([`heal_clusterip_collision`]).
//! Headless Services (`clusterIP: "None"`) and `ExternalName` Services are
//! left untouched. The Router carries the VIP traffic on the ClusterIP
//! plane (Q44; see the `clusterip` module there).
//!
//! **S52-D0** extends the same judgment to every Service WRITE (replace /
//! patch / SSA apply) via [`validate_on_write`]: a stored clusterIP or
//! nodePort is immutable (change or drop -> 422 Invalid), otherwise the
//! exact create-path judgment (validate-or-allocate) runs on the final
//! object — cross-Service VIP / nodePort conflicts included.

use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fmt;
use std::net::Ipv4Addr;
use std::sync::Arc;
use storage::{Key, KeyPrefix, StorageBackend, StorageError, StoredEntry};

/// Default Service CIDR (k3s parity: `10.43.0.0/16`).
pub const DEFAULT_SERVICE_CIDR: &str = "10.43.0.0/16";

/// Bound on CAS retries when healing a post-create clusterIP collision.
const HEAL_MAX_ATTEMPTS: u32 = 5;

/// A parsed IPv4 Service CIDR: network base (host-order `u32`, host bits
/// masked to 0) + prefix length (mirrors the controllers' node-CIDR parse).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServiceCidr {
    /// Network address as a host-order `u32` (e.g. `10.43.0.0`).
    base: u32,
    /// Prefix length in bits (`16` for `10.43.0.0/16`).
    prefix: u8,
}

impl Default for ServiceCidr {
    fn default() -> Self {
        // 10.43.0.0/16 — the k3s default service CIDR.
        ServiceCidr {
            base: (10 << 24) | (43 << 16),
            prefix: 16,
        }
    }
}

impl ServiceCidr {
    /// Parse `a.b.c.d/p` into a masked [`ServiceCidr`] (host bits dropped).
    pub fn parse(s: &str) -> Option<ServiceCidr> {
        let (ip, prefix) = s.split_once('/')?;
        let base = parse_ipv4(ip)?;
        if prefix.is_empty() || prefix.bytes().any(|b| !b.is_ascii_digit()) {
            return None;
        }
        let prefix: u8 = prefix.parse().ok()?;
        if prefix > 32 {
            return None;
        }
        Some(ServiceCidr {
            base: base & net_mask(prefix),
            prefix,
        })
    }

    /// True when `ip` falls inside the CIDR.
    pub fn contains(&self, ip: Ipv4Addr) -> bool {
        (u32_of(ip) & net_mask(self.prefix)) == self.base
    }

    /// Inclusive `(first, last)` allocatable host-order `u32` bounds in this
    /// CIDR. `/32` and `/31` carry no network/broadcast convention (RFC 3021);
    /// wider CIDRs exclude the all-zeros network and all-ones broadcast.
    pub(crate) fn alloc_bounds(&self) -> (u32, u32) {
        let host_bits = 32 - u32::from(self.prefix);
        if host_bits <= 1 {
            (self.base, self.base + host_bits)
        } else {
            let broadcast = self.base | host_mask(self.prefix);
            (self.base + 1, broadcast - 1)
        }
    }

    /// True when `ip` is an allocatable host address inside the CIDR (rejects
    /// network and broadcast addresses for `prefix < 31`).
    pub fn is_allocatable(&self, ip: Ipv4Addr) -> bool {
        if !self.contains(ip) {
            return false;
        }
        let n = u32_of(ip);
        let (lo, hi) = self.alloc_bounds();
        n >= lo && n <= hi
    }
}

impl fmt::Display for ServiceCidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", ipv4_string(self.base), self.prefix)
    }
}

/// Net mask for `prefix` (all-ones above the prefix; `/0` -> 0, `/32` -> MAX).
fn net_mask(prefix: u8) -> u32 {
    match prefix {
        0 => 0,
        32 => u32::MAX,
        p => u32::MAX << (32 - u32::from(p)),
    }
}

/// Host mask for `prefix` (the net mask's complement).
fn host_mask(prefix: u8) -> u32 {
    !net_mask(prefix)
}

/// Dotted-quad `a.b.c.d` -> host-order `u32` (digits-only octets 0-255).
fn parse_ipv4(s: &str) -> Option<u32> {
    let mut out: u32 = 0;
    let mut seen = 0;
    for part in s.split('.') {
        if part.is_empty() || part.len() > 3 || part.bytes().any(|b| !b.is_ascii_digit()) {
            return None;
        }
        let octet: u16 = part.parse().ok()?;
        if octet > 255 {
            return None;
        }
        out = (out << 8) | u32::from(octet);
        seen += 1;
    }
    (seen == 4).then_some(out)
}

/// Host-order `u32` -> dotted quad.
fn ipv4_string(ip: u32) -> String {
    format!(
        "{}.{}.{}.{}",
        ip >> 24,
        (ip >> 16) & 0xff,
        (ip >> 8) & 0xff,
        ip & 0xff
    )
}

/// `Ipv4Addr` -> host-order `u32`.
fn u32_of(ip: Ipv4Addr) -> u32 {
    u32::from_be_bytes(ip.octets())
}

/// Host-order `u32` -> `Ipv4Addr`.
pub(crate) fn ip_of(n: u32) -> Ipv4Addr {
    Ipv4Addr::from(n.to_be_bytes())
}

/// The parseable `spec.clusterIP` of one Service (`None` for "None",
/// absent, or garbage).
pub(crate) fn cluster_ip_of(v: &Value) -> Option<Ipv4Addr> {
    v.pointer("/spec/clusterIP")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<Ipv4Addr>().ok())
}

/// Every parseable `spec.clusterIP` already taken across `services`.
#[cfg(test)]
pub(crate) fn used_cluster_ips(services: &[Value]) -> BTreeSet<Ipv4Addr> {
    services.iter().filter_map(cluster_ip_of).collect()
}

/// Lowest free host IP in the CIDR, skipping the all-zeros and all-ones
/// host parts (`/32` and `/31` have no such convention — every address in
/// the block is allocatable, RFC 3021 parity).
fn alloc_free(
    used: &BTreeSet<Ipv4Addr>,
    cidr: &ServiceCidr,
) -> Result<Ipv4Addr, crate::service::ServiceError> {
    let host_bits = 32 - u32::from(cidr.prefix);
    // /32 and /31 carry no network/broadcast convention (RFC 3021): every
    // address in the block is allocatable; wider prefixes skip the
    // all-zeros and all-ones host parts.
    let found = if host_bits <= 1 {
        (cidr.base..=cidr.base + host_bits)
            .map(ip_of)
            .find(|ip| !used.contains(ip))
    } else {
        let broadcast = cidr.base | host_mask(cidr.prefix);
        ((cidr.base + 1)..broadcast)
            .map(ip_of)
            .find(|ip| !used.contains(ip))
    };
    found.ok_or_else(|| {
        crate::service::ServiceError::Invalid(format!("service CIDR {cidr} exhausted"))
    })
}

/// True when a Service body requires ClusterIP validation or allocation
/// (false for `ExternalName`, portless Services, and headless `clusterIP: "None"`).
pub(crate) fn needs_cluster_ip(body: &Value) -> bool {
    if body.pointer("/spec/type").and_then(Value::as_str) == Some("ExternalName") {
        return false;
    }
    let has_ports = body
        .pointer("/spec/ports")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    if !has_ports {
        return false;
    }
    body.pointer("/spec/clusterIP")
        .filter(|v| !v.is_null())
        .and_then(Value::as_str)
        != Some("None")
}

/// Default/validate `spec.clusterIP` IN PLACE:
///  - `ExternalName` type or absent ports: skip (untouched);
///  - `clusterIP: "None"`: headless, untouched (no allocation);
///  - absent: allocate the lowest free host IP and write it in;
///  - explicit: must parse as IPv4, sit inside `cidr`, and be free.
pub(crate) fn default_cluster_ip(
    body: &mut Value,
    used: &mut BTreeSet<Ipv4Addr>,
    cidr: &ServiceCidr,
) -> Result<(), crate::service::ServiceError> {
    use crate::service::ServiceError;
    let ty = body.pointer("/spec/type").and_then(Value::as_str);
    if ty == Some("ExternalName") {
        return Ok(()); // no VIP: the Service forwards by externalName
    }
    let has_ports = body
        .pointer("/spec/ports")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    if !has_ports {
        return Ok(()); // portless: nothing to forward, no allocation
    }
    let explicit = body
        .pointer("/spec/clusterIP")
        .filter(|v| !v.is_null())
        .and_then(Value::as_str)
        .map(str::to_string);
    let ip = match explicit.as_deref() {
        Some("None") => return Ok(()), // headless: leave verbatim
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
            if used.contains(&ip) {
                return Err(ServiceError::Invalid(format!(
                    "clusterIP {ip} is already allocated"
                )));
            }
            ip
        }
        None => alloc_free(used, cidr)?,
    };
    used.insert(ip);
    if explicit.is_none() {
        if let Some(spec) = body.get_mut("spec").and_then(Value::as_object_mut) {
            spec.insert("clusterIP".into(), json!(ip.to_string()));
        }
    }
    Ok(())
}

/// Create-time Service preparation: short-circuits when no ClusterIP is
/// needed, otherwise LIST services (fail-closed on storage error) and default.
#[cfg(test)]
pub(crate) async fn prepare(
    store: &Arc<dyn StorageBackend>,
    body: &mut Value,
    cidr: &ServiceCidr,
) -> Result<(), crate::service::ServiceError> {
    if !needs_cluster_ip(body) {
        return Ok(());
    }
    let (existing, _) = store
        .list_shared_with_revision(&KeyPrefix::new("", "services", None))
        .await
        .map_err(|e| crate::service::ServiceError::Storage(e.to_string()))?;
    let mut used = BTreeSet::new();
    for e in &existing {
        if let Some(ip) = cluster_ip_of(&e.value) {
            used.insert(ip);
        }
    }
    default_cluster_ip(body, &mut used, cidr)
}

/// Post-create collision heal: if a DIFFERENT Service holds our clusterIP
/// (lost LIST/CREATE race), CAS-update us onto the lowest free IP (bounded
/// retry). Headless/None, absent, ExternalName, and malformed values pass
/// through; never fails the request — worst case the object keeps its IP.
pub(crate) async fn heal_clusterip_collision(
    store: &Arc<dyn StorageBackend>,
    key: &Key,
    mut entry: StoredEntry,
    cidr: &ServiceCidr,
) -> StoredEntry {
    for _ in 0..HEAL_MAX_ATTEMPTS {
        let Some(ours) = cluster_ip_of(&entry.value) else {
            return entry; // absent / headless "None" / malformed: pass through
        };
        let ty = entry.value.pointer("/spec/type").and_then(Value::as_str);
        if ty == Some("ExternalName") {
            return entry;
        }
        let Ok((listing, _)) = store
            .list_shared_with_revision(&KeyPrefix::new("", "services", None))
            .await
        else {
            return entry; // give up gracefully
        };
        let foreign: BTreeSet<Ipv4Addr> = listing
            .iter()
            .filter(|e| e.key != key.as_path())
            .filter_map(|e| cluster_ip_of(&e.value))
            .collect();
        if !foreign.contains(&ours) {
            return entry; // no collision
        }
        let Ok(next_ip) = alloc_free(&foreign, cidr) else {
            return entry; // cannot heal (CIDR exhausted): keep as-is
        };
        let mut next = entry.value.clone();
        if let Some(spec) = next.get_mut("spec").and_then(Value::as_object_mut) {
            spec.insert("clusterIP".into(), json!(next_ip.to_string()));
        }
        match store.update(key, next, Some(entry.mod_revision)).await {
            Ok(updated) => return updated,
            Err(StorageError::Conflict { .. }) => {
                entry = match store.get(key).await {
                    Ok(Some(e)) => e, // someone else moved us: re-check
                    _ => return entry,
                };
            }
            Err(_) => return entry, // give up gracefully
        }
    }
    entry
}

// ---------------------------------------------------------------------------
// S52-D0: write-path admission (immutable-or-validate)
// ---------------------------------------------------------------------------

/// Raw `spec.clusterIP` string (absent / null / empty -> `None`). Unlike
/// [`cluster_ip_of`] the headless `"None"` counts as SET: it participates
/// in the immutability comparison verbatim.
fn cluster_ip_raw(v: &Value) -> Option<String> {
    v.pointer("/spec/clusterIP")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// S52-D0 (T4.3 Scope C follow-up, **Q44**): Service write-path admission
/// with k8s immutable-or-validate semantics, run on the FINAL mutated
/// object BEFORE it is written (create precedent: `collection::do_create`).
///
/// Per field (`spec.clusterIP`, `spec.ports[].nodePort`), `old` = the
/// STORED object (`None` on the create-via-apply path):
///  - old SET + the final object changes or drops it -> `Invalid` (422),
///    `may not change once set`;
///  - old SET + unchanged -> allow (the value is already self-owned);
///  - old UNSET -> the exact create-path judgment runs in place:
///    [`crate::service::default_service`] / [`default_cluster_ip`]
///    (validate-or-allocate, cross-Service conflicts included — two
///    different Services can never hold one VIP or one `(protocol,
///    nodePort)` pair).
///
/// This is apiserver-side by design: the judgment needs the store, which
/// `api::validate::admit` (pure, no store/cidr access) cannot reach.
pub(crate) async fn validate_on_write(
    store: &Arc<dyn StorageBackend>,
    key: &Key,
    old: Option<&Value>,
    new: &mut Value,
    cidr: &ServiceCidr,
) -> Result<(), crate::service::ServiceError> {
    use crate::service::ServiceError;
    // Other Services only: a value this object already holds is not a
    // conflict against itself (the create path lists the whole collection
    // precisely because the object does not exist yet).
    // Pure in-memory checks first so updating an existing ClusterIP Service
    // (or ExternalName/headless) avoids unnecessary storage scans.
    if let Some(old) = old {
        crate::service::retain_node_ports(old, new)?;
    }
    let needs_np = crate::service::default_type_and_needs_nodeports(new);
    let stored_ip = old.and_then(cluster_ip_raw);
    if let Some(stored) = &stored_ip {
        let requested = cluster_ip_raw(new);
        if requested.as_deref() != Some(stored.as_str()) {
            if let Some(req) = requested {
                return Err(ServiceError::Invalid(format!(
                    "clusterIP may not change once set (stored {stored:?}, requested {req:?})"
                )));
            }
            if let Some(spec) = new.pointer_mut("/spec").and_then(Value::as_object_mut) {
                spec.insert("clusterIP".to_string(), Value::String(stored.clone()));
            }
        }
    }
    let needs_ip = stored_ip.is_none() && needs_cluster_ip(new);
    if !needs_np && !needs_ip {
        return Ok(());
    }

    let (listing, _) = store
        .list_shared_with_revision(&KeyPrefix::new("", "services", None))
        .await
        .map_err(|e| ServiceError::Storage(e.to_string()))?;
    let others_iter = || listing.iter().filter(|e| e.key != key.as_path());
    if needs_np {
        let mut used_ports: BTreeSet<(String, u16)> = others_iter()
            .flat_map(|e| crate::service::node_ports_of(&e.value))
            .collect();
        crate::service::default_service(new, &mut used_ports)?;
    }
    if needs_ip {
        let mut used_ips: BTreeSet<Ipv4Addr> = others_iter()
            .filter_map(|e| cluster_ip_of(&e.value))
            .collect();
        default_cluster_ip(new, &mut used_ips, cidr)?;
    }
    Ok(())
}
