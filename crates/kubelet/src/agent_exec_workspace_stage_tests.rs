//! The workspace STAGE (`agent_exec_workspace.rs`) over a NODE-LOCAL plan
//! and over an NFS plan whose `mount.nfs` is a FAKE script (never a real
//! mount): the happy paths, the mount failures, the plan re-validation, the
//! mount-reuse SOURCE check and the scaffold's symlink containment. The
//! hang / killed-helper quarantine cases live in `quarantine_tests`.

use std::os::unix::fs::symlink;
use std::time::{Duration, Instant};

use super::test_util::{
    fake_mount, phase_of, recorded, set_mounts_table, temp_dir, valid_plan, WAIT,
};
use super::*;

/// Node-local happy path: the scaffold (four dirs + the skills bridge)
/// exists afterwards, the stage returns the host dir, and `prompt.md`
/// presence is reported by the worker.
#[tokio::test]
async fn a_local_stage_scaffolds_the_workspace_on_the_worker() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let data = temp_dir("local-ok");
    let plan = valid_plan(&data, None, "", "ag-1");
    let staged = stage_workspace(&plan, &default_mount_bin(), Duration::from_secs(5))
        .await
        .expect("a local stage completes");
    assert_eq!(staged.host, data.join("agent-ws/ag-1"));
    assert_eq!(staged.prompt_file, None);
    for sub in ["skills", "tools", "mem", ".opencoder"] {
        assert!(staged.host.join(sub).is_dir(), "{sub}");
    }
    let bridge = std::fs::read_link(staged.host.join(".opencoder/skills")).unwrap();
    assert_eq!(bridge.display().to_string(), "../skills");
    // A planted prompt is reported on the second stage (idempotent scaffold).
    std::fs::write(staged.host.join("prompt.md"), "do it").unwrap();
    let again = stage_workspace(&plan, &default_mount_bin(), Duration::from_secs(5))
        .await
        .expect("idempotent");
    assert_eq!(again.prompt_file, Some(staged.host.join("prompt.md")));
    std::fs::remove_dir_all(&data).unwrap();
}

/// NFS plan, fake `mount.nfs` succeeding without mounting anything: the
/// root is not a mountpoint -> `Mount` -> the helper is invoked with the
/// PARENT export and the root, then the scaffold runs on `<root>/<leaf>`.
#[tokio::test]
async fn an_nfs_stage_mounts_the_parent_export_then_scaffolds_the_leaf() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let data = temp_dir("nfs-ok");
    let bin = fake_mount("nfs-ok", "exit 0");
    let plan = valid_plan(&data, Some("10.0.0.1:2049"), "/agent/sub", "ag-1");
    let staged = stage_workspace(&plan, &bin, Duration::from_secs(5))
        .await
        .expect("the fake mount succeeds");
    assert_eq!(staged.host, data.join("agent-ws/nfs-10.0.0.1_2049/sub"));
    // `mount.nfs -o <opts> <host:export> <dir>` (`nfs_mount::mount_nfs`;
    // the port travels in the options, never in the source): the PARENT
    // export is what gets mounted, at the per-address ROOT -- never the leaf.
    let args = recorded(&bin);
    assert_eq!(args.len(), 4, "mount.nfs argv: {args:?}");
    assert_eq!(args[0], "-o");
    assert_eq!(args[2], "10.0.0.1:/agent", "the parent export");
    assert_eq!(args[3], plan.key.display().to_string(), "the mount root");
    assert_eq!(staged.key, plan.key, "the stage names its isolation key");
    assert!(
        staged.host.join("skills").is_dir(),
        "the leaf was scaffolded"
    );
    std::fs::remove_dir_all(&data).unwrap();
}

/// A mount that keeps failing on a NON-transient error is terminal
/// `WorkspaceMountFailed` (after the bounded retries); a transient one
/// (`Stale file handle`: the server is settling) is Pending
/// `WorkspaceIOTransient` -- retryable, nothing quarantined.
#[tokio::test]
async fn mount_failures_split_into_terminal_and_transient() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let data = temp_dir("nfs-bad");
    let bin = fake_mount(
        "nfs-bad",
        "echo 'mount.nfs: access denied by server' >&2\nexit 32",
    );
    let plan = valid_plan(&data, Some("10.0.0.1:9"), "/agent/ag-1", "ag-1");
    let started = Instant::now();
    let out = stage_workspace(&plan, &bin, WAIT)
        .await
        .expect_err("the mount fails");
    assert_eq!(
        phase_of(out.pending(&plan.key)),
        (objs::PHASE_FAILED, "WorkspaceMountFailed".to_string())
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "bounded retries"
    );
    assert!(!recorded(&bin).is_empty());
    assert!(
        sbx_io::refusal_for(&plan.key).is_none(),
        "nothing quarantined"
    );

    let data2 = temp_dir("nfs-stale");
    let bin2 = fake_mount(
        "nfs-stale",
        "echo 'mount.nfs: Stale file handle' >&2\nexit 32",
    );
    let plan2 = valid_plan(&data2, Some("10.0.0.2:9"), "/agent/ag-1", "ag-1");
    let out = stage_workspace(&plan2, &bin2, WAIT)
        .await
        .expect_err("the mount fails");
    assert_eq!(
        phase_of(out.pending(&plan2.key)),
        (objs::PHASE_PENDING, "WorkspaceIOTransient".to_string())
    );
    assert!(
        sbx_io::refusal_for(&plan2.key).is_none(),
        "nothing quarantined"
    );
    let _ = std::fs::remove_dir_all(&data);
    let _ = std::fs::remove_dir_all(&data2);
}

/// The stage re-validates FIRST: a hand-built plan whose host path escapes
/// the root is refused before any lease, worker, mkdir or helper runs.
#[tokio::test]
async fn the_stage_refuses_an_escaping_plan_before_any_io() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let data = temp_dir("plan-escape");
    let bin = fake_mount("plan-escape", "exit 0");
    let plan = valid_plan(&data, Some("10.0.0.9:2049"), "/agent/ag-1", "ag-1");
    let mut escaped = plan.clone();
    escaped.host = escaped.root.join("..");
    let out = stage_workspace(&escaped, &bin, Duration::from_secs(1))
        .await
        .expect_err("refused");
    assert_eq!(
        phase_of(out.pending(&plan.key)),
        (objs::PHASE_FAILED, "WorkspaceSourceInvalid".to_string())
    );
    assert!(
        !plan.root.exists(),
        "no root mkdir happened for an invalid plan"
    );
    assert!(recorded(&bin).is_empty(), "no helper ran");
    assert!(
        sbx_io::refusal_for(&plan.key).is_none(),
        "an invalid plan holds no lease"
    );
    let _ = std::fs::remove_dir_all(&data);
}

/// The node's fallback address reaches the plan without a URL parser, so
/// the stage's re-validation is the LAST word on it: an option-looking
/// address (argument injection into `mount.nfs`) parses into a plan but is
/// refused by the stage -- terminal `WorkspaceSourceInvalid`, before any
/// lease, root mkdir or helper, exactly like an escaping host path.
#[tokio::test]
async fn the_stage_refuses_an_invalid_address_before_any_io() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let data = temp_dir("bad-addr");
    let bin = fake_mount("bad-addr", "exit 0");
    let plan = valid_plan(&data, Some("10.0.0.8:2049"), "/agent/ag-1", "ag-1");
    for bad in ["-o", "--bind", "h x", ""] {
        let mut plan = plan.clone();
        plan.nfs.as_mut().unwrap().addr = bad.to_string();
        let out = stage_workspace(&plan, &bin, Duration::from_secs(1))
            .await
            .expect_err("refused");
        assert_eq!(
            phase_of(out.pending(&plan.key)),
            (objs::PHASE_FAILED, "WorkspaceSourceInvalid".to_string()),
            "addr {bad:?}"
        );
    }
    assert!(
        !plan.root.exists(),
        "no root mkdir happened for an invalid address"
    );
    assert!(recorded(&bin).is_empty(), "no helper ran");
    assert!(
        sbx_io::refusal_for(&plan.key).is_none(),
        "an invalid plan holds no lease"
    );
    let _ = std::fs::remove_dir_all(&data);
}

/// THE mount-reuse source check, through the stage: a root whose mount
/// line names ANOTHER source (another server, a stacked foreign mount on
/// top of ours) is terminal `WorkspaceMountFailed` -- never Reuse (the
/// scaffold would run on another server's export), never Recover (the
/// mount is not ours to unmount), no helper at all, no scaffold below it.
#[tokio::test]
async fn a_foreign_source_at_the_root_is_terminal_and_never_reused() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let data = temp_dir("foreign-src");
    let bin = fake_mount("foreign-src", "exit 0");
    let plan = valid_plan(&data, Some("10.0.0.6:2049"), "/agent/ag-1", "ag-1");
    let root = plan.key.display().to_string();
    let expected = format!("10.0.0.6:/agent {root} nfs rw,vers=3 0 0\n");
    let line = |body: &str| format!("{}\n", body.replace("{root}", &root));
    // Ours underneath, a foreign mount stacked on top: the TOP line wins.
    let stacked = format!("{expected}10.0.0.9:/x {root} nfs rw 0 0\n");
    for (found, text) in [
        ("10.0.0.9:/agent", line("10.0.0.9:/agent {root} nfs rw 0 0")),
        (
            "10.0.0.6:/workflow",
            line("10.0.0.6:/workflow {root} nfs rw 0 0"),
        ),
        ("10.0.0.9:/x", stacked),
        ("tmpfs", line("tmpfs {root} tmpfs rw 0 0")),
    ] {
        set_mounts_table(&plan.key, &text);
        let out = stage_workspace(&plan, &bin, WAIT)
            .await
            .expect_err("a foreign source is terminal");
        assert_eq!(
            phase_of(out.pending(&plan.key)),
            (objs::PHASE_FAILED, "WorkspaceMountFailed".to_string()),
            "found {found:?}"
        );
        let msg = format!("{out:?}");
        assert!(
            msg.contains(found) && msg.contains("10.0.0.6:/agent"),
            "the verdict names the found AND the expected source: {msg}"
        );
        assert!(
            recorded(&bin).is_empty(),
            "no mount.nfs, no umount: not ours"
        );
        assert!(!plan.host.exists(), "no scaffold below a foreign mount");
        assert!(
            sbx_io::refusal_for(&plan.key).is_none(),
            "terminal, not quarantined"
        );
    }
    let _ = std::fs::remove_dir_all(&data);
}

/// The other side of the source check: a root mounted from EXACTLY this
/// workspace's `addr:/parent` and live is Reuse -- no helper (the pinned
/// mount survives), the scaffold runs on `<root>/<leaf>` like after a Mount.
#[tokio::test]
async fn a_root_mounted_from_the_expected_source_is_reused_without_a_helper() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let data = temp_dir("reuse-src");
    let bin = fake_mount("reuse-src", "exit 0");
    let plan = valid_plan(&data, Some("10.0.0.7:2049"), "/agent/ag-1", "ag-1");
    let root = plan.key.display().to_string();
    // The port travels in the options, never in the source (`mount_source`).
    set_mounts_table(
        &plan.key,
        &format!("10.0.0.7:/agent {root} nfs rw,vers=3,tcp,port=2049 0 0\n"),
    );
    let staged = stage_workspace(&plan, &bin, WAIT)
        .await
        .expect("a live mount of the expected source is reused");
    assert!(recorded(&bin).is_empty(), "no helper on Reuse");
    assert_eq!(staged.host, plan.host);
    assert_eq!(staged.key, plan.key);
    assert!(
        staged.host.join("skills").is_dir(),
        "the scaffold ran on the reused root"
    );
    assert!(sbx_io::refusal_for(&plan.key).is_none());
    let _ = std::fs::remove_dir_all(&data);
}

/// Scaffold containment: the workspace content is tenant-controlled, so a
/// planted link where the scaffold CREATES is refused by `lstat` -- a
/// `.opencoder -> <outside>` link (live or dangling) and a host dir that is
/// itself a link. Terminal `WorkspacePrepareFailed`; the link's target is
/// never touched (no `skills/` lands inside the outside tree); nothing is
/// quarantined (a planted link is deterministic, not a hang).
#[tokio::test]
async fn a_planted_opencoder_symlink_is_refused_and_its_target_untouched() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    // Node-local: the per-Agent dir itself is a link to an outside tree.
    let data = temp_dir("symlink-host");
    let outside = temp_dir("symlink-host-outside");
    let plan = valid_plan(&data, None, "", "ag-1");
    std::fs::create_dir_all(data.join("agent-ws")).unwrap();
    symlink(&outside, &plan.host).unwrap();
    let out = stage_workspace(&plan, &default_mount_bin(), WAIT)
        .await
        .expect_err("a linked host dir is refused");
    assert_eq!(
        phase_of(out.pending(&plan.key)),
        (objs::PHASE_FAILED, "WorkspacePrepareFailed".to_string())
    );
    assert_eq!(
        std::fs::read_dir(&outside).unwrap().count(),
        0,
        "nothing was created through the link"
    );
    assert!(
        std::fs::symlink_metadata(&plan.host)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the link is left as found"
    );
    assert!(sbx_io::refusal_for(&plan.key).is_none(), "deterministic");
    let _ = std::fs::remove_dir_all(&data);
    let _ = std::fs::remove_dir_all(&outside);

    // NFS plan: `.opencoder` inside the leaf is a link to an outside tree,
    // then a DANGLING one (lstat sees both; stat would miss the second).
    let data = temp_dir("symlink-oc");
    let outside = temp_dir("symlink-oc-outside");
    let dangling = data.join("nowhere");
    for (i, target) in [outside.clone(), dangling].into_iter().enumerate() {
        // A fresh LEAF (the export's last segment) per case; case 0's link stays.
        let plan = valid_plan(
            &data,
            Some("10.0.0.5:2049"),
            &format!("/agent/ag-{i}"),
            "ag-1",
        );
        std::fs::create_dir_all(&plan.host).unwrap();
        symlink(&target, plan.host.join(".opencoder")).unwrap();
        let bin = fake_mount("symlink-oc", "exit 0");
        let out = stage_workspace(&plan, &bin, WAIT)
            .await
            .expect_err("a linked .opencoder is refused");
        assert_eq!(
            phase_of(out.pending(&plan.key)),
            (objs::PHASE_FAILED, "WorkspacePrepareFailed".to_string()),
            "target {target:?}"
        );
        assert!(
            std::fs::symlink_metadata(outside.join("skills")).is_err(),
            "case {i}: the bridge never landed inside the outside tree"
        );
        assert_eq!(
            std::fs::read_dir(&outside).unwrap().count(),
            0,
            "case {i}: the outside tree is untouched"
        );
        assert!(
            std::fs::symlink_metadata(plan.host.join(".opencoder"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "case {i}: the planted link is left as found"
        );
        // The three content dirs precede `.opencoder` in the scaffold; the
        // stage stops at the link, after exactly one (fake) mount.
        assert_eq!(
            recorded(&bin).len(),
            4,
            "case {i}: one mount.nfs before the scaffold"
        );
        assert!(
            sbx_io::refusal_for(&plan.key).is_none(),
            "case {i}: deterministic"
        );
    }
    let _ = std::fs::remove_dir_all(&data);
    let _ = std::fs::remove_dir_all(&outside);
}

/// `prompt.md` is a prompt file ONLY as a regular file: a symlink (even to
/// a regular file), a directory or nothing at all is "no prompt"; a planted
/// link never makes the stage follow it.
#[tokio::test]
async fn prompt_md_is_a_prompt_file_only_as_a_regular_file() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let data = temp_dir("prompt-md");
    let plan = valid_plan(&data, None, "", "ag-1");
    let bin = default_mount_bin();
    let staged = stage_workspace(&plan, &bin, WAIT)
        .await
        .expect("scaffolded");
    assert_eq!(staged.prompt_file, None, "absent");
    let prompt = plan.host.join("prompt.md");
    let real = data.join("real-prompt.md");
    std::fs::write(&real, "do it").unwrap();
    symlink(&real, &prompt).unwrap();
    let staged = stage_workspace(&plan, &bin, WAIT)
        .await
        .expect("a link is not an error, just not a prompt");
    assert_eq!(
        staged.prompt_file, None,
        "a symlink to a regular file is no prompt"
    );
    std::fs::remove_file(&prompt).unwrap();
    std::fs::create_dir(&prompt).unwrap();
    let staged = stage_workspace(&plan, &bin, WAIT)
        .await
        .expect("a directory is not an error either");
    assert_eq!(staged.prompt_file, None, "a directory is no prompt");
    std::fs::remove_dir(&prompt).unwrap();
    std::fs::write(&prompt, "do it").unwrap();
    let staged = stage_workspace(&plan, &bin, WAIT)
        .await
        .expect("a regular file");
    assert_eq!(
        staged.prompt_file,
        Some(prompt.clone()),
        "a regular file is the prompt"
    );
    std::fs::remove_dir_all(&data).unwrap();
}
