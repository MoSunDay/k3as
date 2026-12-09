//! The cloned child (T4.11, Q48): PID 1 of the container.
//!
//! Adapted from kiri `crates/kiri-init/src/linux/container.rs` @ 7846fe0
//! (Apache-2.0), child half only. Sequence: make mounts private, enter the
//! rootfs, mount proc/sys/dev, apply user mounts, `pivot_root`, hostname,
//! stdio, report ready, wait for the parent's start gate, caps, uid/gid,
//! execve. Never returns.

use std::ffi::CString;
use std::os::fd::{AsFd, AsRawFd};
use std::path::Path;

use crate::spec::RunSpec;
use crate::{caps, inroot, mount, sys};

#[derive(Clone, Copy)]
pub struct ChildIo {
    pub stdout: libc::c_int,
    pub stderr: libc::c_int,
    pub report: libc::c_int,
    pub gate: libc::c_int,
}

/// Exit code for "the engine died before the container could exec" (C10).
/// The child refuses to run orphaned instead of being reparented and living
/// forever. Distinct from the nsrun conventions in `sys` (`125` post-report
/// engine error, `126`/`127` exec failures) so an operator can tell an
/// orphaned container from a broken exec.
pub(crate) const PARENT_GONE_EXIT: libc::c_int = 124;

/// C10 pure decision, taken right after the parent-death signal has been
/// re-armed and immediately before `execve`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParentGate {
    /// The engine is still alive: exec the container.
    Exec,
    /// Init (or a subreaper) already adopted us: the engine died in the
    /// window before the re-arm, a death that raises NO signal at all.
    /// Exit instead of exec.
    Orphaned,
}

/// The orphan probe behind [`ParentGate`] (C10). `ppid` is the child's own
/// `getppid()` reading:
///
/// * `1` -- init/subreaper adopted us, so the engine is gone. Refuse to exec.
/// * `0` -- a fresh PID namespace: the engine has no pid in the child's view
///   (`clone_flags` always sets `CLONE_NEWPID`), so the probe cannot see it
///   and must not fire. Here the re-armed signal is the whole protection.
/// * anything else -- the engine is alive and visible.
///
/// The probe is therefore conservative by construction: it never refuses a
/// live parent, which is the property that matters (a false positive would
/// turn every non-root container into a 124).
pub(crate) fn parent_gate(ppid: libc::pid_t) -> ParentGate {
    if ppid == 1 {
        ParentGate::Orphaned
    } else {
        ParentGate::Exec
    }
}

/// Reports an orphaned child on fd 2 (the container's stderr, which the
/// engine forwards) and exits with [`PARENT_GONE_EXIT`] without ever reaching
/// `execve` (C10).
fn orphaned_exit() -> ! {
    let msg =
        "nsrun: cannot start container: the engine exited before exec; refusing to run orphaned\n";
    let _ = sys::write_all(2, msg.as_bytes());
    sys::exit_raw(PARENT_GONE_EXIT)
}

pub fn run_child(spec: &RunSpec, io: ChildIo) -> ! {
    // Before the start report the parent is still reading the report pipe.
    let fail = |what: &str, e: std::io::Error| -> ! { sys::child_fail(io.report, what, e) };
    // After it, the parent has closed the report pipe: talk to fd 2 so the
    // engine forwards a real message (and 125 = engine error) instead of a
    // bare EPIPE / 127.
    let fail2 = |what: &str, e: std::io::Error| -> ! { sys::child_fail_fd2(what, e) };

    // Arm the parent-death signal before building anything: if the engine
    // dies while we are still half-set-up, the kernel must take us down with
    // it instead of leaving an orphan in fresh namespaces. Inside the new
    // PID namespace the engine has no pid here (getppid reads 0), so the
    // probe below only catches an engine that was already gone before the
    // prctl; a death after it is covered by the signal itself.
    sys::set_pdeathsig().unwrap_or_else(|e| fail("parent-death signal", e));
    if sys::getppid() == 1 {
        fail(
            "parent",
            std::io::Error::other(
                "the engine exited before the container armed its parent-death signal",
            ),
        );
    }

    // Mount events must not leak back into the engine's namespace.
    sys::remount(c"/", (libc::MS_REC | libc::MS_PRIVATE) as libc::c_ulong)
        .unwrap_or_else(|e| fail("make mounts private", e));

    // T4.12 (Q49): join the pod sandbox's network namespace before any
    // rootfs work — the /proc path only resolves here, in the engine's
    // mount namespace (runc joins namespaces ahead of pivot_root too).
    if let Some(netns) = &spec.netns {
        let path = sys::cstr(netns).unwrap_or_else(|e| fail("join network namespace", e));
        let fd = sys::open_path(&path, libc::O_RDONLY)
            .unwrap_or_else(|e| fail("join network namespace", e));
        sys::setns(fd.as_raw_fd(), libc::CLONE_NEWNET as libc::c_int)
            .unwrap_or_else(|e| fail("join network namespace", e));
        drop(fd);
    }

    // T4.15 (Q60): the mount plan is decided by the pure `root_plan`
    // seam — the host-root child KEEPS the host root (the private NEWNS
    // copy of the mount table IS its `/`): no overlay, no enter_rootfs,
    // no container_filesystems, no pivot_root; only a fresh `/proc` for
    // the new PID namespace (the copy is already private, so the host
    // mount table is untouched) and the T4.14 host binds on top. cwd
    // moves to `/` so the relative reopen in `apply_bind` resolves
    // against the host root exactly like the pivot path resolves against
    // the container root.
    match crate::spec::root_plan(spec) {
        crate::spec::RootPlan::HostRoot => {
            sys::chdir(c"/").unwrap_or_else(|e| fail("host root", e));
            mount::fresh_host_proc().unwrap_or_else(|e| fail("mount /proc", e));
            let root = inroot::open_root(Path::new("/")).unwrap_or_else(|e| fail("host root", e));
            for m in &spec.mounts {
                mount::apply_bind(root.as_fd(), m)
                    .unwrap_or_else(|e| fail(&format!("mount {}", m.target.display()), e));
            }
            drop(root);
        }
        crate::spec::RootPlan::Pivot { rootfs } => {
            let dir = sys::cstr(&rootfs).unwrap_or_else(|e| fail("enter rootfs", e));
            // T4.13 M3 (Q53): the overlayfs view must be mounted over the
            // rootfs BEFORE enter_rootfs — its bind mount would bury the
            // overlay. The child's mount ns is already private, so the
            // mount cannot leak.
            if let Some(ov) = &spec.overlay {
                mount::overlay_rootfs(&dir, ov).unwrap_or_else(|e| fail("overlay rootfs", e));
            }
            mount::enter_rootfs(&dir).unwrap_or_else(|e| fail("enter rootfs", e));
            let root =
                inroot::open_root(Path::new(".")).unwrap_or_else(|e| fail("enter rootfs", e));
            mount::container_filesystems().unwrap_or_else(|e| fail("mount", e));
            for m in &spec.mounts {
                mount::apply_bind(root.as_fd(), m)
                    .unwrap_or_else(|e| fail(&format!("mount {}", m.target.display()), e));
            }
            drop(root);
            mount::switch_root().unwrap_or_else(|e| fail("pivot_root", e));
        }
    }

    if let Some(h) = &spec.hostname {
        sys::sethostname(h.as_bytes()).unwrap_or_else(|e| fail("hostname", e));
    }
    if spec.new_net {
        sys::loopback_up().unwrap_or_else(|e| fail("loopback", e));
    }

    // A session of its own, as runc gives every container. Otherwise a
    // terminal's Ctrl-C (or a killpg by the caller) reaches the container.
    // Stdio is wired before the start report: every failure from here on
    // has nowhere to report to but fd 2.
    sys::setsid();
    let null = sys::open_dev_null().unwrap_or_else(|e| fail("stdio", e));
    sys::dup2(null, 0).unwrap_or_else(|e| fail("stdio", e));
    sys::dup2(io.stdout, 1).unwrap_or_else(|e| fail("stdio", e));
    sys::dup2(io.stderr, 2).unwrap_or_else(|e| fail("stdio", e));

    // Setup complete: the parent may still need to move us into a cgroup
    // (CLONE_INTO_CGROUP fallback) before anything is exec'd.
    sys::write_all(io.report, b"S").unwrap_or_else(|e| fail2("start report", e));
    let mut go = [0u8; 1];
    match sys::read(io.gate, &mut go) {
        Ok(1) => {}
        Ok(_) => fail2(
            "start gate",
            std::io::Error::other("the engine closed the start gate"),
        ),
        Err(e) => fail2("start gate", e),
    }

    // T4.12 (Q49): the pause sandbox parks instead of exec'ing. Signal
    // dispositions are reset first — the engine installed handlers before
    // cloning and execve never runs to clear them — so SIGTERM/SIGKILL
    // terminate with the standard 128+WTERMSIG encoding.
    if spec.pause {
        sys::reset_shutdown_dispositions();
        sys::pause_forever();
    }

    caps::apply(spec.caps);
    if spec.no_new_privs {
        sys::set_no_new_privs().unwrap_or_else(|e| fail2("no-new-privileges", e));
    }
    // Empty supplementary groups unconditionally so no host groups leak into
    // root or non-root containers, then drop gid before uid (both are
    // irreversible once uid leaves root).
    sys::setgroups_empty().unwrap_or_else(|e| fail2("groups", e));
    sys::setgid(spec.gid).unwrap_or_else(|e| fail2("switch user", e));
    sys::setuid(spec.uid).unwrap_or_else(|e| fail2("switch user", e));

    let cwd = sys::cstr(&spec.cwd).unwrap_or_else(|e| fail2("cwd", e));
    sys::chdir(&cwd).unwrap_or_else(|e| fail2("cwd", e));

    // Everything the child needs is built while it is still alive; pointers
    // stay valid until execve.
    let argv_c: Vec<CString> = spec
        .argv
        .iter()
        .map(|a| CString::new(a.as_bytes()))
        .collect::<Result<_, _>>()
        .unwrap_or_else(|_| fail2("argv", std::io::Error::other("argument contains NUL")));
    let env_c: Vec<CString> = spec
        .env
        .iter()
        .map(|a| CString::new(a.as_bytes()))
        .collect::<Result<_, _>>()
        .unwrap_or_else(|_| fail2("env", std::io::Error::other("environment contains NUL")));
    let exe = argv_c
        .first()
        .cloned()
        .unwrap_or_else(|| fail2("argv", std::io::Error::other("no command")));
    let mut argv: Vec<*const libc::c_char> = argv_c.iter().map(|a| a.as_ptr()).collect();
    argv.push(std::ptr::null());
    let mut envp: Vec<*const libc::c_char> = env_c.iter().map(|a| a.as_ptr()).collect();
    envp.push(std::ptr::null());

    // C10 (T4.11, Q48): re-arm PR_SET_PDEATHSIG as the LAST setup step. The
    // kernel clears it in `commit_creds()` when the effective uid/gid
    // change -- `setgid`/`setuid` above, i.e. every non-root container -- so
    // the signal armed at the top of this function no longer covers the
    // exec'd container. Without this re-arm, an engine that crashed later
    // left the container reparented to init and running forever.
    sys::set_pdeathsig().unwrap_or_else(|e| fail2("parent-death signal (pre-exec)", e));
    // A parent that died BEFORE the re-arm raises no signal at all (the
    // kernel only signals future deaths), so probe for it once here, after
    // the signal is armed and before anything is exec'd. `parent_gate`
    // documents why this cannot fire on a live engine.
    if let ParentGate::Orphaned = parent_gate(sys::getppid()) {
        orphaned_exit();
    }

    let err = sys::execve(&exe, &argv, &envp);
    sys::exec_fail(2, &exe, err)
}

/// argv[0] of the child after `execve` needs no path rewrite: the kernel
/// resolves it inside the new root. Kept as a function so the parser and
/// child agree on the "no shell" rule.
#[allow(dead_code)] // the P2 image-entrypoint parser reuses this rule
pub fn executable_is_absolute(argv0: &str) -> bool {
    Path::new(argv0).is_absolute()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argv0_is_not_rewritten() {
        assert!(executable_is_absolute("/bin/echo"));
        assert!(!executable_is_absolute("echo"));
    }

    /// C10: the orphan probe is conservative -- only an adopted child (ppid
    /// 1) refuses to exec; a fresh pidns (ppid 0) and a live parent never do.
    #[test]
    fn only_an_adopted_child_refuses_to_exec() {
        assert_eq!(parent_gate(1), ParentGate::Orphaned);
        assert_eq!(
            parent_gate(0),
            ParentGate::Exec,
            "fresh pidns: engine has no pid here"
        );
        assert_eq!(parent_gate(2), ParentGate::Exec);
        assert_eq!(parent_gate(4242), ParentGate::Exec);
        // The refusal carries its own exit code, distinct from 125/126/127.
        assert_ne!(PARENT_GONE_EXIT, 125);
        assert_ne!(PARENT_GONE_EXIT, 126);
        assert_ne!(PARENT_GONE_EXIT, 127);
    }
}
