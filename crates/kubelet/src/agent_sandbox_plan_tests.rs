//! H2/H4 (C14) pure planner cases for `agent_sandbox_plan.rs` plus the
//! dir sweep of `agent_sandbox.rs` (file size limit; the `gpu_tests.rs`
//! precedent). Temp dirs are pid-scoped and removed at the end.

use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::time::Duration;

use serde_json::json;

use super::*;
use crate::agent_sandbox::{prepare_sandbox_dirs, remove_attempt_dirs, sweep_stale_attempt_dirs};

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("ip-sbx-plan-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// H2 (C14): 500 ms doubling per consecutive failure, capped at 5 min;
/// the curve is monotonic and `0` failures behaves like the first one.
#[test]
fn retry_delay_doubles_from_500ms_to_a_5min_cap() {
    assert_eq!(retry_delay(1), Duration::from_millis(500));
    assert_eq!(retry_delay(2), Duration::from_secs(1));
    assert_eq!(retry_delay(3), Duration::from_secs(2));
    assert_eq!(retry_delay(4), Duration::from_secs(4));
    assert_eq!(retry_delay(7), Duration::from_secs(32));
    assert_eq!(retry_delay(10), Duration::from_secs(256), "still doubling");
    assert_eq!(retry_delay(11), Duration::from_secs(300), "capped");
    assert_eq!(retry_delay(u32::MAX), Duration::from_secs(300));
    assert_eq!(retry_delay(0), Duration::from_millis(500));
    let mut prev = Duration::ZERO;
    for n in 1..40 {
        let d = retry_delay(n);
        assert!(d >= prev, "monotonic at {n}");
        assert!(d <= Duration::from_secs(300));
        prev = d;
    }
}

/// H4 (C14): the dir layout matches `prepare_sandbox_dirs` and the id
/// goes through the same sanitize rules as the engine socket name.
#[test]
fn attempt_dir_is_sanitized_and_matches_prepare() {
    let base = Path::new("/data");
    assert_eq!(
        attempt_dir(base, "ag-1-ab12"),
        Path::new("/data/agent-sandbox/ag-1-ab12")
    );
    assert_eq!(
        attempt_dir(base, "a/b c"),
        Path::new("/data/agent-sandbox/a-b-c")
    );
    let (subdirs, dir) = attempt_cleanup_paths(base, "x");
    assert_eq!(
        subdirs,
        vec![
            Path::new("/data/agent-sandbox/x/rootfs"),
            Path::new("/data/agent-sandbox/x/scratch")
        ]
    );
    assert_eq!(dir, Path::new("/data/agent-sandbox/x"));
    // prepare_sandbox_dirs builds exactly the planned tree.
    let data = temp_dir("layout");
    let (rootfs, scratch) = prepare_sandbox_dirs(&data, "ag-1").unwrap();
    let (subdirs, dir) = attempt_cleanup_paths(&data, "ag-1");
    assert_eq!((rootfs, scratch), (subdirs[0].clone(), subdirs[1].clone()));
    assert!(dir.is_dir());
    std::fs::remove_dir_all(&data).unwrap();
}

/// H4 (C14): everything found without a live socket is stale (sorted,
/// deduplicated); live ids are kept; an empty found list plans nothing.
#[test]
fn stale_attempt_dirs_plan_keeps_only_live_sockets() {
    let found = vec![
        "c".to_string(),
        "a".to_string(),
        "b".to_string(),
        "a".to_string(),
    ];
    let live = vec!["b".to_string(), "not-found".to_string()];
    assert_eq!(stale_attempt_dirs(&found, &live), vec!["a", "c"]);
    assert!(stale_attempt_dirs(&[], &["x".to_string()]).is_empty());
    assert_eq!(
        stale_attempt_dirs(&found, &[]),
        vec!["a", "b", "c"],
        "nothing live: everything is stale, deduplicated"
    );
    let all = vec!["a".to_string(), "b".to_string(), "c".to_string()];
    assert!(stale_attempt_dirs(&all, &all).is_empty());
}

/// H4 (C14): the sweep removes attempt dirs whose `<id>.sock` is absent
/// (and whatever the previous kubelet staged in them), keeps the ones
/// whose socket still has a listening engine, ignores plain files, and is
/// idempotent.
#[test]
fn sweep_removes_only_attempt_dirs_without_a_socket() {
    let data = temp_dir("sweep");
    for id in ["gone-1", "gone-2", "live-1"] {
        prepare_sandbox_dirs(&data, id).unwrap();
        let (rootfs, _) = prepare_sandbox_dirs(&data, id).unwrap();
        std::fs::write(rootfs.join("runner"), b"staged").unwrap();
    }
    let root = data.join(AGENT_SANDBOX_DIR);
    std::fs::write(root.join("stray-file"), b"x").unwrap();
    let socks = crate::engine::launch::engine_dir(&data);
    std::fs::create_dir_all(&socks).unwrap();
    let engine = UnixListener::bind(socks.join("live-1.sock")).unwrap();
    assert_eq!(sweep_stale_attempt_dirs(&data), 2);
    assert!(!root.join("gone-1").exists());
    assert!(!root.join("gone-2").exists());
    assert!(
        root.join("live-1/rootfs/runner").is_file(),
        "live attempt untouched"
    );
    assert!(
        root.join("stray-file").is_file(),
        "non-dirs are not attempt dirs"
    );
    assert_eq!(sweep_stale_attempt_dirs(&data), 0, "idempotent");
    // No sandbox ever ran here: nothing to do, no error.
    assert_eq!(sweep_stale_attempt_dirs(&data.join("elsewhere")), 0);
    drop(engine);
    std::fs::remove_dir_all(&data).unwrap();
}

/// H4 (C14) bug-sweep: liveness is a connect probe, not `Path::exists()`.
/// A socket file that outlived its engine (SIGKILLed engine: its exit
/// unlink never ran; here modeled by a bound listener that is dropped,
/// which leaves the file answering ECONNREFUSED) and a plain file at the
/// socket path are both STALE -- the old exists() check kept them (and
/// their staged rootfs) forever. A listening engine is still kept, and
/// the moment it is gone the next sweep collects its attempt dir too.
#[test]
fn sweep_removes_attempts_whose_socket_file_outlived_its_engine() {
    let data = temp_dir("sweep-dead-sock");
    for id in ["dead-1", "dead-2", "live-1"] {
        prepare_sandbox_dirs(&data, id).unwrap();
    }
    let root = data.join(AGENT_SANDBOX_DIR);
    let socks = crate::engine::launch::engine_dir(&data);
    std::fs::create_dir_all(&socks).unwrap();
    // dead-1: a real socket inode nobody listens on any more.
    drop(UnixListener::bind(socks.join("dead-1.sock")).unwrap());
    assert!(
        socks.join("dead-1.sock").exists(),
        "the stale file is still there"
    );
    // dead-2: not even a socket -- the exists() check's false positive.
    std::fs::write(socks.join("dead-2.sock"), b"").unwrap();
    // live-1: a listening engine (its `serve` loop is the accept side).
    let engine = UnixListener::bind(socks.join("live-1.sock")).unwrap();

    assert_eq!(
        sweep_stale_attempt_dirs(&data),
        2,
        "both dead sockets are stale"
    );
    assert!(!root.join("dead-1").exists(), "ECONNREFUSED socket swept");
    assert!(
        !root.join("dead-2").exists(),
        "plain file at the socket path swept"
    );
    assert!(
        root.join("live-1").is_dir(),
        "a listening engine keeps its attempt"
    );
    assert!(
        socks.join("dead-1.sock").exists(),
        "the sweep reclaims attempt dirs, not socket files"
    );

    // The engine exits without unlinking (crash): the next sweep catches up.
    drop(engine);
    assert_eq!(sweep_stale_attempt_dirs(&data), 1);
    assert!(!root.join("live-1").exists());
    std::fs::remove_dir_all(&data).unwrap();
}

/// H4 (C14): the probe answers exactly like `engine::server::serve`'s own
/// pre-bind check -- live iff a connect succeeds.
#[test]
fn engine_socket_liveness_is_a_connect_probe_not_an_exists_check() {
    use crate::agent_sandbox::engine_socket_is_live;
    let data = temp_dir("sock-live");
    let socks = crate::engine::launch::engine_dir(&data);
    std::fs::create_dir_all(&socks).unwrap();
    let absent = socks.join("absent.sock");
    assert!(!engine_socket_is_live(&absent), "ENOENT: stale");

    let plain = socks.join("plain.sock");
    std::fs::write(&plain, b"").unwrap();
    assert!(plain.exists());
    assert!(!engine_socket_is_live(&plain), "a file is not a listener");

    let live = socks.join("live.sock");
    let engine = UnixListener::bind(&live).unwrap();
    assert!(engine_socket_is_live(&live), "a listening engine is live");
    assert!(
        engine.local_addr().is_ok(),
        "the probe did not disturb the listener"
    );

    drop(engine);
    assert!(
        live.exists(),
        "dropping a listener keeps the file, like a crashed engine"
    );
    assert!(!engine_socket_is_live(&live), "ECONNREFUSED: stale");
    std::fs::remove_dir_all(&data).unwrap();
}

/// H4 (C14): `remove_attempt_dirs` deletes rootfs/scratch recursively and
/// the attempt dir only once empty; a sibling parked next to them keeps
/// the parent (reported as "not fully removed", never an error).
#[test]
fn remove_attempt_dirs_keeps_unknown_siblings() {
    let data = temp_dir("remove");
    prepare_sandbox_dirs(&data, "ag-1").unwrap();
    let (rootfs, scratch) = prepare_sandbox_dirs(&data, "ag-1").unwrap();
    std::fs::create_dir_all(rootfs.join("runner")).unwrap();
    std::fs::write(rootfs.join("runner").join("bin"), b"x").unwrap();
    std::fs::write(scratch.join("note"), b"x").unwrap();
    assert!(remove_attempt_dirs(&data, "ag-1"));
    assert!(!data.join(AGENT_SANDBOX_DIR).join("ag-1").exists());
    // Unknown sibling: the parent survives, rootfs/scratch still go.
    prepare_sandbox_dirs(&data, "ag-2").unwrap();
    std::fs::write(
        data.join(AGENT_SANDBOX_DIR).join("ag-2").join("ops"),
        b"keep",
    )
    .unwrap();
    assert!(
        !remove_attempt_dirs(&data, "ag-2"),
        "parent kept for the sibling"
    );
    let (subdirs, _) = attempt_cleanup_paths(&data, "ag-2");
    assert!(subdirs.iter().all(|p| !p.exists()));
    assert!(data
        .join(AGENT_SANDBOX_DIR)
        .join("ag-2")
        .join("ops")
        .is_file());
    // Absent attempt: a no-op that reports success.
    assert!(remove_attempt_dirs(&data, "never-ran"));
    std::fs::remove_dir_all(&data).unwrap();
}

/// H2 (C14): `pending_reason` reads the Ready condition of a Pending
/// body and refuses every other shape.
#[test]
fn pending_reason_reads_only_pending_ready_bodies() {
    let pending = objs::status_patch(
        objs::PHASE_PENDING,
        &[objs::condition(
            objs::COND_READY,
            "False",
            "SandboxUnavailable",
            "x",
        )],
    );
    assert_eq!(pending_reason(&pending), Some("SandboxUnavailable"));
    let failed = objs::status_patch(
        objs::PHASE_FAILED,
        &[objs::condition(
            objs::COND_READY,
            "False",
            "RunnerFailed",
            "x",
        )],
    );
    assert_eq!(pending_reason(&failed), None);
    assert_eq!(pending_reason(&json!({})), None);
    assert_eq!(
        pending_reason(&json!({"status": {"phase": "Pending"}})),
        None
    );
}

/// Q63 runner staging copies ONLY the runner file (the ELF loader /
/// `DT_NEEDED` closure is separate), never the override's whole parent
/// dir: an override pointing into `/usr/local/bin` or `target/debug` must
/// not drag unrelated files/subdirs into the sandbox.
#[test]
fn runner_staging_copies_only_the_runner_file() {
    let src = temp_dir("runner-src");
    std::fs::create_dir_all(src.join("debug")).unwrap();
    std::fs::copy("/bin/true", src.join("agent-runner")).unwrap();
    std::fs::write(src.join("unrelated.txt"), b"must not ride along").unwrap();
    std::fs::write(src.join("debug/other"), b"nested junk").unwrap();
    let rootfs = temp_dir("runner-rootfs");
    std::fs::create_dir_all(&rootfs).unwrap();

    stage_runner_into_rootfs(&rootfs, &src.join("agent-runner")).unwrap();

    let runner = rootfs.join("runner/agent-runner");
    assert!(runner.is_file(), "the runner file itself is staged");
    assert_eq!(
        std::fs::read(&runner).unwrap(),
        std::fs::read(src.join("agent-runner")).unwrap()
    );
    assert!(
        !rootfs.join("runner/unrelated.txt").exists(),
        "sibling files must not be copied"
    );
    assert!(
        !rootfs.join("runner/debug").exists(),
        "sibling dirs must not be copied"
    );
    // Root-owned, read+exec, never writable by the sandbox uid.
    let mode = std::fs::metadata(&runner).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode, 0o555);
    // Idempotent: a second stage neither fails nor adds siblings.
    stage_runner_into_rootfs(&rootfs, &src.join("agent-runner")).unwrap();
    assert!(runner.is_file());
    assert!(!rootfs.join("runner/unrelated.txt").exists());
    assert!(!rootfs.join("runner/debug").exists());
    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(&rootfs);
}

/// Q63: a symlink planted at the staging destination is unlinked, never
/// followed — `fs::copy` would otherwise overwrite the host target.
#[test]
fn runner_staging_replaces_a_planted_destination_symlink() {
    let src = temp_dir("runner-sym-src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::copy("/bin/true", src.join("agent-runner")).unwrap();
    let rootfs = temp_dir("runner-sym-rootfs");
    std::fs::create_dir_all(rootfs.join("runner")).unwrap();
    let canary_dir = temp_dir("runner-canary");
    std::fs::create_dir_all(&canary_dir).unwrap();
    let host_file = canary_dir.join("host.txt");
    std::fs::write(&host_file, b"host-canary").unwrap();
    std::os::unix::fs::symlink(&host_file, rootfs.join("runner/agent-runner")).unwrap();

    stage_runner_into_rootfs(&rootfs, &src.join("agent-runner")).unwrap();

    assert_eq!(
        std::fs::read(&host_file).unwrap(),
        b"host-canary",
        "the host target was overwritten"
    );
    let meta = std::fs::symlink_metadata(rootfs.join("runner/agent-runner")).unwrap();
    assert!(meta.is_file() && !meta.file_type().is_symlink());
    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(&rootfs);
    let _ = std::fs::remove_dir_all(&canary_dir);
}
