//! Server-Side Apply (SSA) field-manager logic — TODO **T1.2c**.
//!
//! Pure-functional SSA algorithm with no HTTP dependency. Implements the core
//! k8s server-side apply semantics: field ownership tracking via
//! `metadata.managedFields[]`, conflict detection, and force override.
//!
//! **Scope A**: object fields + keyed-list ownership by merge key
//! (e.g. `containers` by `name`). Atomic lists are owned as a unit. Full
//! fieldsV1 edge cases (`i:`/`v:` indexes, atom replacement) are deferred.
//!
//! Field ownership is an apiserver-layer concern — `managedFields` lives
//! inside `value.metadata.managedFields[]` (no storage-layer changes).
//!
//! **Subresource identity**: an entry is keyed by the upstream
//! `(manager, operation, subresource)` triple. A subresource apply (the
//! `status` routes pass [`ApplyOptions::subresource`]) owns, conflicts and
//! prunes ONLY against the entries of that subresource, so the same field
//! manager keeps independent main-resource and status ownership
//! (`subresource` is an optional wire field, absent = main resource).
//!
//! Recorded narrowing (Q59): a MAIN-resource apply whose body itself
//! carries `.status` still claims `f:status` on its main entry (upstream
//! strips status from a main apply on a status-subresource resource); the
//! subresource routes never claim main-resource fields.

mod field_set;

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::patch::{strategic_merge, PatchStrategy};
use field_set::{build_tree_from_paths, flatten_field_tree, format_path, remove_path, FieldPath};

// ---------------------------------------------------------------------------
// Wire model (matches k8s `metadata.managedFields[]`)
// ---------------------------------------------------------------------------

/// One entry in `metadata.managedFields[]`.
///
/// An entry is identified by the upstream `(manager, operation, subresource)`
/// triple: the SAME field manager owns disjoint field sets on the main
/// resource and on each subresource (e.g. `status`), so a `nodes/status`
/// apply records a second entry for the manager instead of replacing -- or
/// later pruning -- its main-resource ownership (the data-loss sequence
/// main -> status -> main is the regression this closes).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ManagedFieldEntry {
    pub manager: String,
    pub operation: Operation,
    #[serde(rename = "apiVersion")]
    pub api_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
    #[serde(rename = "fieldsType")]
    pub fields_type: String,
    #[serde(rename = "fieldsV1")]
    pub fields_v1: Value,
    /// Subresource whose fields this entry owns (upstream wire field);
    /// `None` -- omitted on the wire -- is the main resource.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subresource: Option<String>,
}

/// The operation that set the fields.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum Operation {
    Apply,
    Update,
}

/// A fieldsV1 ownership tree wrapper.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FieldTree(pub Value);

// ---------------------------------------------------------------------------
// Options / result
// ---------------------------------------------------------------------------

/// Options passed to [`apply_object`].
#[derive(Debug, Clone)]
pub struct ApplyOptions {
    pub field_manager: String,
    pub force: bool,
    pub api_version: String,
    pub time: Option<String>,
    /// The subresource being applied to (`Some("status")` on a
    /// `nodes/status` / `pods/status` apply); `None` = the main resource.
    /// Together with the manager and `Operation::Apply` it selects the
    /// managed-fields entry that owns, conflicts and prunes -- entries of
    /// another subresource are never consulted nor rewritten.
    pub subresource: Option<String>,
}

impl Default for ApplyOptions {
    fn default() -> Self {
        Self {
            field_manager: "init-pro".to_string(),
            force: false,
            api_version: "v1".to_string(),
            time: None,
            subresource: None,
        }
    }
}

/// A detected ownership conflict.
#[derive(Debug, Clone, PartialEq)]
pub struct Conflict {
    pub path: String,
    pub manager: String,
}

/// The outcome of [`apply_object`].
#[derive(Debug, Clone)]
pub struct ApplyResult {
    pub value: Value,
    pub managed_fields: Vec<ManagedFieldEntry>,
    pub conflicts: Vec<Conflict>,
    pub created: bool,
}

// ---------------------------------------------------------------------------
// managedFields read/write on a Value
// ---------------------------------------------------------------------------

/// Read `metadata.managedFields` from a JSON object.
pub fn get_managed_fields(value: &Value) -> Vec<ManagedFieldEntry> {
    value
        .get("metadata")
        .and_then(|m| m.get("managedFields"))
        .and_then(|mf| mf.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|e| serde_json::from_value(e.clone()).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Write `metadata.managedFields` on a JSON object (in place).
pub fn set_managed_fields(value: &mut Value, fields: Vec<ManagedFieldEntry>) {
    let arr: Vec<Value> = fields
        .iter()
        .filter_map(|f| serde_json::to_value(f).ok())
        .collect();
    // Ensure metadata exists (the object may not have it yet).
    if value.get("metadata").is_none() {
        if let Some(obj) = value.as_object_mut() {
            obj.insert(
                "metadata".to_string(),
                Value::Object(serde_json::Map::new()),
            );
        }
    }
    if let Some(m) = value.get_mut("metadata").and_then(|m| m.as_object_mut()) {
        m.insert("managedFields".to_string(), Value::Array(arr));
    }
}

fn strip_managed_fields(value: &mut Value) {
    if let Some(meta) = value.get_mut("metadata").and_then(|m| m.as_object_mut()) {
        meta.remove("managedFields");
    }
}

// ---------------------------------------------------------------------------
// Re-exports from field_set
// ---------------------------------------------------------------------------

pub use field_set::extract_field_tree;

// ---------------------------------------------------------------------------
// Ownership + conflict logic
// ---------------------------------------------------------------------------

/// The subresource an apply targets, with the upstream "empty = main
/// resource" rule applied to [`ApplyOptions::subresource`].
fn target_subresource(opts: &ApplyOptions) -> Option<&str> {
    opts.subresource.as_deref().filter(|s| !s.is_empty())
}

/// The subresource a stored entry owns fields on (`None` = main resource);
/// an empty wire `subresource` is normalized to the main resource, exactly
/// like upstream's zero value.
fn entry_subresource(entry: &ManagedFieldEntry) -> Option<&str> {
    entry.subresource.as_deref().filter(|s| !s.is_empty())
}

/// `true` when `entry` is the `Apply` entry of `(manager, subresource)` --
/// the identity upstream keys managed fields by.
fn is_apply_identity(entry: &ManagedFieldEntry, manager: &str, subresource: Option<&str>) -> bool {
    entry.operation == Operation::Apply
        && entry.manager == manager
        && entry_subresource(entry) == subresource
}

/// Apply ownership of the applied subresource only: a `status` apply
/// conflicts with (and is confined to) the `status` entries, never with the
/// main-resource ones -- the field sets are disjoint by construction.
fn build_apply_ownership(
    entries: &[ManagedFieldEntry],
    subresource: Option<&str>,
) -> HashMap<FieldPath, String> {
    let mut map = HashMap::new();
    for e in entries {
        if e.operation != Operation::Apply || entry_subresource(e) != subresource {
            continue;
        }
        for p in flatten_field_tree(&e.fields_v1) {
            map.insert(p, e.manager.clone());
        }
    }
    map
}

fn detect_conflicts(
    desired_paths: &[FieldPath],
    ownership: &HashMap<FieldPath, String>,
    mgr: &str,
) -> Vec<Conflict> {
    desired_paths
        .iter()
        .filter_map(|p| {
            ownership.get(p).and_then(|owner| {
                (owner != mgr).then(|| Conflict {
                    path: format_path(p),
                    manager: owner.clone(),
                })
            })
        })
        .collect()
}

/// Paths the manager owns through its `Apply` entry on `subresource` --
/// the only paths a re-apply by that manager may prune.
fn manager_apply_paths(
    entries: &[ManagedFieldEntry],
    mgr: &str,
    subresource: Option<&str>,
) -> Vec<FieldPath> {
    entries
        .iter()
        .filter(|e| is_apply_identity(e, mgr, subresource))
        .flat_map(|e| flatten_field_tree(&e.fields_v1))
        .collect()
}

fn update_fields(
    mut entries: Vec<ManagedFieldEntry>,
    desired_paths: &[FieldPath],
    desired_tree: &Value,
    opts: &ApplyOptions,
) -> Vec<ManagedFieldEntry> {
    let subresource = target_subresource(opts);
    if opts.force {
        let ds: HashSet<&FieldPath> = desired_paths.iter().collect();
        for e in entries.iter_mut() {
            // Force transfers ownership only inside the applied
            // subresource; the main-resource entries are not this apply's.
            if e.operation != Operation::Apply
                || e.manager == opts.field_manager
                || entry_subresource(e) != subresource
            {
                continue;
            }
            let kept: Vec<_> = flatten_field_tree(&e.fields_v1)
                .into_iter()
                .filter(|p| !ds.contains(p))
                .collect();
            e.fields_v1 = build_tree_from_paths(&kept);
        }
    }
    let new_entry = ManagedFieldEntry {
        manager: opts.field_manager.clone(),
        operation: Operation::Apply,
        api_version: opts.api_version.clone(),
        time: opts.time.clone(),
        fields_type: "FieldsV1".to_string(),
        fields_v1: desired_tree.clone(),
        subresource: subresource.map(str::to_string),
    };
    // Replace exactly the `(manager, Apply, subresource)` entry; the same
    // manager's entry on another subresource is a different owner.
    if let Some(i) = entries
        .iter()
        .position(|e| is_apply_identity(e, &opts.field_manager, subresource))
    {
        entries[i] = new_entry;
    } else {
        entries.push(new_entry);
    }
    entries.retain(|e| {
        !e.fields_v1
            .as_object()
            .map(|o| o.is_empty())
            .unwrap_or(true)
    });
    entries
}

// ---------------------------------------------------------------------------
// Core entry point
// ---------------------------------------------------------------------------

/// Apply `desired` to `live` using server-side apply semantics.
///
/// Returns the merged value, updated managed fields, and any conflicts.
/// When `opts.force` is `true`, conflicts are resolved by transferring
/// ownership instead of returning them. Ownership, conflicts and pruning
/// are scoped to [`ApplyOptions::subresource`] (the identity triple).
pub fn apply_object(
    live: Option<&Value>,
    desired: &Value,
    opts: &ApplyOptions,
    strategy: &PatchStrategy,
) -> ApplyResult {
    let desired_tree = extract_field_tree(desired, strategy);
    let desired_paths = flatten_field_tree(&desired_tree);

    // ---- Create path (no live object) ----
    if live.is_none() {
        let mut value = desired.clone();
        strip_managed_fields(&mut value);
        let entry = ManagedFieldEntry {
            manager: opts.field_manager.clone(),
            operation: Operation::Apply,
            api_version: opts.api_version.clone(),
            time: opts.time.clone(),
            fields_type: "FieldsV1".to_string(),
            fields_v1: desired_tree,
            subresource: target_subresource(opts).map(str::to_string),
        };
        return ApplyResult {
            value,
            managed_fields: vec![entry],
            conflicts: Vec::new(),
            created: true,
        };
    }

    let live_val = live.unwrap();
    let existing = get_managed_fields(live_val);
    let subresource = target_subresource(opts);

    // ---- Conflict detection (same subresource only) ----
    let apply_ownership = build_apply_ownership(&existing, subresource);
    let conflicts = detect_conflicts(&desired_paths, &apply_ownership, &opts.field_manager);

    if !conflicts.is_empty() && !opts.force {
        return ApplyResult {
            value: live_val.clone(),
            managed_fields: existing,
            conflicts,
            created: false,
        };
    }

    // ---- Merge + prune (the manager's own paths on this subresource) ----
    let mut merged = live_val.clone();
    strip_managed_fields(&mut merged);

    let old_paths = manager_apply_paths(&existing, &opts.field_manager, subresource);
    let ds: HashSet<&FieldPath> = desired_paths.iter().collect();
    for old in &old_paths {
        if !ds.contains(old) {
            remove_path(&mut merged, old);
        }
    }

    let _ = strategic_merge(&mut merged, desired, strategy);
    strip_managed_fields(&mut merged);

    let updated = update_fields(existing, &desired_paths, &desired_tree, opts);

    ApplyResult {
        value: merged,
        managed_fields: updated,
        conflicts: Vec::new(),
        created: false,
    }
}
