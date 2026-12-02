//! uid-strict owner identity for the GC orphan-intent registry (T3.1b,
//! decision **Q20**). Split out of [`super::gc_orphan`] so the registry
//! module stays within the file-size budget; `OwnerIdentity` and
//! `identity_of` are re-exported from `gc_orphan`, so production consumers
//! keep the `gc_orphan::` path.

use serde_json::Value;

use crate::object::{controller_of, name, namespace};

/// Identity of a deleted owner. `uid` is empty when the stored object never
/// carried one (objects written before uid stamping, or a hand-written
/// record); matching then degrades to kind+namespace+name.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct OwnerIdentity {
    pub(crate) kind: String,
    pub(crate) namespace: String,
    pub(crate) name: String,
    pub(crate) uid: String,
}

/// Strict owner-identity test: kind+namespace+name must match, and the uids
/// must agree whenever BOTH sides carry one. Deliberately stricter than
/// `controllers::owned_by` (which lets a kind+name match override a uid
/// mismatch): a recreated owner's uid-bearing children must never be treated
/// as the deleted owner's. Pure (unit-tested).
pub(crate) fn owner_ref_matches(
    kind: &str,
    ns: &str,
    owner_name: &str,
    uid: &str,
    identity: &OwnerIdentity,
) -> bool {
    identity.kind == kind
        && identity.namespace == ns
        && identity.name == owner_name
        && (identity.uid.is_empty() || uid.is_empty() || identity.uid == uid)
}

/// Does `obj`'s controller ownerReference point at `identity`?
pub(crate) fn owned_by_identity(obj: &Value, identity: &OwnerIdentity) -> bool {
    let Some(owner) = controller_of(obj) else {
        return false;
    };
    let kind = owner.get("kind").and_then(Value::as_str).unwrap_or("");
    let owner_name = owner.get("name").and_then(Value::as_str).unwrap_or("");
    let uid = owner.get("uid").and_then(Value::as_str).unwrap_or("");
    let ns = namespace(obj).unwrap_or("default");
    owner_ref_matches(kind, ns, owner_name, uid, identity)
}

/// Build the identity of a deleted owner object; `None` when it carries no
/// kind/name (nothing to orphan).
pub(crate) fn identity_of(owner: &Value) -> Option<OwnerIdentity> {
    let kind = owner.get("kind").and_then(Value::as_str)?;
    let owner_name = name(owner)?;
    Some(OwnerIdentity {
        kind: kind.to_string(),
        namespace: namespace(owner).unwrap_or("default").to_string(),
        name: owner_name.to_string(),
        uid: owner
            .pointer("/metadata/uid")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    })
}
