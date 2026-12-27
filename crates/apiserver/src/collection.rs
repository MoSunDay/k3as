//! REST collection handlers: create / list / watch (TODO **T1.2b**).
//!
//! Routes (core group `""` + grouped):
//!  - `POST /<collection>`         -> create
//!  - `GET  /<collection>`         -> list (`?limit=&continue=`)
//!  - `GET  /<collection>?watch=1` -> chunked `application/json` watch stream
//!
//! Scope rules (upstream parity): a namespaced-path targets only namespaced
//! resources; the cluster-path collection lists across all namespaces for
//! namespaced resources AND serves cluster-scoped resources.

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use storage::StoredEntry;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::error::{storage_error, ApiError};
use crate::pod_workspace;
use crate::service;
use crate::service_ip;
use crate::state::{
    check_type_meta, cluster_key, collection_prefix, namespaced_key, normalize_metadata_shape,
    reconcile_namespace, require_final_identity, resolve, set_namespace, set_resource_version,
    set_type_meta, strip_resource_version, AppState, Loc, Resolved,
};

/// Query parameters of the POST create routes (`?fieldManager=&dryRun=`).
/// `dryRun` must be captured so it can never be silently ignored: a
/// `?dryRun=All` create answers `400 Unsupported` with ZERO writes (Q59
/// supported subset -- no dry-run projection on this route, see
/// `crate::dry_run`). Reuses the apply query type every other write route
/// already parses.
type WriteQuery = crate::apply::ApplyQuery;

/// Reject `?dryRun=` on a route without dry-run projection (zero writes).
fn reject_dry_run(q: &WriteQuery) -> Option<axum::response::Response> {
    crate::dry_run::reject(q.dry_run.values())
}

/// `GET /<collection>?watch=1&resourceVersion=&limit=&continue=`.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ListParams {
    /// `watch=1` (or `true`) selects the watch stream over the list snapshot.
    #[serde(default)]
    pub watch: Option<String>,
    /// Page size (0/absent = return all).
    #[serde(default)]
    pub limit: Option<i64>,
    /// Opaque cursor returned by a previous page (the next storage key).
    #[serde(default, rename = "continue")]
    pub continue_token: Option<String>,
    /// Watch start point (Q10 wire name `resourceVersion`): absent = live
    /// only, `0` = replay retained history, `N` = events after N.
    #[serde(default, rename = "resourceVersion")]
    pub resource_version: Option<String>,
    /// Watch stream lifetime (Q10 wire name `timeoutSeconds`): the server
    /// closes the stream after N seconds so clients re-watch (client-go and
    /// kubectl always send it); absent = live until the client disconnects.
    #[serde(default, rename = "timeoutSeconds")]
    pub timeout_seconds: Option<u64>,
    /// Kubernetes label selector (`?labelSelector=app=web,tier in (fe,be)`).
    #[serde(default, rename = "labelSelector")]
    pub label_selector: Option<String>,
    /// Kubernetes field selector (`?fieldSelector=spec.nodeName=n1,status.phase=Running`).
    #[serde(default, rename = "fieldSelector")]
    pub field_selector: Option<String>,
}

/// Upper bound on a client-asked watch lifetime (a typo must not pin a
/// stream for days; Kubernetes clamps the same way via --request-timeout).
const MAX_WATCH_SECONDS: u64 = 3600;

impl ListParams {
    fn is_watch(&self) -> bool {
        matches!(
            self.watch.as_deref(),
            Some("1") | Some("true") | Some("True")
        )
    }
}

// ---------------------------------------------------------------------------
// Shared logic
// ---------------------------------------------------------------------------

pub(crate) async fn do_create(st: &AppState, loc: &Loc, mut body: Value) -> Response {
    let res = match resolve(&st.registry, &loc.group, &loc.version, &loc.resource) {
        Some(r) => r,
        None => return ApiError::NotFoundResource.into_response(),
    };
    // Create requires an exact scope/path match: a namespaced resource must be
    // created via the namespaced path; a cluster resource via the cluster path.
    if res.scope.is_namespaced() != loc.namespace.is_some() {
        return ApiError::NotFoundResource.into_response();
    }
    // A POST body must be a JSON object (a scalar/array body used to fall
    // through stamping / admission as a no-op -- the PUT-side check).
    if !body.is_object() {
        return ApiError::BadRequest("the request body must be a JSON object".into())
            .into_response();
    }
    // Same request-identity / metadata guards as PUT / PATCH / apply
    // (review P2): a foreign `kind` / `apiVersion` is a `400` (never
    // silently retyped by `set_type_meta` below), a non-object `metadata`
    // is a `400` (`null` is the zero value, removed) and a non-string
    // `metadata.name` is a `400` -- all before any read or write.
    if let Err(message) = check_type_meta(&body, &res.api_version, &res.kind) {
        return ApiError::BadRequest(message).into_response();
    }
    if let Err(message) = normalize_metadata_shape(&mut body) {
        return ApiError::BadRequest(message).into_response();
    }
    if let Some(name) = body.pointer("/metadata/name") {
        if !name.is_null() && !name.is_string() {
            return ApiError::BadRequest(format!(
                "metadata.name: Invalid value: {name}: must be a string"
            ))
            .into_response();
        }
    }
    // An absent / `null` / EMPTY name is "no name" (a generateName suffix,
    // or the 422 "a name is required"): an empty name used to reach the
    // storage key validation and leak a `400 invalid storage key`.
    let body_name = super::state::object_name(&body).filter(|n| !n.is_empty());
    let name = match body_name.clone() {
        Some(n) => n,
        None => {
            // Upstream apiserver parity: POST with only metadata.generateName
            // gets a random 5-char suffix (k8s utilrand alphabet) and the
            // generated name is persisted into the stored object (T7.3 A).
            match super::state::object_generate_name(&body) {
                Some(prefix) => format!("{prefix}{}", random_suffix()),
                None => {
                    return ApiError::Invalid {
                        kind: res.kind.clone(),
                        message: "a name is required (metadata.name)".into(),
                    }
                    .into_response();
                }
            }
        }
    };
    if body_name.is_none() {
        super::state::set_object_name(&mut body, &name);
    }
    // A namespaced path owns the namespace (upstream resets it from the
    // request): an absent / empty body namespace is defaulted from the URI
    // and a different one is a `400` -- the PUT / patch convention.
    if let Some(ns) = &loc.namespace {
        if let Err(message) = reconcile_namespace(&mut body, ns) {
            return ApiError::BadRequest(message).into_response();
        }
    }
    let namespace = loc
        .namespace
        .clone()
        .or_else(|| super::state::object_namespace(&body))
        .unwrap_or_default();
    let key = if res.scope.is_namespaced() {
        namespaced_key(&loc.group, &loc.resource, &namespace, &name)
    } else {
        cluster_key(&loc.group, &loc.resource, &name)
    };
    set_type_meta(&mut body, &res.api_version, &res.kind);
    if res.scope.is_namespaced() {
        set_namespace(&mut body, &namespace);
    }
    // T4.2 Scope C: upstream assigns metadata.uid on every create.
    super::state::ensure_object_uid(&mut body);
    // Second-round review (P1): a create may not carry a deletion stamp --
    // the field is server-owned (`deletionTimestamp: null` is the JSON zero
    // value and is dropped) -- nor a malformed `metadata.finalizers` value
    // (which `has_finalizers` would otherwise read as "no finalizers").
    if !matches!(
        crate::deletion::stamp_of(&body),
        crate::deletion::Stamp::Unstamped
    ) {
        return ApiError::BadRequest(
            "metadata.deletionTimestamp: Invalid value: the field is server-managed and may \
             not be set on create"
                .into(),
        )
        .into_response();
    }
    crate::deletion::normalize_null_timestamp(&mut body);
    if let Err(violation) = crate::deletion::guard_finalizers(None, &body) {
        return crate::deletion::finalizer_violation(violation, &res.kind, &name).into_response();
    }
    // The Orphan propagation marker is server-owned (Q20): a create may not
    // pre-seed it (a later soft delete + finalizer completion would emit an
    // Orphan-marked DELETE event the caller never requested).
    if let Err(message) = crate::item_orphan::guard_orphan_marker(None, &mut body) {
        return ApiError::BadRequest(message).into_response();
    }
    // Phase 3 admission (T4.15/T7.2, Q60/Q61): Pod specs and apps/v1 Pod
    // templates are validated by the pure seam in `api::validate` — an
    // invalid EXPLICIT imagePullPolicy, a fractional/negative whole-GPU
    // quantity, or a host-direct Deployment on RollingUpdate is a 422
    // Invalid here, never a silent default. Same contract on apply/replace.
    if let Err(message) = api::validate::admit(&loc.group, &res.kind, &body) {
        return ApiError::Invalid {
            kind: res.kind.clone(),
            message,
        }
        .into_response();
    }
    // Upstream apiserver parity (T3.1b, Q20): every Namespace is created with
    // the `kubernetes` finalizer so deletion is gated on the namespace
    // controller draining all namespaced content first (the SAME
    // membership-based injection re-runs on PUT / PATCH / SSA).
    if res.kind == "Namespace" {
        ensure_namespace_finalizer(&mut body);
    }
    if res.kind == "Secret" {
        if let Err(message) = crate::secret::normalize_secret(&mut body) {
            return ApiError::Invalid {
                kind: res.kind.clone(),
                message,
            }
            .into_response();
        }
    }
    // Sprint 18 / S3 + Q44 + Round-5 (B43/B44): unified version-fenced O(1)
    // Service defaulting & ClusterIP/NodePort allocation (fail-closed on
    // storage errors; network/broadcast rejected for prefix < 31).
    let svc_fence = if res.kind == "Service" {
        match st
            .service_alloc
            .prepare_create(&st.store, &mut body, &st.service_cidr)
            .await
        {
            Ok(fence) => Some(fence),
            Err(err) => return service::error_response(err, &res.kind),
        }
    } else {
        None
    };
    // T7.5 (Q43): per-Pod anyhome defaulting — init-pro.io/anyhome(-mounts)
    // become injected nfs volumes + mounts at create time; None = the anyhome
    // plane is off (--disable-anyhome): annotations inert, bytes untouched.
    if res.kind == "Pod" {
        if let Err(message) = pod_workspace::prepare(st.workspace_nfs.as_deref(), &mut body) {
            return ApiError::Invalid {
                kind: res.kind.clone(),
                message,
            }
            .into_response();
        }
    }
    // Final pre-write identity fence (the apply / PUT fence, third-round
    // review): the object about to be persisted MUST carry the resolved
    // name and the server-assigned uid. `422`, zero writes.
    if let Err(message) = require_final_identity(&body, &name) {
        return ApiError::Invalid {
            kind: res.kind.clone(),
            message,
        }
        .into_response();
    }
    // The RV is wire-only (Q10): a create body must not persist a client
    // `metadata.resourceVersion` into the raw blob.
    strip_resource_version(&mut body);
    let pre_create_revs = if svc_fence.is_some() {
        let global_before = st.store.current_revision().await.ok();
        let svc_rev_check = st.store.group_revision("services").await.ok();
        Some((global_before, svc_rev_check))
    } else {
        None
    };
    match st.store.create(&key, body).await {
        Ok(entry) => {
            let entry = if let Some(fence) = svc_fence {
                let uncontended = matches!(
                    (fence.snapshot_rev, pre_create_revs),
                    (Some(snap_rev), Some((Some(gb), Some(sc))))
                        if sc == snap_rev && entry.mod_revision == gb + 1
                );
                if uncontended {
                    if let Some(snap_rev) = fence.snapshot_rev {
                        st.service_alloc.record_created(
                            snap_rev,
                            entry.mod_revision,
                            st.service_cidr,
                            fence.allocated_ip,
                            &fence.allocated_nodeports,
                        );
                    }
                    entry
                } else {
                    let entry = service::heal_nodeport_collision(&st.store, &key, entry).await;
                    // T4.3 Scope C (Q44): same CAS self-heal for a clusterIP
                    // double-allocation lost to a LIST/CREATE race.
                    service_ip::heal_clusterip_collision(&st.store, &key, entry, &st.service_cidr)
                        .await
                }
            } else {
                entry
            };
            let mut out = entry.value;
            set_resource_version(&mut out, entry.mod_revision);
            (StatusCode::CREATED, Json(out)).into_response()
        }
        Err(e) => storage_error(e, &res.kind, &name).into_response(),
    }
}

/// Random 5-char suffix over the upstream utilrand alphabet (consonants +
/// unambiguous digits) for `metadata.generateName` creates.
fn random_suffix() -> String {
    const ALPHABET: &[u8] = b"bcdfghjklmnpqrstvwxz2456789";
    let mut bytes = [0u8; 5];
    getrandom::fill(&mut bytes).expect("system randomness unavailable");
    bytes
        .iter()
        .map(|b| ALPHABET[(*b as usize) % ALPHABET.len()] as char)
        .collect()
}

pub(crate) async fn do_list(st: &AppState, loc: &Loc, params: &ListParams) -> Response {
    let res = match resolve(&st.registry, &loc.group, &loc.version, &loc.resource) {
        Some(r) => r,
        None => return ApiError::NotFoundResource.into_response(),
    };
    // The namespaced path only applies to namespaced resources.
    if loc.namespace.is_some() && !res.scope.is_namespaced() {
        return ApiError::NotFoundResource.into_response();
    }
    if let Some(limit) = params.limit {
        if limit < 0 {
            return ApiError::BadRequest(format!(
                "invalid limit {limit}: must be a non-negative integer"
            ))
            .into_response();
        }
    }
    let filter = match crate::selector::ObjectFilter::parse(
        params.label_selector.as_deref(),
        params.field_selector.as_deref(),
    ) {
        Ok(f) => f,
        Err(msg) => return ApiError::BadRequest(msg).into_response(),
    };
    let prefix = collection_prefix(&loc.group, &loc.resource, loc.namespace.as_deref());
    if params.is_watch() {
        return do_watch(st, &res, &prefix, params, Arc::new(filter)).await;
    }
    let (snapshot, rev) = match st
        .collection_index
        .snapshot(st.store.as_ref(), &prefix)
        .await
    {
        Ok(pair) => pair,
        Err(e) => return storage_error(e, &res.kind, "").into_response(),
    };
    let query_key = crate::collection_index::ListQueryKey {
        api_version: res.api_version.clone(),
        list_kind: res.list_kind.clone(),
        label_selector: params.label_selector.clone().unwrap_or_default(),
        field_selector: params.field_selector.clone().unwrap_or_default(),
        limit: params.limit.unwrap_or(0),
        continue_token: params.continue_token.clone().unwrap_or_default(),
    };
    let body = if let Some(cached) = snapshot.get_cached_reply(&query_key, rev) {
        cached
    } else {
        let filtered;
        let slice: &[Arc<StoredEntry>] = if filter.is_empty() {
            snapshot.entries()
        } else {
            filtered = snapshot.filter_entries(&filter);
            &filtered
        };
        let (page, continue_token) = paginate(slice, params);
        let rendered = st.wire_cache.render_list_body(
            &res.list_kind,
            &res.api_version,
            rev,
            &continue_token,
            page,
        );
        snapshot.put_cached_reply(query_key, rev, rendered.clone());
        rendered
    };
    match axum::response::Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
    {
        Ok(r) => r,
        Err(e) => ApiError::Internal(e.to_string()).into_response(),
    }
}

/// The SERVER-OWNED Namespace finalizer (upstream injects it on every
/// Namespace so deletion is gated on the namespace controller draining all
/// namespaced content first). Re-added by every write path that can persist
/// a Namespace -- POST here, PUT / PATCH in `item.rs`, SSA in `apply.rs`;
/// the namespace controller clears it through the storage seam once the
/// drain is complete, so a client omitting or removing it never
/// short-circuits the drain.
pub(crate) const NAMESPACE_FINALIZER: &str = "kubernetes";

/// Membership-based: append [`NAMESPACE_FINALIZER`] when the
/// `metadata.finalizers` list lacks it (absent / `null` / empty -> the
/// list becomes `[kubernetes]`; a client's own finalizers are kept in
/// order). Review fix: the old "non-empty list means done" test skipped
/// the injection for a Namespace created with `["example.com/hold"]`.
pub(crate) fn ensure_namespace_finalizer(body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    let meta = obj
        .entry("metadata")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    let Some(m) = meta.as_object_mut() else {
        return;
    };
    match m.get_mut("finalizers") {
        Some(Value::Array(list)) => {
            if !list.iter().any(|f| f.as_str() == Some(NAMESPACE_FINALIZER)) {
                list.push(Value::String(NAMESPACE_FINALIZER.to_string()));
            }
        }
        _ => {
            m.insert("finalizers".into(), json!([NAMESPACE_FINALIZER]));
        }
    }
}

#[cfg(test)]
fn sorted_by_key(mut entries: Vec<Arc<StoredEntry>>) -> Vec<Arc<StoredEntry>> {
    entries.sort_by(|a, b| a.key.cmp(&b.key));
    entries
}

/// Key-cursor pagination over a list sorted by storage key (`CollectionIndex`
/// guarantees ascending key order, so `continue` uses O(log N) binary search).
fn paginate<'a>(
    entries: &'a [Arc<StoredEntry>],
    params: &ListParams,
) -> (&'a [Arc<StoredEntry>], String) {
    let start = match &params.continue_token {
        Some(c) if !c.is_empty() => entries.partition_point(|e| e.key.as_str() < c.as_str()),
        _ => 0,
    };
    let limit = params.limit.unwrap_or(0);
    let end = if limit > 0 {
        (start + limit as usize).min(entries.len())
    } else {
        entries.len()
    };
    let cont = if end < entries.len() {
        entries[end].key.clone()
    } else {
        String::new()
    };
    (&entries[start..end], cont)
}

async fn do_watch(
    st: &AppState,
    res: &Resolved,
    prefix: &storage::KeyPrefix,
    params: &ListParams,
    filter: Arc<crate::selector::ObjectFilter>,
) -> Response {
    // Kubernetes watch semantics: `resourceVersion=N` = "Start at N" (events
    // AFTER N) and `0` = "start at any retained version". The storage trait
    // takes etcd's inclusive `start_revision`, hence the +1 / 0->1 mapping.
    let start_rev = match params.resource_version.as_deref() {
        None | Some("") => None,
        Some(s) => match s.parse::<u64>() {
            Ok(0) => Some(1),
            Ok(n) => Some(n + 1),
            Err(_) => {
                return ApiError::BadRequest(format!(
                    "invalid resourceVersion {s:?}: must be a non-negative integer"
                ))
                .into_response();
            }
        },
    };
    let watch = match st.store.watch(prefix, start_rev).await {
        Ok(w) => w,
        Err(e) => return storage_error(e, &res.kind, "").into_response(),
    };
    let api_version = res.api_version.clone();
    let kind = res.kind.clone();
    let wire_cache = Arc::clone(&st.wire_cache);
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(32);
    let budget = params
        .timeout_seconds
        .map(|s| std::time::Duration::from_secs(s.min(MAX_WATCH_SECONDS)));
    tokio::spawn(async move {
        let forward = async move {
            let mut w = watch;
            while let Some(ev) = w.recv().await {
                if !filter.is_empty() {
                    let matched = match &ev {
                        storage::WatchEvent::Put(e) => filter.matches_entry(e),
                        storage::WatchEvent::Delete { prev: Some(p), .. } => {
                            filter.matches_entry(p)
                        }
                        storage::WatchEvent::Delete { prev: None, .. } => false,
                    };
                    if !matched {
                        continue;
                    }
                }
                let Some(bytes) = wire_cache.render_watch_event(&ev, &api_version, &kind) else {
                    continue;
                };
                if tx.send(Ok(bytes)).await.is_err() {
                    break; // client disconnected
                }
            }
        };
        // Deadline reached: the stream ends with 200 and the client
        // re-watches from its last resourceVersion (standard reflector
        // behavior); `timeoutSeconds` found unimplemented by the batch F
        // soak (scripts/soak-e2e.sh) -- every watch used to pin a
        // connection until the peer closed it.
        match budget {
            Some(d) => {
                let _ = tokio::time::timeout(d, forward).await;
            }
            None => forward.await,
        }
        // Dropping the timed-out future drops `tx` -> the body ends (200).
    });
    let stream = ReceiverStream::new(rx);
    match axum::response::Response::builder()
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-cache, private")
        .body(Body::from_stream(stream))
    {
        Ok(r) => r,
        Err(e) => ApiError::Internal(e.to_string()).into_response(),
    }
}

// ---------------------------------------------------------------------------
// axum wrappers (core `""` group + grouped groups)
// ---------------------------------------------------------------------------

// --- core group: /api/v1/<resource> + /api/v1/namespaces/<ns>/<resource> ---

pub(crate) async fn core_create(
    State(st): State<AppState>,
    Path(resource): Path<String>,
    Query(q): Query<WriteQuery>,
    Json(body): Json<Value>,
) -> Response {
    if let Some(response) = reject_dry_run(&q) {
        return response;
    }
    do_create(&st, &Loc::new("", "v1", resource, None), body).await
}

pub(crate) async fn core_create_ns(
    State(st): State<AppState>,
    Path((ns, resource)): Path<(String, String)>,
    Query(q): Query<WriteQuery>,
    Json(body): Json<Value>,
) -> Response {
    if let Some(response) = reject_dry_run(&q) {
        return response;
    }
    do_create(&st, &Loc::new("", "v1", resource, Some(ns)), body).await
}

pub(crate) async fn core_list(
    State(st): State<AppState>,
    Path(resource): Path<String>,
    Query(q): Query<ListParams>,
) -> Response {
    do_list(&st, &Loc::new("", "v1", resource, None), &q).await
}

pub(crate) async fn core_list_ns(
    State(st): State<AppState>,
    Path((ns, resource)): Path<(String, String)>,
    Query(q): Query<ListParams>,
) -> Response {
    do_list(&st, &Loc::new("", "v1", resource, Some(ns)), &q).await
}

// --- grouped: /apis/<g>/<v>/<resource> + /namespaces/<ns>/<resource> ---

pub(crate) async fn grp_create(
    State(st): State<AppState>,
    Path((group, version, resource)): Path<(String, String, String)>,
    Query(q): Query<WriteQuery>,
    Json(body): Json<Value>,
) -> Response {
    if let Some(response) = reject_dry_run(&q) {
        return response;
    }
    do_create(&st, &Loc::new(&group, &version, resource, None), body).await
}

pub(crate) async fn grp_create_ns(
    State(st): State<AppState>,
    Path((group, version, ns, resource)): Path<(String, String, String, String)>,
    Query(q): Query<WriteQuery>,
    Json(body): Json<Value>,
) -> Response {
    if let Some(response) = reject_dry_run(&q) {
        return response;
    }
    do_create(&st, &Loc::new(&group, &version, resource, Some(ns)), body).await
}

pub(crate) async fn grp_list(
    State(st): State<AppState>,
    Path((group, version, resource)): Path<(String, String, String)>,
    Query(q): Query<ListParams>,
) -> Response {
    do_list(&st, &Loc::new(&group, &version, resource, None), &q).await
}

pub(crate) async fn grp_list_ns(
    State(st): State<AppState>,
    Path((group, version, ns, resource)): Path<(String, String, String, String)>,
    Query(q): Query<ListParams>,
) -> Response {
    do_list(&st, &Loc::new(&group, &version, resource, Some(ns)), &q).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const PREFIX: &str = "/registry/configmaps/default";

    fn entry(name: &str, rev: u64) -> Arc<StoredEntry> {
        Arc::new(StoredEntry {
            key: format!("{PREFIX}/{name}"),
            value: json!({"metadata": {"name": name}}),
            create_revision: rev,
            mod_revision: rev,
            version: 1,
        })
    }

    /// Last key segment (the object name) of every entry on a page.
    fn names(page: &[Arc<StoredEntry>]) -> Vec<String> {
        page.iter()
            .map(|e| e.key.rsplit('/').next().unwrap_or("").to_string())
            .collect()
    }

    fn params(limit: i64, cont: Option<String>) -> ListParams {
        ListParams {
            limit: Some(limit),
            continue_token: cont,
            ..Default::default()
        }
    }

    /// Walk every page of `entries` with `limit`; bails out after 8 pages so
    /// a non-advancing cursor fails the test instead of hanging it.
    fn walk(entries: &[Arc<StoredEntry>], limit: i64) -> Vec<Vec<String>> {
        let mut cursor = None;
        let mut pages = Vec::new();
        loop {
            let (page, cont) = paginate(entries, &params(limit, cursor));
            pages.push(names(page));
            assert!(pages.len() < 8, "cursor must terminate");
            if cont.is_empty() {
                return pages;
            }
            cursor = Some(cont);
        }
    }

    /// A1 regression: storage lists in `mod_revision` order while the
    /// `continue` cursor is a *key* cursor. RV order `[b, a, c]` with
    /// `limit=1` must page `[a]`, `[b]`, `[c]` and terminate with an empty
    /// `continue` (it used to re-serve `[b]` on every page).
    #[test]
    fn pagination_follows_key_order_not_revision_order() {
        let entries = sorted_by_key(vec![entry("b", 1), entry("a", 2), entry("c", 3)]);
        assert_eq!(walk(&entries, 1), vec![vec!["a"], vec!["b"], vec!["c"]]);
        assert_eq!(walk(&entries, 2), vec![vec!["a", "b"], vec!["c"]]);
        // No limit -> one page, no cursor (upstream `limit=0` semantics).
        let (page, cont) = paginate(&entries, &ListParams::default());
        assert_eq!(names(page), vec!["a", "b", "c"]);
        assert!(cont.is_empty(), "a full page carries no continue token");
    }

    /// A1: pins the bug the sort fixes -- an RV-ordered list re-serves the
    /// same entry because the key cursor never advances.
    #[test]
    fn revision_order_alone_cannot_drive_a_key_cursor() {
        let raw = vec![entry("b", 1), entry("a", 2), entry("c", 3)];
        let (p1, c1) = paginate(&raw, &params(1, None));
        assert_eq!(names(p1), vec!["b"]);
        assert_eq!(c1, format!("{PREFIX}/a"));
        let (p2, c2) = paginate(&raw, &params(1, Some(c1)));
        assert_eq!(names(p2), vec!["b"], "page 2 re-serves page 1");
        assert_eq!(c2, format!("{PREFIX}/a"), "and the cursor never moves");
    }

    #[tokio::test]
    async fn watch_rejects_malformed_resource_version() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;

        let store: Arc<dyn storage::StorageBackend> = Arc::new(storage::EmbeddedStorage::new());
        let app = crate::api_app(
            Arc::new(api::SchemaRegistry::with_core_v1()),
            store,
            "127.0.0.1:6443".into(),
        );
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/namespaces/default/configmaps?watch=1&resourceVersion=not-a-num")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
}
