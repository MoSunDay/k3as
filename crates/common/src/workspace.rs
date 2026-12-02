//! Workspace path conventions (T-anyhome, decision Q36; per-pod mounts
//! T7.5, decision Q43): the SSOT for where anyhome exposes workflow and
//! agent memory and where containers mount it. Shared by the anyhome
//! workspace keeper (server), the Workflow controller's /workspace
//! auto-mount injection, Phase B agent execution, and the apiserver's
//! per-Pod anyhome defaulting (T7.5).
//!
//! Lives in `common` (not `agent`) because `agent` transitively drags
//! opencoder's libsql into every binary that embeds anyhome's -- duplicate
//! libsql C symbols fail the final link (T-anyhome finding).
//!
//! Pure module: string building only -- no I/O, no environment reads, no
//! state. The constants/functions below are the single place allowed to
//! spell these paths, so the keeper, the controller, and the kubelet mount
//! injection cannot drift apart.

/// The in-container mount point every workspace is injected at (T-anyhome,
/// Q36). A container sees exactly one workspace, mounted here regardless of
/// whether it backs an Agent (memory) or a Workflow (shared scratch space),
/// so tooling inside the container never needs the backing id.
pub const MOUNT_TARGET: &str = "/workspace";

/// The workspace contract annotation key (T-anyhome, Q36): stamped by the
/// Workflow controller on Agent children (`build_agent_with`) and consumed
/// by the node-side Agent runner (T7.1 Phase B, Q37). Value shape is
/// [`workspace_nfs_url`] output: `nfs://<addr>/agent/<name>`. Defined HERE
/// (the SSOT) so the producer (controllers) and the consumer (kubelet)
/// cannot drift -- kubelet cannot depend on controllers.
pub const WORKSPACE_ANNOTATION: &str = "init-pro.io/workspace";

/// Path-safety guard shared by [`agent_workspace_path`],
/// [`workflow_workspace_path`] and [`pod_workspace_path`] (T-anyhome, Q36;
/// workspace I/O hardening).
///
/// Rejected: empty, `/` (the sole path-significant separator on POSIX, and
/// the only way to introduce a `../` climb), the WHOLE ids `.` and `..`
/// (path-significant even without a separator: `/agent/..` walks out of
/// `/agent` onto the export root, and a node-side join of `..` walks onto
/// the parent dir), and control bytes (a NUL truncates the C string the
/// mount helper and the NFS client see). Dots INSIDE an id stay legal --
/// ids are Kubernetes `metadata.name`, an RFC1123 subdomain (lowercase
/// alnum, `-`, `.`), which can never be `.` or `..` anyway; the apiserver
/// owns name-shape validation, this guard owns the path boundary for
/// objects that reach a consumer without it (direct/legacy stores).
fn valid_workspace_id(id: &str) -> bool {
    !id.is_empty()
        && !id.contains('/')
        && id != "."
        && id != ".."
        && !id.chars().any(char::is_control)
}

/// The anyhome export path holding one Agent's memory (T-anyhome, Q36):
/// `/agent/{agent_id}`. `None` when `agent_id` is empty, contains `/`, is
/// `.`/`..` or carries a control byte (see [`valid_workspace_id`]).
pub fn agent_workspace_path(agent_id: &str) -> Option<String> {
    if valid_workspace_id(agent_id) {
        Some(format!("/agent/{agent_id}"))
    } else {
        None
    }
}

/// The anyhome export path holding one Workflow's shared workspace
/// (T-anyhome, Q36): `/workflow/{workflow_id}`. `None` when `workflow_id`
/// is empty, contains `/`, is `.`/`..` or carries a control byte (see
/// [`valid_workspace_id`]).
pub fn workflow_workspace_path(workflow_id: &str) -> Option<String> {
    if valid_workspace_id(workflow_id) {
        Some(format!("/workflow/{workflow_id}"))
    } else {
        None
    }
}

// ---- per-Pod anyhome mounts (T7.5, Q43) -----------------------------------

/// The per-Pod workspace annotation key (T7.5, Q43): `init-pro.io/anyhome`
/// with value `rw` | `ro` | `true` | `false` (`true` == `rw`; `false` opts
/// the pod out). When enabled, the apiserver defaults the pod with one
/// generic nfs volume + mount carrying the pod's own anyhome workspace
/// ([`pod_workspace_path`]) at [`MOUNT_TARGET`]; `ro` maps to volume
/// `readOnly: true` -- CLIENT-enforced (CRI readonly bind), the same trust
/// model as a native k8s NFS readOnly (server-side per-path ro would need
/// vfs capability work in the pinned nfsserve and is out of scope).
pub const ANYHOME_ANNOTATION: &str = "init-pro.io/anyhome";

/// The extra-mounts annotation key (T7.5, Q43): comma-separated
/// `<server-path>:<container-path>[:ro|:rw]` triples -- each parsed triple
/// becomes ONE injected nfs volume + volumeMount (see
/// [`parse_anyhome_mounts`]).
pub const ANYHOME_MOUNTS_ANNOTATION: &str = "init-pro.io/anyhome-mounts";

/// The injected workspace volume name (T7.5, Q43). A pod-level volume with
/// this literal name (or an nfs volume with the same server path) suppresses
/// injection -- the A4 user-declaration-wins rule, the same shape as the
/// Workflow engine's `workspace` volume (`user_declares_workspace`).
pub const ANYHOME_VOLUME: &str = "anyhome";

/// Per-pod workspace layout root (T7.5, Q43): `/pod/<namespace>/<name>`.
/// The extra `pod/` segment keeps the layout DISJOINT from `/workflow/<id>`
/// and `/agent/<id>` -- a namespace may legally be called `workflow`, so a
/// literal `/<ns>/<name>` layout could collide with those roots.
pub const POD_WORKSPACE_ROOT: &str = "/pod";

/// The anyhome export path holding one Pod's own workspace (T7.5, Q43):
/// `/pod/{namespace}/{name}`. `None` when either part is empty, contains
/// `/`, is `.`/`..` or carries a control byte (see [`valid_workspace_id`]);
/// both parts are k8s metadata names.
pub fn pod_workspace_path(namespace: &str, name: &str) -> Option<String> {
    (valid_workspace_id(namespace) && valid_workspace_id(name))
        .then(|| format!("{POD_WORKSPACE_ROOT}/{namespace}/{name}"))
}

/// Parsed `init-pro.io/anyhome` mode (T7.5, Q43). `Off` = the annotation is
/// present but explicitly disabled (`"false"`): no workspace injection, no
/// error -- the extra-mounts annotation stays independently in effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnyhomeMode {
    /// `"rw"` / `"true"`: read-write workspace at [`MOUNT_TARGET`].
    Rw,
    /// `"ro"`: same, but the injected volume carries `readOnly: true`.
    Ro,
    /// `"false"`: opted out.
    Off,
}

/// Parse the `init-pro.io/anyhome` annotation value (T7.5, Q43). Exact,
/// case-sensitive spellings only (annotations are precise wire data):
/// `rw`/`true` -> [`AnyhomeMode::Rw`], `ro` -> [`AnyhomeMode::Ro`],
/// `false` -> [`AnyhomeMode::Off`]. Anything else is `None` -- the caller
/// (apiserver defaulting) rejects the create; a legacy/direct-store object
/// with a bad value is simply skipped by the keeper.
pub fn parse_anyhome_mode(value: &str) -> Option<AnyhomeMode> {
    match value {
        "rw" | "true" => Some(AnyhomeMode::Rw),
        "ro" => Some(AnyhomeMode::Ro),
        "false" => Some(AnyhomeMode::Off),
        _ => None,
    }
}

/// One parsed `init-pro.io/anyhome-mounts` triple (T7.5, Q43).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnyhomeMount {
    /// Absolute anyhome export path, e.g. `/team/shared` (global, NOT
    /// namespaced -- shared memory by design).
    pub server_path: String,
    /// Absolute in-container mount path, e.g. `/shared`.
    pub container_path: String,
    /// `:ro` -> true; `:rw` or absent -> false.
    pub read_only: bool,
}

/// Parse the `init-pro.io/anyhome-mounts` annotation value (T7.5, Q43):
/// comma-separated `<server-path>:<container-path>[:ro|:rw]`. Pure and
/// total: every segment must carry two ABSOLUTE paths (no empty, `.` or
/// `..` path segments -- the guard below), the optional third field must be
/// exactly `ro` or `rw`, and the whole annotation de-duplicates by
/// CONTAINER path (first wins; a later triple targeting an
/// already-taken mount path is dropped, not an error). An empty value is
/// `Ok(vec![])` (inert). The first offender names itself in the `Err`.
pub fn parse_anyhome_mounts(value: &str) -> Result<Vec<AnyhomeMount>, String> {
    if value.is_empty() {
        return Ok(Vec::new());
    }
    let mut mounts: Vec<AnyhomeMount> = Vec::new();
    for raw in value.split(',') {
        let segment = raw.trim();
        if segment.is_empty() {
            return Err("empty mount segment (no ',,' allowed)".to_string());
        }
        let parts: Vec<&str> = segment.split(':').collect();
        let (server, container, mode) = match parts.as_slice() {
            [s, c] => (s, c, None),
            [s, c, m] => (s, c, Some(*m)),
            _ => {
                return Err(format!(
                    "segment \"{segment}\": expected <server-path>:<container-path>[:ro|:rw]"
                ))
            }
        };
        if !valid_export_path(server) {
            return Err(format!(
                "segment \"{segment}\": server path \"{server}\" must be absolute with no '.', '..' or empty path segments"
            ));
        }
        if !valid_export_path(container) {
            return Err(format!(
                "segment \"{segment}\": container path \"{container}\" must be absolute with no '.', '..' or empty path segments"
            ));
        }
        let read_only = match mode {
            None | Some("rw") => false,
            Some("ro") => true,
            Some(other) => {
                return Err(format!(
                    "segment \"{segment}\": mode field must be 'ro' or 'rw', got '{other}'"
                ))
            }
        };
        if mounts.iter().any(|m| m.container_path == *container) {
            continue; // first wins: later triple at the same mount path drops
        }
        mounts.push(AnyhomeMount {
            server_path: server.to_string(),
            container_path: container.to_string(),
            read_only,
        });
    }
    Ok(mounts)
}

/// Absolute-path guard for every anyhome EXPORT path (T7.5, Q43; workspace
/// I/O hardening): must start with `/` and carry no `.`, `..`, empty or
/// control-byte segment -- the one traversal guard shared by the
/// `anyhome-mounts` parser, [`parse_workspace_nfs_url`] and the kubelet's
/// workspace plan. Stricter than [`valid_workspace_id`] because these are
/// FREE-FORM user paths, not k8s metadata names, so `.` cannot be waved
/// through here. Nothing in the stack percent-decodes a path, so an
/// encoded `%2e%2e` stays a literal (contained) leaf.
pub fn valid_export_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix('/') else {
        return false;
    };
    !rest.is_empty()
        && !rest.chars().any(char::is_control)
        && rest
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// The anyhome address half of a workspace URL: non-empty, no whitespace or
/// control byte, and never option-looking (`-...`): it becomes the `host`
/// of the single `mount.nfs` argv element `addr:/path`, so a leading `-`
/// would be argument injection into the helper.
///
/// Public since the workspace I/O hardening follow-up: the kubelet's
/// workspace plan re-validates EVERY address with this one guard
/// (`agent_exec_workspace::validate_plan`) -- the annotation is checked
/// here through [`parse_workspace_nfs_url`], but the node's fallback
/// (`--anyhome-addr`) reaches the plan without passing a URL parser.
pub fn valid_nfs_addr(addr: &str) -> bool {
    !addr.is_empty()
        && !addr.starts_with('-')
        && addr.chars().all(|c| !c.is_whitespace() && !c.is_control())
}

/// Parse the workspace contract URL `nfs://<addr><path>` (T-anyhome, Q36;
/// Q37) -- the ONE parser of the annotation on the consumer side (the
/// kubelet's `agent_objects::workspace_nfs_source`), so the producer
/// ([`workspace_nfs_url`]) and the consumer cannot drift apart. Fail-closed
/// (`None` for anything else):
/// * `addr` passes [`valid_nfs_addr`];
/// * `path` is a normalized absolute export ([`valid_export_path`]) with at
///   least TWO segments: the kubelet mounts the PARENT of the path, and a
///   one-segment path (`/agent`) would mount the server's export ROOT --
///   every workspace at once. A LEAF `..` (`nfs://a/agent/..`) would
///   otherwise join the node-side mount root onto a sibling workspace and
///   bind/chmod it; an interior `..` (`/agent/x/../y`) would mount an
///   unintended export. Trailing slashes are tolerated (the producer never
///   emits them).
pub fn parse_workspace_nfs_url(raw: &str) -> Option<(String, String)> {
    let rest = raw.strip_prefix("nfs://")?;
    let (addr, path) = rest.split_once('/')?;
    if !valid_nfs_addr(addr) {
        return None;
    }
    let path = format!("/{}", path.trim_end_matches('/'));
    (path.split('/').count() >= 3 && valid_export_path(&path)).then(|| (addr.to_string(), path))
}

/// Deterministic injected volume name for one extra mount (T7.5, Q43):
/// `anyhome-<sanitized container path>` -- lowercased, non
/// `[a-z0-9-]` chars collapsed to `-`, leading `/` dropped, capped at 63
/// chars (a DNS_LABEL, like every k8s volume name). Deterministic FROM the
/// annotation so repeated applies derive the same name (idempotent
/// injection); a user volume with this literal name suppresses injection
/// (A4).
pub fn anyhome_mount_volume_name(container_path: &str) -> String {
    let sanitized: String = container_path
        .trim_start_matches('/')
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' {
                c
            } else if c.is_ascii_uppercase() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let base = if sanitized.is_empty() {
        "mount"
    } else {
        sanitized.as_str()
    };
    let name = format!("{ANYHOME_VOLUME}-{base}");
    name.chars().take(63).collect()
}

/// The annotation/contract URL shape pointing a workspace at an anyhome NFS
/// endpoint (T-anyhome, Q36): `nfs://{addr}{path}`. `addr` carries host and
/// port; `path` already starts with `/` (it is a [`agent_workspace_path`] /
/// [`workflow_workspace_path`] result).
pub fn workspace_nfs_url(addr: &str, path: &str) -> String {
    format!("nfs://{addr}{path}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_target_is_the_single_in_container_path() {
        assert_eq!(MOUNT_TARGET, "/workspace");
        assert!(MOUNT_TARGET.starts_with('/'), "absolute path");
        assert!(!MOUNT_TARGET.ends_with('/'), "no trailing slash");
    }

    #[test]
    fn workspace_annotation_key_is_stable() {
        // Q37: the runner parses exactly this key off Agent metadata.
        assert_eq!(WORKSPACE_ANNOTATION, "init-pro.io/workspace");
        assert!(WORKSPACE_ANNOTATION.starts_with("init-pro.io/"));
    }

    #[test]
    fn agent_workspace_path_happy_path() {
        assert_eq!(
            agent_workspace_path("agent-1"),
            Some("/agent/agent-1".to_string())
        );
        assert_eq!(
            agent_workspace_path("demo-agent"),
            Some("/agent/demo-agent".to_string())
        );
    }

    #[test]
    fn workflow_workspace_path_happy_path() {
        assert_eq!(
            workflow_workspace_path("wf-1"),
            Some("/workflow/wf-1".to_string())
        );
        assert_eq!(
            workflow_workspace_path("hello-workflow"),
            Some("/workflow/hello-workflow".to_string())
        );
    }

    #[test]
    fn empty_id_is_rejected() {
        assert_eq!(agent_workspace_path(""), None);
        assert_eq!(workflow_workspace_path(""), None);
    }

    #[test]
    fn id_with_separator_is_rejected() {
        // `/` would let an id escape the /agent or /workflow prefix (or forge
        // a `../` climb): the one character the guard must refuse.
        assert_eq!(agent_workspace_path("a/b"), None);
        assert_eq!(agent_workspace_path("/etc"), None);
        assert_eq!(agent_workspace_path("../../etc/passwd"), None);
        assert_eq!(workflow_workspace_path("wf/secret"), None);
        assert_eq!(workflow_workspace_path("../workflow"), None);
    }

    #[test]
    fn dot_and_dot_dot_ids_are_rejected() {
        // Workspace I/O hardening: a bare `..` is path-significant even
        // without a separator -- `/agent/..` normalizes to the export ROOT,
        // and a node-side `<root>/..` join lands on the parent dir (the
        // sibling-workspace bind/chmod escape). `.` would collapse onto the
        // workspace dir itself. Dots INSIDE an id stay legal (RFC1123
        // subdomain names such as `v1.2.3`), and the apiserver owns
        // name-shape validation; this guard owns the path boundary.
        assert_eq!(agent_workspace_path(".."), None);
        assert_eq!(agent_workspace_path("."), None);
        assert_eq!(workflow_workspace_path(".."), None);
        assert_eq!(workflow_workspace_path("."), None);
        assert_eq!(pod_workspace_path("default", ".."), None);
        assert_eq!(pod_workspace_path("..", "p-1"), None);
        // A NUL truncates the C string the mount helper / NFS client sees.
        assert_eq!(agent_workspace_path("a\0b"), None);
        assert_eq!(
            workflow_workspace_path("v1.2.3"),
            Some("/workflow/v1.2.3".to_string())
        );
    }

    #[test]
    fn workspace_nfs_url_parses_and_rejects_traversal() {
        use parse_workspace_nfs_url as parse;
        assert_eq!(
            parse("nfs://127.0.0.1:2049/agent/ag-1"),
            Some(("127.0.0.1:2049".into(), "/agent/ag-1".into()))
        );
        // Trailing slashes are tolerated (never emitted by the producer).
        assert_eq!(
            parse("nfs://h:1/agent/ag-1/"),
            Some(("h:1".into(), "/agent/ag-1".into()))
        );
        // LEAF `..`: the sibling-workspace escape (host path `<root>/..`).
        for bad in [
            "nfs://h/agent/..",
            "nfs://h/agent/../",
            "nfs://h/agent/.",
            "nfs://h/agent/ag-1/..",
            "nfs://h/agent/ag-1/.",
        ] {
            assert_eq!(parse(bad), None, "leaf traversal: {bad}");
        }
        // INTERIOR `..` / `.` / empty segment: an unintended export mount.
        for bad in [
            "nfs://h/agent/../other",
            "nfs://h/agent/./ag-1",
            "nfs://h/agent//ag-1",
            "nfs://h//agent/ag-1",
        ] {
            assert_eq!(parse(bad), None, "interior traversal: {bad}");
        }
        // A one-segment path would mount the export ROOT (every workspace).
        for bad in ["nfs://h/agent", "nfs://h/agent/", "nfs://h/", "nfs://h"] {
            assert_eq!(parse(bad), None, "export root: {bad}");
        }
        // Address shapes: empty, option-looking (argument injection into
        // mount.nfs), whitespace/control, or a bare non-nfs scheme.
        for bad in [
            "nfs:///agent/ag-1",
            "nfs://-o/agent/ag-1",
            "nfs://h x/agent/ag-1",
            "nfs://h\0x/agent/ag-1",
            "http://h/agent/ag-1",
            "NFS://h/agent/ag-1",
        ] {
            assert_eq!(parse(bad), None, "address: {bad:?}");
        }
        // A NUL in the path truncates the C string the helper receives.
        assert_eq!(parse("nfs://h/agent/ag\0x"), None);
        // ENCODED dots are NOT decoded anywhere in the stack: `%2e%2e` is a
        // literal (contained) leaf, so it parses -- and the plan keeps it
        // under the mount root (see `agent_exec_workspace` containment).
        assert_eq!(
            parse("nfs://h/agent/%2e%2e"),
            Some(("h".into(), "/agent/%2e%2e".into()))
        );
    }

    /// The address guard on its own (the kubelet's `validate_plan` calls
    /// it for the node's fallback address too, where no URL parser runs):
    /// the four refusals are the same ones the URL parser applies.
    #[test]
    fn nfs_addr_guard_is_public_and_refuses_the_same_four_shapes() {
        assert!(valid_nfs_addr("10.0.0.1:2049"));
        assert!(valid_nfs_addr("anyhome"));
        assert!(
            valid_nfs_addr("[::1]:2049"),
            "brackets are not option-looking"
        );
        assert!(!valid_nfs_addr(""), "empty");
        assert!(!valid_nfs_addr("-o"), "option-looking: argument injection");
        assert!(!valid_nfs_addr("h x"), "whitespace splits the argv element");
        assert!(!valid_nfs_addr("h\nx"), "control byte");
        assert!(!valid_nfs_addr("h\0x"), "NUL truncates the C string");
    }

    #[test]
    fn export_path_guard_rejects_relative_and_dotted_segments() {
        assert!(valid_export_path("/agent/ag-1"));
        assert!(valid_export_path("/pod/default/p-1"));
        for bad in [
            "agent/ag-1",
            "/agent//ag-1",
            "/agent/../ag-1",
            "/agent/./ag-1",
            "/agent/ag-1/..",
            "/agent/ag-1/.",
            "/",
            "",
            "/agent/ag\0x",
        ] {
            assert!(!valid_export_path(bad), "accepted {bad:?}");
        }
    }

    #[test]
    fn nfs_url_shape() {
        assert_eq!(
            workspace_nfs_url("10.0.0.5:2049", "/agent/agent-1"),
            "nfs://10.0.0.5:2049/agent/agent-1"
        );
        assert_eq!(
            workspace_nfs_url("anyhome.default.svc:2049", "/workflow/wf-1"),
            "nfs://anyhome.default.svc:2049/workflow/wf-1"
        );
    }

    #[test]
    fn pod_workspace_path_happy_path() {
        assert_eq!(
            pod_workspace_path("default", "p-1"),
            Some("/pod/default/p-1".to_string())
        );
        assert_eq!(
            pod_workspace_path("team-a", "web-abc"),
            Some("/pod/team-a/web-abc".to_string())
        );
    }

    #[test]
    fn pod_workspace_path_rejects_bad_parts() {
        assert_eq!(pod_workspace_path("", "p"), None);
        assert_eq!(pod_workspace_path("ns", ""), None);
        // `workflow` is a LEGAL namespace: the /pod root keeps it disjoint
        // from /workflow/<id> (the reason the literal /<ns>/<name> layout
        // was rejected, Q43).
        assert_eq!(
            pod_workspace_path("workflow", "wf"),
            Some("/pod/workflow/wf".to_string())
        );
        assert_eq!(pod_workspace_path("a/b", "p"), None);
        assert_eq!(pod_workspace_path("ns", "p/q"), None);
    }

    #[test]
    fn anyhome_mode_spellings() {
        assert_eq!(parse_anyhome_mode("rw"), Some(AnyhomeMode::Rw));
        assert_eq!(parse_anyhome_mode("true"), Some(AnyhomeMode::Rw));
        assert_eq!(parse_anyhome_mode("ro"), Some(AnyhomeMode::Ro));
        assert_eq!(parse_anyhome_mode("false"), Some(AnyhomeMode::Off));
        for bad in ["banana", "", "RW", "True", "read-only"] {
            assert_eq!(parse_anyhome_mode(bad), None, "mode {bad:?}");
        }
    }

    #[test]
    fn mounts_happy_path() {
        let mounts = parse_anyhome_mounts("/team/shared:/shared:ro,/cache:/cache").unwrap();
        assert_eq!(
            mounts,
            vec![
                AnyhomeMount {
                    server_path: "/team/shared".into(),
                    container_path: "/shared".into(),
                    read_only: true,
                },
                AnyhomeMount {
                    server_path: "/cache".into(),
                    container_path: "/cache".into(),
                    read_only: false,
                },
            ]
        );
        // Explicit :rw == absent mode.
        assert!(!parse_anyhome_mounts("/a:/a:rw").unwrap()[0].read_only);
    }

    #[test]
    fn mounts_empty_value_is_inert() {
        assert_eq!(parse_anyhome_mounts("").unwrap(), Vec::new());
    }

    #[test]
    fn mounts_reject_relative_and_traversal() {
        for bad in [
            "team/shared:/s", // relative server path
            "/s:s",           // relative container path
            "/../etc:/e",     // .. server segment
            "/s:/../e",       // .. container segment
            "/a/./b:/s",      // . server segment
            "/a//b:/s",       // empty server segment
            "/a:/s//x",       // empty container segment
            "/a:/s:banana",   // bad mode field
            "/a",             // missing container half
            "/a:/s:/x",       // four fields
            "/a:/s,",         // empty trailing segment
        ] {
            assert!(parse_anyhome_mounts(bad).is_err(), "value {bad:?}");
        }
    }

    #[test]
    fn mounts_dedupe_by_container_path_first_wins() {
        // A malformed segment is REJECTED before dedup ever runs -- errors
        // beat silently dropping.
        assert!(parse_anyhome_mounts("/one:/x:ro,/two:/x:/x:/nope").is_err());
        // Well-formed duplicate mount path: first wins, no error.
        let mounts = parse_anyhome_mounts("/one:/x:ro,/two:/x").unwrap();
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].server_path, "/one");
        // Same server path at two mount paths is fine (two volumes).
        let mounts = parse_anyhome_mounts("/s:/a,/s:/b").unwrap();
        assert_eq!(mounts.len(), 2);
    }

    #[test]
    fn mount_volume_names_are_deterministic_dns_labels() {
        assert_eq!(anyhome_mount_volume_name("/shared"), "anyhome-shared");
        assert_eq!(
            anyhome_mount_volume_name("/team/Shared_Data"),
            "anyhome-team-shared-data"
        );
        let long = format!("/{}", "x".repeat(200));
        let name = anyhome_mount_volume_name(&long);
        assert_eq!(name.len(), 63);
        assert!(name.starts_with("anyhome-"));
        // ASCII-only mapping: slicing at 63 bytes cannot split a char.
        assert!(name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'));
    }

    #[test]
    fn nfs_url_composes_with_workspace_paths() {
        let path = agent_workspace_path("agent-1").expect("valid id");
        assert_eq!(
            workspace_nfs_url("127.0.0.1:2049", &path),
            "nfs://127.0.0.1:2049/agent/agent-1"
        );
    }
}
