//! Q63 `.init-pro` control-plane cases (file size limit; temp dirs are
//! pid-scoped and removed at the end): symlink/truncation attacks on the
//! node-owned policy, the non-root runner's reply surface, the no-follow
//! audit read, and the workspace chmod walk leaving the control dir closed.
#![cfg(test)]

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use api::agent_policy::{EffectivePolicy, SandboxLimits, ToolClass};

use super::*;

fn temp_ws(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ip-ws-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn policy_body() -> Vec<u8> {
    let eff = EffectivePolicy {
        tools: BTreeSet::from([ToolClass::Ordinary]),
        provider_operations: BTreeSet::new(),
        binds: Vec::new(),
        limits: SandboxLimits {
            cpu_millis: 500,
            memory_bytes: 268435456,
            pids_max: 64,
        },
        uid: 1000,
        gid: 1000,
    };
    serde_json::to_vec(&eff).unwrap()
}

fn mode_of_path(path: &std::path::Path) -> u32 {
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & 0o7777
}

/// The historical bug: a planted `policy.json` symlink redirects the node's
/// root `fs::write` to an arbitrary host file. remove + create_new must
/// unlink the symlink and write a fresh node-owned regular file; the host
/// canary must be byte-for-byte unchanged.
#[test]
fn policy_write_never_follows_a_planted_symlink() {
    let ws = temp_ws("policy-symlink");
    let canary = std::env::temp_dir().join(format!("ip-canary-{}", std::process::id()));
    std::fs::write(&canary, b"host-canary").unwrap();
    let dir = ws.join(".init-pro");
    std::fs::create_dir_all(&dir).unwrap();
    std::os::unix::fs::symlink(&canary, dir.join("policy.json")).unwrap();

    let path = prepare(&ws, &policy_body()).unwrap();

    assert_eq!(path, dir.join("policy.json"));
    assert_eq!(
        std::fs::read(&canary).unwrap(),
        b"host-canary",
        "host canary changed"
    );
    let meta = std::fs::symlink_metadata(&path).unwrap();
    assert!(is_real_file(&meta), "policy must be a real file");
    assert_eq!(mode_of(&meta), 0o644);
    assert_eq!(std::fs::read(&path).unwrap(), policy_body());
    let _ = std::fs::remove_file(&canary);
    let _ = std::fs::remove_dir_all(&ws);
}

/// A planted `.init-pro` symlink to a host dir is removed by NAME; the
/// node recreates a real dir and never writes into the host target.
#[test]
fn control_dir_symlink_is_removed_not_followed() {
    let ws = temp_ws("dir-symlink");
    let host_dir = std::env::temp_dir().join(format!("ip-hostdir-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&host_dir);
    std::fs::create_dir_all(&host_dir).unwrap();
    std::os::unix::fs::symlink(&host_dir, ws.join(".init-pro")).unwrap();

    let path = prepare(&ws, &policy_body()).unwrap();

    let meta = std::fs::symlink_metadata(ws.join(".init-pro")).unwrap();
    assert!(
        is_real_dir(&meta),
        "the link must be replaced by a real dir"
    );
    assert_eq!(mode_of(&meta), 0o755);
    assert!(
        !host_dir.join("policy.json").exists(),
        "host target was written"
    );
    assert!(path.is_file());
    let _ = std::fs::remove_dir_all(&host_dir);
    let _ = std::fs::remove_dir_all(&ws);
}

/// Legacy state: the pre-hardening chmod walk left `.init-pro` world-writable
/// (0777). It is closed in place to 0755 — never recursively deleted: the
/// operator's leftover entries stay, the known control entries are fixed
/// by name (a planted policy symlink is unlinked, never followed).
#[test]
fn legacy_world_writable_control_dir_is_closed_in_place() {
    let ws = temp_ws("legacy-0777");
    let canary = std::env::temp_dir().join(format!("ip-legacy-canary-{}", std::process::id()));
    std::fs::write(&canary, b"host-canary").unwrap();
    let dir = ws.join(".init-pro");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
    std::fs::write(dir.join("operator-notes.txt"), b"keep me").unwrap();
    std::os::unix::fs::symlink(&canary, dir.join("policy.json")).unwrap();

    prepare(&ws, &policy_body()).unwrap();

    assert_eq!(mode_of_path(&dir), 0o755);
    assert_eq!(
        std::fs::read(dir.join("operator-notes.txt")).unwrap(),
        b"keep me",
        "unknown entries are not recursively deleted"
    );
    assert_eq!(std::fs::read(&canary).unwrap(), b"host-canary");
    assert!(is_real_file(
        &std::fs::symlink_metadata(dir.join("policy.json")).unwrap()
    ));
    verify(&ws).unwrap();
    let _ = std::fs::remove_file(&canary);
    let _ = std::fs::remove_dir_all(&ws);
}

/// The non-root runner needs exactly one write: `reply.md` (and the audit
/// append). The control dir is node-owned `0755` (no create/rename/unlink
/// for uid 1000), while the two files are node-owned `0666` (writable by
/// uid 1000). The runner's own write shape (`fs::write` = O_TRUNC) works.
#[test]
fn non_root_runner_can_write_reply_and_audit() {
    let ws = temp_ws("reply");
    prepare(&ws, &policy_body()).unwrap();
    let dir = ws.join(".init-pro");
    assert_eq!(
        mode_of_path(&dir),
        0o755,
        "the control dir must not be world-writable"
    );
    for name in ["reply.md", "audit.jsonl"] {
        let p = dir.join(name);
        let meta = std::fs::symlink_metadata(&p).unwrap();
        assert!(is_real_file(&meta), "{name} must be a real file");
        assert_eq!(mode_of(&meta), 0o666, "{name} must be world-writable");
    }
    // A stale reply from a previous attempt is never observed.
    assert_eq!(std::fs::read(dir.join("reply.md")).unwrap(), b"");
    // The same syscall the runner makes (O_WRONLY|O_CREAT|O_TRUNC) lands.
    std::fs::write(dir.join("reply.md"), b"final assistant text").unwrap();
    assert_eq!(
        std::fs::read(dir.join("reply.md")).unwrap(),
        b"final assistant text"
    );
    let _ = std::fs::remove_dir_all(&ws);
}

/// A planted audit symlink is never read (no host disclosure, no FIFO
/// hang); the public advisory counter answers `None` for it.
#[test]
fn audit_read_never_follows_a_planted_symlink() {
    let ws = temp_ws("audit-symlink");
    prepare(&ws, &policy_body()).unwrap();
    let host = std::env::temp_dir().join(format!("ip-audit-canary-{}", std::process::id()));
    std::fs::write(&host, b"{\"type\":\"ActionDenied\",\"attempt\":\"ag-1\"}\n").unwrap();
    let audit = ws.join(".init-pro/audit.jsonl");
    std::fs::remove_file(&audit).unwrap();
    std::os::unix::fs::symlink(&host, &audit).unwrap();

    assert_eq!(read_control_file(&audit, 4096), None);
    assert_eq!(
        crate::agent_sandbox_plan::audit_denial_count(&ws, "ag-1"),
        None
    );
    let _ = std::fs::remove_file(&host);
    let _ = std::fs::remove_dir_all(&ws);
}

/// The advisory audit count still works on the node-owned regular file.
#[test]
fn audit_read_counts_denials_for_this_attempt() {
    let ws = temp_ws("audit-count");
    prepare(&ws, &policy_body()).unwrap();
    std::fs::write(
        ws.join(".init-pro/audit.jsonl"),
        concat!(
            r#"{"type":"ActionDenied","attempt":"ag-1"}"#,
            "\n",
            r#"{"type":"ActionDenied","attempt":"other"}"#,
            "\n",
        ),
    )
    .unwrap();
    assert_eq!(
        crate::agent_sandbox_plan::audit_denial_count(&ws, "ag-1"),
        Some(1)
    );
    let _ = std::fs::remove_dir_all(&ws);
}

/// The workspace chmod walk opens the designated writable surface but must
/// leave the node-owned control dir closed (and make the root sticky so
/// `.init-pro` itself cannot be renamed away by the sandbox uid).
#[test]
fn opening_the_workspace_keeps_the_control_dir_closed() {
    let ws = temp_ws("open-ws");
    prepare(&ws, &policy_body()).unwrap();
    std::fs::create_dir_all(ws.join("skills")).unwrap();
    crate::agent_sandbox::open_workspace_to_sandbox(&ws);
    assert_eq!(mode_of_path(&ws), 0o1777, "workspace root is sticky+0777");
    assert_eq!(
        mode_of_path(&ws.join(".init-pro")),
        0o755,
        "the chmod walk must not world-open .init-pro"
    );
    assert_eq!(mode_of_path(&ws.join("skills")), 0o777);
    // The post-walk verifier agrees the plane is intact.
    verify(&ws).unwrap();
    let _ = std::fs::remove_dir_all(&ws);
}

/// The host-side control plane and the in-container wire constants the
/// hardened runner is configured with (api `SANDBOX_*_FILE`) must name the
/// same files, or the runner would read a path the node never wrote. The
/// reply mirror name is the `agent-runner` binary's private `REPLY_FILE`
/// (`<workdir>/.init-pro/reply.md`), spelled out here on its behalf.
#[test]
fn control_file_names_agree_with_the_api_wire_constants() {
    assert_eq!(
        format!("/workspace/{INIT_PRO_DIR}/{POLICY_FILE}"),
        api::agent_policy::SANDBOX_POLICY_FILE
    );
    assert_eq!(
        format!("/workspace/{INIT_PRO_DIR}/{AUDIT_FILE}"),
        api::agent_policy::SANDBOX_AUDIT_FILE
    );
    assert_eq!(
        format!("/workspace/{INIT_PRO_DIR}/{REPLY_FILE}"),
        "/workspace/.init-pro/reply.md"
    );
}

/// A sandbox-grown audit is read as a bounded TAIL (the newest whole lines
/// only: no memory balloon, no UTF-8 failure on a mid-codepoint cut) and a
/// planted FIFO answers `None` without blocking the node (Q63
/// no-follow/nonblock read).
#[test]
fn control_read_is_bounded_and_never_blocks_on_a_fifo() {
    use nix::sys::stat::Mode;
    use nix::unistd::mkfifo;

    let ws = temp_ws("bounded");
    prepare(&ws, &policy_body()).unwrap();
    let audit = ws.join(".init-pro/audit.jsonl");
    let line = "{\"type\":\"ActionDenied\",\"attempt\":\"ag-1\"}\n";
    std::fs::write(&audit, line.repeat(20)).unwrap(); // 820 bytes
    let cut = read_control_file(&audit, 100).unwrap();
    assert!(cut.len() <= 100, "read past the bound: {}", cut.len());
    assert!(cut.starts_with('{'), "a partial first line is dropped");
    assert_eq!(
        cut.len() % line.len(),
        0,
        "only whole lines remain: {}",
        cut.len()
    );
    let expected = cut.len() / line.len();
    assert!(expected > 0 && expected < 20);
    assert_eq!(
        crate::agent_sandbox_plan::audit_denial_count(&ws, "ag-1"),
        Some(20),
        "the production counter reads its own bounded tail, not the 100-byte probe"
    );

    let fifo = ws.join(".init-pro/audit.jsonl");
    std::fs::remove_file(&fifo).unwrap();
    mkfifo(&fifo, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
    assert_eq!(read_control_file(&fifo, 4096), None, "a FIFO is never read");
    assert_eq!(
        crate::agent_sandbox_plan::audit_denial_count(&ws, "ag-1"),
        None
    );
    let _ = std::fs::remove_dir_all(&ws);
}

/// A missing workspace is materialized node-owned (the control dir is
/// created under it), so the first attempt on a fresh node never fails.
#[test]
fn prepare_materializes_a_missing_workspace() {
    let ws = std::env::temp_dir().join(format!("ip-ws-fresh-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&ws);
    let path = prepare(&ws, &policy_body()).unwrap();
    assert!(path.is_file());
    assert!(is_real_dir(&std::fs::symlink_metadata(&ws).unwrap()));
    let _ = std::fs::remove_dir_all(&ws);
}
