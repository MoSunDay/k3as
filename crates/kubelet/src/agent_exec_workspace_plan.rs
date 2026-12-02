//! The PURE half of the Agent workspace stage, split out of
//! `agent_exec_workspace.rs` for the file-size budget: the host-dir /
//! export / mount-root path algebra, [`WorkspacePlan`] with its
//! re-validation ([`validate_plan`]) and the root-mount decision
//! ([`plan_root`]). Nothing here touches the filesystem; the executing
//! half lives in `stage` (+ `stage_fs`), the outcome classes in `verdict`.

use std::io;
use std::path::{Component, Path, PathBuf};

use common::workspace::{valid_export_path, valid_nfs_addr};
use sha2::{Digest, Sha256};

use crate::nfs_mount;

use super::verdict::{invalid_source, is_transient_io, StageError};

const WS_ROOT: &str = "agent-ws";
/// Production mount helper: the bare name, resolved through PATH.
const MOUNT_BIN: &str = "mount.nfs";
/// Prefix of the HASHED root names (addresses outside the legacy shape).
/// No legacy-shaped name can start with it (`nfs-` vs `nfsx-`), so the two
/// forms never alias each other.
const HASHED_ROOT_PREFIX: &str = "nfsx-";

/// A node-local workspace NAME (one path component): non-empty, no `/`, not
/// `.`/`..`, no control byte -- the same lexical guard the export paths get
/// (`common::workspace::valid_export_path`), so a `..` name can never join
/// the node-side root onto its parent (the data dir).
fn valid_workspace_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && name != "."
        && name != ".."
        && !name.chars().any(char::is_control)
}

/// True when `host` is EXACTLY one normal component below `root` -- the
/// only final host path the stage may bind/chmod/scaffold. `Path::starts_with`
/// and `Path::parent` treat `..` as an ordinary component (`<root>/..`
/// "starts with" `root`), so containment is proven component-wise here:
/// a `.`/`..` leaf is `CurDir`/`ParentDir`, never `Normal`.
fn is_direct_child(root: &Path, host: &Path) -> bool {
    let mut rest = host.components();
    for root_component in root.components() {
        match rest.next() {
            Some(c) if c == root_component => {}
            _ => return false,
        }
    }
    matches!(rest.next(), Some(Component::Normal(_))) && rest.next().is_none()
}

/// Node-side mount target for one Agent workspace: `<data>/agent-ws/<name>`
/// (names are RFC1123 subdomains). `None` for an invalid name (empty, `/`,
/// `.`, `..`, control byte): the plan refuses it BEFORE any I/O rather than
/// joining the data dir's parent (the node-local sibling of the `..` export
/// escape).
pub(crate) fn workspace_dir(data_dir: &Path, name: &str) -> Option<PathBuf> {
    valid_workspace_name(name).then(|| data_dir.join(WS_ROOT).join(name))
}

/// Node-side mount target for one anyhome ADDRESS: `<data>/agent-ws/<root name>`
/// ([`root_name`]); distinct addresses get distinct roots BY CONSTRUCTION.
pub(crate) fn mount_root_dir(data_dir: &Path, addr: &str) -> PathBuf {
    data_dir.join(WS_ROOT).join(root_name(addr))
}

/// The root directory NAME of one anyhome address -- INJECTIVE (the
/// mount-reuse aliasing fix). The historical mapping (`:` and `/` both
/// became `_`) was not: `10.0.0.1:2049`, `10.0.0.1_2049` and `10.0.0.1/2049`
/// all became `nfs-10.0.0.1_2049`, so a root mounted for one address was
/// later REUSED for another server (reuse trusted the path alone). Now:
/// * an address of the LEGACY shape (no `_`, no `/` -- every `host[:port]`,
///   bracketed IPv6 included) keeps its historical name `nfs-<addr>` with
///   `:` -> `_`: on that subset the mapping is a bijection (the only `_`
///   of an image comes from a `:`), so every existing valid root and its
///   pinned mount survive unchanged;
/// * any other address gets `nfsx-<sha256(addr)[0..16 hex]>`, a form no
///   legacy image can take. A 64-bit collision is caught on reuse by the
///   mount-source check ([`plan_root`]'s `Foreign`): never another server.
pub(crate) fn root_name(addr: &str) -> String {
    if addr.contains(['_', '/']) {
        let digest = Sha256::digest(addr.as_bytes());
        let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
        format!("{HASHED_ROOT_PREFIX}{hex}")
    } else {
        format!("nfs-{}", addr.replace(':', "_"))
    }
}

/// Pure: `nfs://addr/agent/<name>` -> mount `/agent` (the PARENT export),
/// work in `<name>` (the leaf). A bare export (`agent`) is the parent
/// itself and the Agent name is the leaf.
pub(crate) fn split_export(path: &str, name: &str) -> (String, String) {
    let export = path.trim_end_matches('/');
    match export.rsplit_once('/') {
        Some((p, l)) if !l.is_empty() => {
            let parent = if p.is_empty() {
                "/".to_string()
            } else {
                p.to_string()
            };
            (parent, l.to_string())
        }
        _ => (export.to_string(), name.to_string()),
    }
}

/// Pure: the HOST path [`super::stage_workspace`] hands back for this
/// workspace source -- `<data>/agent-ws/<root name>/<leaf>` -- computed
/// without touching the mount.
pub(crate) fn workspace_host_path(data_dir: &Path, addr: &str, path: &str, name: &str) -> PathBuf {
    let (_, leaf) = split_export(path, name);
    mount_root_dir(data_dir, addr).join(leaf)
}

/// The anyhome export behind a workspace: address, parent export (what is
/// mounted) and the node-side mount root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NfsSource {
    pub(crate) addr: String,
    pub(crate) parent: String,
    pub(crate) root: PathBuf,
}

/// The pure plan of one workspace stage: the containment ROOT (`root`:
/// the per-address mount root, or `<data>/agent-ws` for a node-local
/// workspace), the isolation KEY (the mount root, or the node-local
/// per-Agent dir), the host path handed back, and the NFS source when
/// anyhome backs the workspace (`None`: node-local).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkspacePlan {
    /// The directory `host` must be a DIRECT child of ([`is_direct_child`]).
    pub(crate) root: PathBuf,
    pub(crate) key: PathBuf,
    pub(crate) host: PathBuf,
    pub(crate) nfs: Option<NfsSource>,
}

/// Plan one workspace stage. Fallible since the workspace I/O hardening:
/// the export and the name are validated HERE, before any bind/chmod/
/// scaffold, and the final host path must be a direct child of the
/// containment root -- a leaf `..` (`nfs://a/agent/..`) used to plan
/// `<root>/..` (a sibling workspace), an interior `..` an unintended
/// export, `/agent` alone the export root. An invalid source is a
/// deterministic, terminal verdict: the object is misconfigured, a retry
/// cannot heal it (never a silent fallback to another workspace). The
/// ADDRESS is left to [`validate_plan`] (the stage's first act), which
/// also covers the node's fallback address that reaches the plan without
/// a URL parser.
pub(crate) fn plan_workspace(
    data_dir: &Path,
    addr: Option<&str>,
    path: &str,
    name: &str,
) -> Result<WorkspacePlan, StageError> {
    match addr {
        Some(addr) => {
            let (parent, leaf) = split_export(path, name);
            let root = mount_root_dir(data_dir, addr);
            // One source of truth for the host path (the same fn the tests
            // pin): `<root>/<leaf>`.
            let host = workspace_host_path(data_dir, addr, path, name);
            let source = format!("nfs://{addr}/{path}");
            if !valid_export_path(&parent) || !valid_workspace_name(&leaf) {
                return Err(invalid_source(format!(
                    "{source}: the export must be absolute with no '.', '..', empty or \
                     control-byte segments, and at least two segments (got path {path:?})"
                )));
            }
            if !is_direct_child(&root, &host) {
                // Defense in depth: unreachable with the lexical guard
                // above, and the LAST word on the path the stage binds.
                return Err(invalid_source(format!(
                    "{source}: host path {} escapes the workspace root {}",
                    host.display(),
                    root.display()
                )));
            }
            Ok(WorkspacePlan {
                root: root.clone(),
                key: root.clone(),
                host,
                nfs: Some(NfsSource {
                    addr: addr.to_string(),
                    parent,
                    root,
                }),
            })
        }
        None => {
            let host = workspace_dir(data_dir, name).ok_or_else(|| {
                invalid_source(format!(
                    "node-local workspace: invalid agent name {name:?} \
                     (empty, '/', '.', '..', or a control byte)"
                ))
            })?;
            let root = data_dir.join(WS_ROOT);
            if !is_direct_child(&root, &host) {
                return Err(invalid_source(format!(
                    "node-local workspace: host path {} escapes {}",
                    host.display(),
                    root.display()
                )));
            }
            Ok(WorkspacePlan {
                root,
                key: host.clone(),
                host,
                nfs: None,
            })
        }
    }
}

/// Re-validate a plan before ANY I/O (the stage's first act): the host
/// path must still be a direct child of the containment root, the key must
/// be the root (NFS) or the host itself (node-local), the mounted export
/// must be a normalized absolute path, and the anyhome ADDRESS must pass
/// the common guard (`valid_nfs_addr`: non-empty, not option-looking, no
/// whitespace/control byte). The address matters here and not only in the
/// annotation parser: the node's fallback address (`--anyhome-addr`) and
/// any hand-built plan reach the mount helper as the `host` of one argv
/// element, where a leading `-` is argument injection. The fields are
/// crate-visible, so a hand-built plan gets the same fail-closed verdict
/// as a parsed one.
pub(crate) fn validate_plan(plan: &WorkspacePlan) -> Result<(), StageError> {
    if !is_direct_child(&plan.root, &plan.host) {
        return Err(invalid_source(format!(
            "host path {} escapes the workspace root {}",
            plan.host.display(),
            plan.root.display()
        )));
    }
    match &plan.nfs {
        Some(nfs) if nfs.root != plan.root || plan.key != plan.root => Err(invalid_source(
            "the isolation key must be the mount root of the workspace",
        )),
        Some(nfs) if !valid_nfs_addr(&nfs.addr) => Err(invalid_source(format!(
            "anyhome address {:?} is empty, option-looking ('-...') or carries \
             whitespace or a control byte",
            nfs.addr
        ))),
        Some(nfs) if !valid_export_path(&nfs.parent) => Err(invalid_source(format!(
            "mounted export {:?} is not a normalized absolute path",
            nfs.parent
        ))),
        Some(_) => Ok(()),
        None if plan.key != plan.host => Err(invalid_source(
            "a node-local workspace must be keyed by its own host dir",
        )),
        None => Ok(()),
    }
}

/// The production mount helper.
pub(crate) fn default_mount_bin() -> PathBuf {
    PathBuf::from(MOUNT_BIN)
}

/// What to do with the per-address root mount point.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum RootPlan {
    /// No mount there yet: mount (retrying) and pin.
    Mount,
    /// Mounted from the EXPECTED source and live: reuse the pinned mount
    /// (deliberate, Q37).
    Reuse,
    /// Mounted from the expected source but stale (the anyhome server
    /// restarted under it): lazy-unmount, then mount fresh.
    Recover,
    /// Mounted from the expected source, but the probe failed for a
    /// DETERMINISTIC reason (EACCES, ENOENT, ENOTDIR...): the mount is not
    /// stale, it is unusable. Never lazy-unmount on it -- an arbitrary
    /// error must not trigger a Recover that tears down a healthy mount;
    /// the error is terminal instead.
    Failed(String),
    /// Mounted, but from ANOTHER source than `addr:/parent` (the found and
    /// the expected source): the path alone must never make this stage
    /// reuse a mount some other server (or export) placed at the root --
    /// the earlier `:`/`/` -> `_` root naming let exactly that happen.
    /// Terminal, and the foreign mount is left exactly as found: it is not
    /// ours to lazy-unmount, and remounting over it would only hide it.
    Foreign { found: String, expected: String },
}

/// Pure decision for the root mount point: unmounted -> [`RootPlan::Mount`];
/// mounted from a FOREIGN source -> [`RootPlan::Foreign`] (whatever the
/// probe says); mounted from the expected `addr:/parent`
/// (`nfs_mount::mount_source`, the same function the helper argv uses) and
/// the bounded liveness probe answered -> [`RootPlan::Reuse`]; mounted and
/// the probe answered with a TRANSIENT verdict (ESTALE/EIO/timeout: the
/// anyhome server restarted under the pinned mount) -> [`RootPlan::Recover`]
/// (a stale NFSv3 hard mount never errors on its own, so recovery must be
/// explicit; without it the pinned mount bricks every later Agent); mounted
/// and any OTHER probe error -> [`RootPlan::Failed`] (a permission/shape
/// problem is not healed by a remount).
pub(super) fn plan_root(
    mounts_text: &str,
    src: &NfsSource,
    probe: Result<(), &io::Error>,
) -> RootPlan {
    let expected = nfs_mount::mount_source(&src.addr, &src.parent);
    let Some(found) = nfs_mount::mount_source_at(mounts_text, &src.root) else {
        return RootPlan::Mount;
    };
    if found != expected {
        return RootPlan::Foreign { found, expected };
    }
    match probe {
        Ok(()) => RootPlan::Reuse,
        Err(e) if is_transient_io(e) => RootPlan::Recover,
        Err(e) => RootPlan::Failed(e.to_string()),
    }
}
