//! NFS volume mount/unmount for kubelet (T-anyhome, T4.3 Scope A, Q36).
//!
//! The `nfs` volume kind binds `host:/workflow/<wf>` (anyhome, Q36) into
//! the pod's per-uid volume tree. All execs go through [`run`], which
//! retries `ETXTBSY` ("Text file busy", os error 26): freshly written
//! fake binaries in tests (and, on some filesystems, real helpers) can
//! still be marked busy by the writer at first exec. Tests never mutate
//! the process env - they pass explicit fake-binary paths instead.
//!
//! D: every exec is a `tokio::process::Command` under [`MOUNT_TIMEOUT`]
//! with `kill_on_drop` -- a helper wedged on a dead NFS server is killed
//! and reported as `TimedOut`, and neither the wait nor the retry backoff
//! blocks a tokio worker (the callers are the volume sync / Agent exec
//! loops).

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How many times [`run`] retries a spawn that failed with `ETXTBSY`,
/// and how long it waits between attempts.
const EXEC_BUSY_ATTEMPTS: usize = 4;
const EXEC_BUSY_BACKOFF: Duration = Duration::from_millis(25);
/// D: budget for ONE helper exec. `mount.nfs` against a wedged server can
/// sit in the kernel for minutes; past this it is killed and the mount
/// reported as timed out (the caller's retry loop owns the next attempt).
pub(crate) const MOUNT_TIMEOUT: Duration = Duration::from_secs(30);

/// Mount a `server:path` export at `dir` with `bin` (prod: the bare
/// `mount.nfs` name so PATH lookup resolves; tests pass a fake script).
/// NFSv3 over TCP, no lock manager (anyhome serves none), same port for
/// the mount and NFS services when the server carries an explicit port.
pub async fn mount_nfs(bin: &Path, server: &str, path: &str, dir: &Path) -> Result<(), String> {
    mount_nfs_within(bin, server, path, dir, MOUNT_TIMEOUT).await
}

/// [`mount_nfs`] with an explicit per-helper budget: the unit-test seam
/// that keeps the workspace stage's timeout classifier pinned to the REAL
/// failure line a killed helper produces ([`spawn_error`] over
/// [`run_within`]) -- a wording drift cannot silently stop the root
/// quarantine (`agent_exec_workspace`).
pub(crate) async fn mount_nfs_within(
    bin: &Path,
    server: &str,
    path: &str,
    dir: &Path,
    budget: Duration,
) -> Result<(), String> {
    let args = mount_args(server, path, dir);
    let output = run_within(bin, &args, budget)
        .await
        .map_err(|e| spawn_error(bin, e))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(format!(
        "{} {server}:{path} -> {} failed ({}): {}",
        bin.display(),
        dir.display(),
        output.status,
        stderr.trim()
    ))
}

/// Unmount every mount found under `root` in `mounts_text` (the text of
/// `/proc/self/mounts`), deepest first, so nested binds die before their
/// parents. A failed umount aborts with the helper's stderr; the caller
/// (volume cleanup) must then LEAVE the tree in place - deleting through
/// a live NFS mount would destroy server-side anyhome files.
pub async fn unmount_under(bin: &Path, mounts_text: &str, root: &Path) -> Result<(), String> {
    for mp in mountpoints_under(mounts_text, root) {
        let args = vec![mp.display().to_string()];
        let output = run(bin, &args).await.map_err(|e| spawn_error(bin, e))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "{} {} failed ({}): {}",
                bin.display(),
                mp.display(),
                output.status,
                stderr.trim()
            ));
        }
    }
    Ok(())
}

/// True when `dir` is itself a mountpoint per the mounts text.
pub fn is_mountpoint(mounts_text: &str, dir: &Path) -> bool {
    mount_paths(mounts_text)
        .iter()
        .any(|mp| mp == &dir.to_path_buf())
}

/// The mount SOURCE (field 1, octal-unescaped: `host:/path` for an NFS
/// mount) of the TOP mount at `dir`; `None` when `dir` is not a mountpoint.
/// A stacked mountpoint has several lines and path lookups hit the last, so
/// the LAST matching line decides. The workspace stage compares it with the
/// source its own `mount.nfs` call produces ([`mount_source`]): a pinned
/// root mounted from anything else is never reused -- never another server
/// -- whatever its path alone says (`is_mountpoint`).
pub fn mount_source_at(mounts_text: &str, dir: &Path) -> Option<String> {
    mounts_text
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let source = fields.next()?;
            let path = fields.next()?;
            (PathBuf::from(unescape_mnt(path)) == dir).then(|| unescape_mnt(source))
        })
        .next_back()
}

/// CLI shape for `mount.nfs`: `-o <opts> <host:path> <dir>`.
fn mount_args(server: &str, path: &str, dir: &Path) -> Vec<String> {
    vec![
        "-o".to_string(),
        mount_options(server),
        mount_source(server, path),
        dir.display().to_string(),
    ]
}

/// The mount SOURCE string, `host:path`. The transport port must NOT be
/// folded into the source: mount.nfs parses `host:port:/path` as hostname
/// `host` + dirpath `port:/path` and sends that dirpath verbatim, so the
/// mountd resolves the junk component `port:` and answers MNT3ERR_NOENT
/// (observed on the wire: dirpath `43141:/agent`). The port travels only
/// through `port=`/`mountport=` options (see [`mount_options`]).
///
/// Crate-visible: it is also the source the kernel reports for the mount
/// (`/proc/self/mounts` field 1), so the workspace stage derives the
/// EXPECTED source of a pinned root from the very same function
/// (`nfs_mount::mount_source_at` is the found side) -- one definition, no
/// drift between what is mounted and what reuse requires.
pub(crate) fn mount_source(server: &str, path: &str) -> String {
    match nfs_port(server) {
        Some(_) => {
            let (host, _) = server.rsplit_once(':').unwrap_or((server, ""));
            format!("{host}:{path}")
        }
        None => format!("{server}:{path}"),
    }
}

/// NFSv3/TCP options; `port=`/`mountport=` pin both services to the
/// server's explicit port when it has one (anyhome: one port serves
/// both), otherwise the kernel probes (standard NFS ports).
fn mount_options(server: &str) -> String {
    let port_opts = match nfs_port(server) {
        Some(p) => format!(",port={p},mountport={p}"),
        None => String::new(),
    };
    format!("vers=3,tcp,nolock,noacl{port_opts}")
}

/// The port suffix of `host:port`, if present and numeric.
fn nfs_port(server: &str) -> Option<u16> {
    let (_, port) = server.rsplit_once(':')?;
    port.parse().ok()
}

/// Mountpoints under `root` (root itself included), deepest first - the
/// only safe unmount order for nested binds.
fn mountpoints_under(mounts_text: &str, root: &Path) -> Vec<PathBuf> {
    let mut mps: Vec<PathBuf> = mount_paths(mounts_text)
        .into_iter()
        .filter(|mp| mp == root || mp.starts_with(root))
        .collect();
    mps.sort_by_key(|mp| std::cmp::Reverse(mp.as_os_str().len()));
    mps
}

/// The second field (mount path) of each line, octal-unescaped.
fn mount_paths(mounts_text: &str) -> Vec<PathBuf> {
    mounts_text
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .map(|raw| PathBuf::from(unescape_mnt(raw)))
        .collect()
}

/// Undo the kernel's `\0nn` octal escaping in `/proc/self/mounts`.
fn unescape_mnt(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let oct = std::str::from_utf8(&bytes[i + 1..i + 4]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(oct, 8) {
                out.push(v);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Spawn + wait, retrying `ETXTBSY` (see module docs), under
/// [`MOUNT_TIMEOUT`] (D).
async fn run(bin: &Path, args: &[String]) -> std::io::Result<std::process::Output> {
    run_within(bin, args, MOUNT_TIMEOUT).await
}

/// [`run`] with an explicit per-exec budget (the unit-test seam). The
/// helper is killed when the budget expires (`kill_on_drop` on the dropped
/// future); `ETXTBSY` retries sleep on the runtime, never
/// `thread::sleep` on a worker (D).
async fn run_within(
    bin: &Path,
    args: &[String],
    budget: Duration,
) -> std::io::Result<std::process::Output> {
    let mut last: Option<std::io::Error> = None;
    for attempt in 0..EXEC_BUSY_ATTEMPTS {
        let mut cmd = tokio::process::Command::new(bin);
        cmd.args(args).kill_on_drop(true);
        match tokio::time::timeout(budget, cmd.output()).await {
            Ok(Ok(output)) => return Ok(output),
            Ok(Err(e)) if attempt + 1 < EXEC_BUSY_ATTEMPTS && is_exec_busy(&e) => {
                last = Some(e);
                tokio::time::sleep(EXEC_BUSY_BACKOFF).await;
            }
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                return Err(std::io::Error::new(
                    ErrorKind::TimedOut,
                    format!(
                        "{} did not finish within {budget:?} (killed)",
                        bin.display()
                    ),
                ))
            }
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("exec busy")))
}

/// The failure line of one helper run: a spawn error, or (D) the timeout
/// kill -- the latter must not read as a spawn failure.
fn spawn_error(bin: &Path, e: std::io::Error) -> String {
    if e.kind() == ErrorKind::TimedOut {
        format!("{}: {e}", bin.display())
    } else {
        format!("spawn {}: {e}", bin.display())
    }
}

/// `ETXTBSY` via the stable enum kind when available, plus the raw
/// errno/text fallback (error strings differ across libc messages).
fn is_exec_busy(e: &std::io::Error) -> bool {
    if e.kind() == ErrorKind::ExecutableFileBusy {
        return true;
    }
    e.raw_os_error() == Some(26) || {
        let text = e.to_string().to_ascii_lowercase();
        text.contains("text file busy")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    /// The scratch-dir name: pid + tag + per-process sequence. A recycled
    /// pid from an earlier run can still see its old tree, so the name must
    /// be CLAIMED with `create_dir`, never adopted with `create_dir_all`.
    fn scratch_dir(tag: &str, seq: u64) -> PathBuf {
        std::env::temp_dir().join(format!("nfs-mount-{}-{}-{}", std::process::id(), tag, seq))
    }

    fn temp_dir(tag: &str) -> PathBuf {
        temp_dir_with_seq(tag, || SEQ.fetch_add(1, Ordering::Relaxed))
    }

    /// Claim a fresh scratch dir atomically: `create_dir` is the exclusive
    /// test-and-set. A name left behind by a previous run (same pid, tag
    /// and seq) is skipped, not reused -- a reused dir would let a fake
    /// recorder's `>>` append to the stale run's lines and double the
    /// expected unmount sequence.
    fn temp_dir_with_seq(tag: &str, mut next_seq: impl FnMut() -> u64) -> PathBuf {
        loop {
            let dir = scratch_dir(tag, next_seq());
            match std::fs::create_dir(&dir) {
                Ok(()) => return dir,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => panic!("create temp dir {}: {e}", dir.display()),
            }
        }
    }

    /// A fake executable: `body` is a shell fragment run with "$@" set;
    /// `$0.args` next to the script records every invocation.
    fn fake_bin(tag: &str, body: &str) -> PathBuf {
        let dir = temp_dir(tag);
        let bin = dir.join(tag);
        let recorder = dir.join(format!("{tag}.args"));
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\n{body}\n",
            recorder.display()
        );
        std::fs::write(&bin, script).expect("write fake bin");
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake bin");
        bin
    }

    fn recorded(bin: &Path) -> Vec<String> {
        let mut path = bin.to_path_buf();
        path.set_extension("args");
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn mount_options_default_without_port() {
        assert_eq!(mount_options("127.0.0.1"), "vers=3,tcp,nolock,noacl");
    }

    #[test]
    fn mount_options_pin_server_port() {
        assert_eq!(
            mount_options("127.0.0.1:11111"),
            "vers=3,tcp,nolock,noacl,port=11111,mountport=11111"
        );
    }

    #[test]
    fn mount_args_shape() {
        let args = mount_args("h:1", "/workflow/wf", Path::new("/mnt/x"));
        assert_eq!(args[0], "-o");
        assert_eq!(args[1], "vers=3,tcp,nolock,noacl,port=1,mountport=1");
        // Source is host-only; `h:1:/workflow/wf` would be sent to the
        // server as dirpath `1:/workflow/wf` and answered NOENT.
        assert_eq!(args[2], "h:/workflow/wf");
        assert_eq!(args[3], "/mnt/x");
    }

    #[test]
    fn mount_source_keeps_host_only_when_server_carries_port() {
        assert_eq!(
            mount_source("127.0.0.1:35289", "/agent"),
            "127.0.0.1:/agent"
        );
        // No port: verbatim. IPv6 literal without port: verbatim.
        assert_eq!(
            mount_source("127.0.0.1", "/workflow/w"),
            "127.0.0.1:/workflow/w"
        );
        assert_eq!(mount_source("[::1]", "/agent"), "[::1]:/agent");
    }

    #[test]
    fn is_mountpoint_matches_exact_and_unescaped() {
        let mounts = "/dev/sda1 / ext4 rw\nsrv:/wf /tmp/a\\040b nfs3 rw\n";
        assert!(is_mountpoint(mounts, Path::new("/")));
        assert!(is_mountpoint(mounts, Path::new("/tmp/a b")));
        assert!(!is_mountpoint(mounts, Path::new("/tmp/a")));
    }

    /// The found side of the workspace stage's reuse check: the unescaped
    /// source of the TOP mount at `dir` (a stacked mountpoint reports its
    /// last line), `None` when `dir` is not a mountpoint at all.
    #[test]
    fn mount_source_at_reports_the_top_mount_unescaped() {
        let mounts = "/dev/sda1 / ext4 rw\nsrv:/wf /tmp/a\\040b nfs3 rw\n10.0.0.1:/agent /d/agent-ws/nfs-h nfs rw\nother:/x /d/agent-ws/nfs-h nfs rw\n";
        assert_eq!(
            mount_source_at(mounts, Path::new("/")),
            Some("/dev/sda1".to_string())
        );
        assert_eq!(
            mount_source_at(mounts, Path::new("/tmp/a b")),
            Some("srv:/wf".to_string())
        );
        assert_eq!(
            mount_source_at(mounts, Path::new("/d/agent-ws/nfs-h")),
            Some("other:/x".to_string()),
            "the stacked top mount is what lookups hit"
        );
        assert_eq!(mount_source_at(mounts, Path::new("/tmp/a")), None);
        assert_eq!(mount_source_at(mounts, Path::new("/d/agent-ws")), None);
    }

    #[test]
    fn mountpoints_under_orders_deepest_first_and_respects_boundary() {
        let mounts = "a /m nfs3 rw\nb /m/deep nfs3 rw\nc /mother nfs3 rw\n";
        let mps = mountpoints_under(mounts, Path::new("/m"));
        assert_eq!(mps, vec![PathBuf::from("/m/deep"), PathBuf::from("/m")]);
    }

    #[tokio::test]
    async fn mount_nfs_succeeds_on_zero_exit() {
        let bin = fake_bin("mnfs-ok", "exit 0\n");
        mount_nfs(&bin, "h:1", "/workflow/wf", Path::new("/mnt/x"))
            .await
            .expect("mount should succeed");
        let args = recorded(&bin);
        assert_eq!(args[2], "h:/workflow/wf");
        assert_eq!(args[3], "/mnt/x");
    }

    #[tokio::test]
    async fn mount_nfs_reports_stderr_on_nonzero_exit() {
        let bin = fake_bin("mnfs-bad", "echo 'fake mount: bad export' >&2\nexit 3\n");
        let err = mount_nfs(&bin, "h:1", "/workflow/wf", Path::new("/mnt/x"))
            .await
            .expect_err("mount should fail");
        assert!(err.contains("bad export"), "stderr lost: {err}");
        assert!(err.contains("/mnt/x"), "target lost: {err}");
    }

    #[tokio::test]
    async fn mount_nfs_missing_binary_is_reported() {
        let err = mount_nfs(
            Path::new("/nonexistent/mount.nfs"),
            "h:1",
            "/workflow/wf",
            Path::new("/mnt/x"),
        )
        .await
        .expect_err("spawn should fail");
        assert!(err.contains("spawn"), "unexpected: {err}");
    }

    #[tokio::test]
    async fn unmount_under_unmounts_deepest_first_only() {
        let bin = fake_bin("umnt-ok", "exit 0\n");
        let mounts = "a /root/mp nfs3 rw\nb /root/mp/deep nfs3 rw\nc /root/mpx nfs3 rw\n";
        unmount_under(&bin, mounts, Path::new("/root/mp"))
            .await
            .expect("umount should succeed");
        assert_eq!(recorded(&bin), vec!["/root/mp/deep", "/root/mp"]);
    }

    #[tokio::test]
    async fn unmount_under_propagates_failure_with_stderr() {
        let bin = fake_bin("umnt-bad", "echo 'device busy' >&2\nexit 16\n");
        let mounts = "a /root/mp nfs3 rw\n";
        let err = unmount_under(&bin, mounts, Path::new("/root/mp"))
            .await
            .expect_err("umount should fail");
        assert!(err.contains("device busy"), "stderr lost: {err}");
        assert!(err.contains("/root/mp"), "target lost: {err}");
    }

    /// D: a helper that never exits is killed at the budget and reported
    /// as a timeout -- never as a spawn failure -- and nothing is left
    /// behind (the fake records its pid; `exec sleep` keeps it).
    #[tokio::test]
    async fn hung_helper_is_killed_at_the_budget() {
        let bin = fake_bin("mnfs-hang", "echo $$ > \"$0.pid\"\nexec sleep 30\n");
        let started = std::time::Instant::now();
        let err = run_within(&bin, &["/mnt/x".to_string()], Duration::from_millis(300))
            .await
            .expect_err("a hung helper must fail");
        assert_eq!(err.kind(), ErrorKind::TimedOut);
        assert!(err.to_string().contains("killed"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "bounded by the budget, not the 30s default"
        );
        let pid = std::fs::read_to_string(bin.with_extension("pid"))
            .unwrap()
            .trim()
            .to_string();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while Path::new(&format!("/proc/{pid}")).exists() {
            assert!(std::time::Instant::now() < deadline, "helper {pid} leaked");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let line = spawn_error(Path::new("mount.nfs"), err);
        assert!(
            line.starts_with("mount.nfs: ") && line.contains("killed"),
            "{line}"
        );
        assert!(!line.contains("spawn"), "{line}");
        let spawn = spawn_error(
            Path::new("mount.nfs"),
            std::io::Error::from(ErrorKind::NotFound),
        );
        assert!(spawn.starts_with("spawn mount.nfs: "), "{spawn}");
    }

    /// D: `temp_dir` must skip -- never adopt -- a candidate that already
    /// exists. The seeded tree carries a stale recorder; adopting it would
    /// let a fake's `>>` append to the previous run's lines and double the
    /// recorded unmount sequence. Only the dirs this test created itself
    /// are removed; a foreign tree is left untouched.
    #[test]
    fn temp_dir_skips_a_preexisting_candidate() {
        let tag = "tmp-seeded";
        // Reserve a seq whose candidate name is free, so the stale tree
        // below is provably ours to remove.
        let (seq, seeded) = loop {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = scratch_dir(tag, seq);
            match std::fs::create_dir(&dir) {
                Ok(()) => break (seq, dir),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("seed {}: {e}", dir.display()),
            }
        };
        let stale = seeded.join("stale.args");
        std::fs::write(&stale, "stale\n").expect("write stale recorder");

        // A local sequence replaying the same seq: the first claim hits the
        // seeded dir and must roll over to the next candidate.
        let mut local = seq;
        let returned = temp_dir_with_seq(tag, || {
            let at = local;
            local += 1;
            at
        });
        assert_ne!(returned, seeded, "a preexisting dir was reused");
        assert!(
            local >= seq + 2,
            "the seeded candidate was never attempted: local={local} seq={seq}"
        );
        assert!(
            !returned.join("stale.args").exists(),
            "stale recorder leaked into the returned dir"
        );
        assert!(stale.exists(), "the seeded tree was not left alone");

        std::fs::remove_dir_all(&returned).expect("remove returned dir");
        std::fs::remove_dir_all(&seeded).expect("remove seeded dir");
    }

    #[test]
    fn exec_busy_matches_errno_and_text() {
        assert!(is_exec_busy(&std::io::Error::from_raw_os_error(26)));
        assert!(is_exec_busy(&std::io::Error::other(
            "Text file busy (os error 26)"
        )));
        assert!(!is_exec_busy(&std::io::Error::from_raw_os_error(2)));
    }
}
