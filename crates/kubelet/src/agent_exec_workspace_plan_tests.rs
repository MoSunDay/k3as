//! The PURE half of the workspace stage (`agent_exec_workspace.rs`): the
//! per-address root NAMING (injective), the plans and their containment,
//! the address re-validation and the root-mount decision with its source
//! check ([`plan_root`]). Nothing here touches the filesystem; the stage
//! itself is exercised in `stage_tests` and `quarantine_tests` (which
//! also pins the verdict classes).

use std::path::{Path, PathBuf};

use super::test_util::{phase_of, valid_plan};
use super::*;

#[test]
fn workspace_dir_is_per_agent_and_rejects_separators() {
    let data = Path::new("/d");
    assert_eq!(
        workspace_dir(data, "ag-1"),
        Some(PathBuf::from("/d/agent-ws/ag-1"))
    );
    // Separators, the dotted specials, an empty name and control bytes are
    // refused outright (no `invalid` sentinel dir: a refused name has NO
    // directory).
    for bad in ["a/b", ".", "..", "", "a\u{0}b", "a\nb"] {
        assert_eq!(workspace_dir(data, bad), None, "{bad:?}");
    }
    // Plain dots INSIDE a name stay legal (a name is not a path).
    assert!(workspace_dir(data, "ag.1").is_some());
}

/// The pure plan (H1/M1): an NFS workspace is keyed by the MOUNT ROOT --
/// one NFS server is one key whatever the leaf -- and hands back
/// `<root>/<leaf>`; a node-local workspace is keyed by its own dir.
/// Nothing here touches the filesystem.
#[test]
fn plan_keys_nfs_workspaces_by_the_mount_root_and_local_by_their_dir() {
    let data = Path::new("/d");
    assert_eq!(
        split_export("agent", "ag-1"),
        ("agent".to_string(), "ag-1".to_string()),
        "a bare export: the export is the parent, the name is the leaf"
    );
    assert_eq!(
        split_export("/agent/sub", "ag-1"),
        ("/agent".to_string(), "sub".to_string()),
        "a subpath export: the last segment is the leaf"
    );
    let sub = valid_plan(data, Some("10.0.0.1:2049"), "/agent/sub", "ag-1");
    assert_eq!(sub.key, PathBuf::from("/d/agent-ws/nfs-10.0.0.1_2049"));
    assert_eq!(sub.host, PathBuf::from("/d/agent-ws/nfs-10.0.0.1_2049/sub"));
    assert_eq!(
        sub.nfs,
        Some(NfsSource {
            addr: "10.0.0.1:2049".to_string(),
            parent: "/agent".to_string(),
            root: PathBuf::from("/d/agent-ws/nfs-10.0.0.1_2049"),
        })
    );
    assert_eq!(
        sub.host,
        workspace_host_path(data, "10.0.0.1:2049", "/agent/sub", "ag-1")
    );
    // Another Agent on the SAME server: the same key (ONE mount root per
    // address), another leaf -- the leaf is the export's last segment, so
    // two Agents sharing an export share the host dir (the pre-stage
    // `mount_workspace` semantics, unchanged).
    let same = valid_plan(data, Some("10.0.0.1:2049"), "/agent/other", "ag-2");
    assert_eq!(same.key, sub.key);
    assert_ne!(same.host, sub.host);
    let shared = valid_plan(data, Some("10.0.0.1:2049"), "/agent/sub", "ag-2");
    assert_eq!(shared.host, sub.host, "same export, same host dir");
    // A RELATIVE export (`agent`, no leading slash) is invalid, not a bare
    // parent: an NFS export is absolute, and the old lenient reading would
    // mount `addr:agent`.
    assert!(plan_workspace(data, Some("10.0.0.1:2049"), "agent", "ag-2").is_err());
    // Another server: another key.
    let other = valid_plan(data, Some("10.0.0.2:2049"), "/agent/sub", "ag-1");
    assert_ne!(other.key, sub.key);
    // Node-local: the key IS the host dir.
    let local = valid_plan(data, None, "", "ag-1");
    assert_eq!(local.key, PathBuf::from("/d/agent-ws/ag-1"));
    assert_eq!(local.host, local.key);
    assert!(local.nfs.is_none());
}

/// The root-mount decision: unmounted -> Mount; mounted from the EXPECTED
/// source (`addr:/parent`, the port never in it) and live -> Reuse; a
/// TRANSIENT probe verdict -> Recover; any other probe error -> Failed.
#[test]
fn plan_root_mounts_reuses_recovers_and_refuses_arbitrary_probe_errors() {
    let root = Path::new("/d/agent-ws/nfs-a_1");
    let stale = io::Error::from_raw_os_error(116);
    let denied = io::Error::from_raw_os_error(13);
    // The expected source is the `mount.nfs` argv source of this address.
    let src = |addr: &str| NfsSource {
        addr: addr.to_string(),
        parent: "/agent".to_string(),
        root: root.to_path_buf(),
    };
    assert_eq!(
        plan_root("tmpfs / tmpfs rw 0 0\n", &src("a"), Err(&denied)),
        RootPlan::Mount,
        "unmounted: the probe verdict is irrelevant"
    );
    let text = "a:/agent /d/agent-ws/nfs-a_1 nfs rw,vers=3 0 0\n";
    assert_eq!(plan_root(text, &src("a"), Ok(())), RootPlan::Reuse);
    assert_eq!(
        plan_root(text, &src("a:2049"), Ok(())),
        RootPlan::Reuse,
        "the port travels in the options, never in the source"
    );
    // ONLY a transient verdict (ESTALE/EIO/timeout: the server restarted
    // under the mount) triggers the lazy-unmount + remount.
    assert_eq!(plan_root(text, &src("a"), Err(&stale)), RootPlan::Recover);
    assert_eq!(
        plan_root(
            text,
            &src("a"),
            Err(&io::Error::new(io::ErrorKind::TimedOut, "t"))
        ),
        RootPlan::Recover
    );
    // An ARBITRARY probe error is terminal: a Recover here would
    // lazy-unmount a healthy mount and hide the real cause.
    assert_eq!(
        plan_root(text, &src("a"), Err(&denied)),
        RootPlan::Failed("Permission denied (os error 13)".to_string())
    );
    assert_eq!(
        plan_root(text, &src("a"), Err(&io::Error::from_raw_os_error(2))),
        RootPlan::Failed("No such file or directory (os error 2)".to_string())
    );
}

/// THE mount-reuse aliasing fix: a mountpoint at the root is reused only
/// when its SOURCE is exactly this workspace's `addr:/parent`. Another
/// server (what the legacy `:`/`/` -> `_` root naming used to put there),
/// another export of the same server, a non-NFS mount, or a stacked
/// foreign mount on top is `Foreign` WHATEVER the probe says -- never
/// Reuse, never Recover (the mount is not ours to unmount). The mount path
/// is octal-unescaped before it is compared, like `is_mountpoint` does.
#[test]
fn plan_root_refuses_a_foreign_source_whatever_the_probe_says() {
    let root = Path::new("/d/agent-ws/nfs-10.0.0.1_2049");
    let src = NfsSource {
        addr: "10.0.0.1:2049".to_string(),
        parent: "/agent".to_string(),
        root: root.to_path_buf(),
    };
    let stale = io::Error::from_raw_os_error(116);
    let denied = io::Error::from_raw_os_error(13);
    let line = |source: &str| format!("{source} {} nfs rw,vers=3 0 0\n", root.display());
    let foreign = |found: &str| RootPlan::Foreign {
        found: found.to_string(),
        expected: "10.0.0.1:/agent".to_string(),
    };
    // Another server at the root.
    assert_eq!(
        plan_root(&line("10.0.0.2:/agent"), &src, Ok(())),
        foreign("10.0.0.2:/agent")
    );
    // Another export of the same server (one root per address mounts the
    // parent of its first workspace; a different parent must not be served
    // from it).
    assert_eq!(
        plan_root(&line("10.0.0.1:/workflow"), &src, Ok(())),
        foreign("10.0.0.1:/workflow")
    );
    // Not even a transient probe turns a foreign mount into a Recover.
    assert_eq!(
        plan_root(&line("10.0.0.1:/workflow"), &src, Err(&stale)),
        foreign("10.0.0.1:/workflow")
    );
    assert_eq!(
        plan_root(&line("tmpfs"), &src, Err(&denied)),
        foreign("tmpfs")
    );
    // A stacked mountpoint: the TOP line is the one lookups hit.
    let stacked = format!("{}{}", line("10.0.0.1:/agent"), line("10.0.0.9:/agent"));
    assert_eq!(
        plan_root(&stacked, &src, Ok(())),
        foreign("10.0.0.9:/agent")
    );
    // A root under a path with a space (the kernel's `\040` escaping).
    let spaced = Path::new("/d/agent ws/nfs-h");
    let src_spaced = NfsSource {
        addr: "h".to_string(),
        parent: "/agent".to_string(),
        root: spaced.to_path_buf(),
    };
    let text = "h:/agent /d/agent\\040ws/nfs-h nfs rw 0 0\n";
    assert_eq!(plan_root(text, &src_spaced, Ok(())), RootPlan::Reuse);
    assert_eq!(
        plan_root(&line("h:/agent"), &src_spaced, Ok(())),
        RootPlan::Mount,
        "another root's mount line is not this root's"
    );
    // A mount of the PARENT dir only is no mountpoint of the root.
    let parent_only = "h:/agent /d/agent\\040ws nfs rw 0 0\n";
    assert_eq!(plan_root(parent_only, &src_spaced, Ok(())), RootPlan::Mount);
}

/// The root NAME is injective: the historical `:`/`/` -> `_` mapping let
/// `10.0.0.1:2049`, `10.0.0.1_2049` and `10.0.0.1/2049` share ONE root,
/// and Reuse trusted the path alone -- so the second address ran on the
/// first one's mount. Legacy-shaped addresses (every `host[:port]`,
/// bracketed IPv6 included) keep their historical name (existing valid
/// roots and their pinned mounts survive); every other address gets the
/// `nfsx-<sha256>` form, which no legacy image can take.
#[test]
fn root_names_are_injective_and_keep_the_legacy_shape() {
    let data = Path::new("/d");
    let root = |addr: &str| mount_root_dir(data, addr);
    assert_eq!(
        root("10.0.0.1:2049"),
        PathBuf::from("/d/agent-ws/nfs-10.0.0.1_2049"),
        "the legacy name is unchanged"
    );
    assert_eq!(root("anyhome"), PathBuf::from("/d/agent-ws/nfs-anyhome"));
    assert_eq!(
        root("[::1]:2049"),
        PathBuf::from("/d/agent-ws/nfs-[__1]_2049")
    );
    let names = [
        "10.0.0.1:2049",
        "10.0.0.1_2049",
        "10.0.0.1/2049",
        "10.0.0.1:2049_",
        "10.0.0.1_2049/",
    ];
    let roots: Vec<PathBuf> = names.iter().map(|a| root(a)).collect();
    for (i, a) in names.iter().enumerate() {
        for (j, b) in names.iter().enumerate() {
            assert_eq!(
                roots[i] == roots[j],
                i == j,
                "{a:?} vs {b:?}: {:?}",
                roots[i]
            );
        }
    }
    for a in &names[1..] {
        let name = root_name(a);
        assert!(
            name.starts_with("nfsx-") && name.len() == "nfsx-".len() + 16,
            "{a:?} -> {name}"
        );
    }
    // Deterministic across calls: a renamed root would orphan a pinned mount.
    assert_eq!(root_name("10.0.0.1_2049"), root_name("10.0.0.1_2049"));
    // A legacy-shaped address that literally spells a hashed name still
    // lands in the `nfs-` namespace -- the two forms can never meet.
    assert_eq!(
        root_name("nfsx-0123456789abcdef"),
        "nfs-nfsx-0123456789abcdef"
    );
    // The plan and the host path follow the same root.
    let plan = valid_plan(data, Some("10.0.0.1_2049"), "/agent/sub", "ag-1");
    assert_eq!(plan.root, root("10.0.0.1_2049"));
    assert_eq!(plan.host, plan.root.join("sub"));
    assert_eq!(plan.key, plan.root);
    validate_plan(&plan).expect("a hashed root validates like any other");
}

/// The node's fallback address (`--anyhome-addr`) reaches the plan without
/// a URL parser, so the LAST word re-validates it with the common guard:
/// empty, option-looking (argument injection into `mount.nfs`), whitespace
/// and control bytes are terminal `WorkspaceSourceInvalid` -- the verdict
/// a parsed annotation gets -- and the plan stays lexical (its refusal is
/// the stage's first act, see `stage_tests`).
#[test]
fn validate_plan_refuses_an_invalid_address() {
    let data = Path::new("/d");
    for bad in ["", "-o", "--bind", "h x", "h\nx", "h\0x"] {
        let mut plan = valid_plan(data, Some("10.0.0.1:2049"), "/agent/ag-1", "ag-1");
        plan.nfs.as_mut().unwrap().addr = bad.to_string();
        assert_eq!(
            phase_of(validate_plan(&plan).unwrap_err().pending(data)),
            (objs::PHASE_FAILED, "WorkspaceSourceInvalid".to_string()),
            "addr {bad:?}"
        );
        // One guard: the annotation parser refuses the same shapes.
        assert_eq!(
            common::workspace::parse_workspace_nfs_url(&format!("nfs://{bad}/agent/ag-1")),
            None,
            "addr {bad:?}"
        );
    }
    for ok in ["10.0.0.1:2049", "anyhome", "[::1]:2049"] {
        let plan = valid_plan(data, Some(ok), "/agent/ag-1", "ag-1");
        validate_plan(&plan).expect("a valid address validates");
        assert_eq!(plan.nfs.as_ref().map(|n| n.addr.as_str()), Some(ok));
    }
}

/// Workspace I/O hardening: traversal and invalid exports are refused by
/// the PLAN, before any bind/chmod/scaffold -- terminal, since a retry
/// cannot heal a misconfigured annotation. Covers the leaf `..` escape, an
/// interior `..`, `.`, empty segments, a one-segment export (the export
/// ROOT: every workspace), a relative export, control bytes, and the
/// node-local `..` name (which would join the data dir's parent).
#[test]
fn invalid_sources_are_refused_before_any_io() {
    let data = Path::new("/d");
    for bad in [
        "/agent/..",
        "/agent/.",
        "/agent/ag-1/..",
        "/agent/../other",
        "/agent/./ag-1",
        "/agent//ag-1",
        "/agent",
        "/agent/",
        "/",
        "",
        "agent",
        "/agent/ag\0x",
    ] {
        let err = plan_workspace(data, Some("10.0.0.1:2049"), bad, "ag-1")
            .expect_err("an invalid export must not plan");
        assert_eq!(
            phase_of(err.pending(data)),
            (objs::PHASE_FAILED, "WorkspaceSourceInvalid".to_string()),
            "export {bad:?}"
        );
    }
    for name in ["..", ".", "", "a/b", "a\0b"] {
        let err = plan_workspace(data, None, "", name).expect_err("an invalid name must not plan");
        assert_eq!(
            phase_of(err.pending(data)),
            (objs::PHASE_FAILED, "WorkspaceSourceInvalid".to_string()),
            "name {name:?}"
        );
    }
    // Encoded dots are NOT decoded anywhere in the stack: a literal leaf,
    // contained like any other (never a climb).
    let encoded = valid_plan(data, Some("10.0.0.1:2049"), "/agent/%2e%2e", "ag-1");
    assert_eq!(
        encoded.host,
        PathBuf::from("/d/agent-ws/nfs-10.0.0.1_2049/%2e%2e")
    );
    assert_eq!(
        encoded.nfs.as_ref().map(|n| n.parent.as_str()),
        Some("/agent")
    );
}

/// The final host path of a valid plan is a DIRECT child of the
/// containment root (component-wise: a `..` leaf is `ParentDir`, never
/// `Normal`, so `Path::starts_with` alone would have accepted it).
#[test]
fn valid_plans_keep_the_host_under_the_containment_root() {
    let data = Path::new("/d");
    let nfs = valid_plan(data, Some("10.0.0.1:2049"), "/agent/sub/deep", "ag-1");
    assert_eq!(nfs.root, PathBuf::from("/d/agent-ws/nfs-10.0.0.1_2049"));
    assert_eq!(nfs.host, nfs.root.join("deep"));
    assert_eq!(nfs.key, nfs.root);
    let local = valid_plan(data, None, "", "ag-1");
    assert_eq!(local.root, PathBuf::from("/d/agent-ws"));
    assert_eq!(local.host, local.root.join("ag-1"));
    assert_eq!(local.key, local.host);
    validate_plan(&nfs).expect("a parsed plan validates");
    validate_plan(&local).expect("a parsed plan validates");
    // A hand-built plan that climbs out of the root is refused.
    let mut escaped = nfs.clone();
    escaped.host = escaped.root.join("..");
    assert_eq!(
        phase_of(validate_plan(&escaped).unwrap_err().pending(data)),
        (objs::PHASE_FAILED, "WorkspaceSourceInvalid".to_string())
    );
    let mut wrong_key = local.clone();
    wrong_key.key = wrong_key.root.clone();
    assert!(validate_plan(&wrong_key).is_err());
    let mut bad_export = nfs.clone();
    if let Some(src) = bad_export.nfs.as_mut() {
        src.parent = "/agent/..".to_string();
    }
    assert!(validate_plan(&bad_export).is_err());
}
