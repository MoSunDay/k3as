//! Single-syscall `poll(2)` helpers for the single-threaded engine loops
//! (replaces 20ms busy-sleep polling with kernel-parked zero-CPU waiting).

use std::io;
use std::os::fd::RawFd;
use std::time::Duration;

use nsrun::{Child, ExecProc};

/// Safety-net poll timeout when all monitored sources have real descriptors
/// (socket, stdin tie, child pipes); signals wake `poll(2)` immediately via EINTR.
pub(crate) const IDLE_SAFETY_TIMEOUT: Duration = Duration::from_secs(5);

/// Shorter wait slice when a reaped child still has open pipes (grandchild
/// drain) or a live process closed both stdio pipes (waitpid fallback).
pub(crate) const REAP_FALLBACK_SLICE: Duration = Duration::from_millis(50);

/// Collect non-negative optional descriptors into a stack buffer and wait once.
pub(crate) fn wait_readable(
    primary: &[RawFd],
    extra: Option<RawFd>,
    child: Option<&Child>,
    exec: Option<&ExecProc>,
    timeout: Duration,
) -> io::Result<u64> {
    let mut fds = [0 as RawFd; 12];
    let mut n = 0usize;
    let mut push = |fd: RawFd| {
        if n < fds.len() {
            fds[n] = fd;
            n += 1;
        }
    };
    for &fd in primary {
        push(fd);
    }
    if let Some(fd) = extra {
        push(fd);
    }
    if let Some(c) = child {
        for fd in c.poll_fds().into_iter().flatten() {
            push(fd);
        }
    }
    if let Some(e) = exec {
        for fd in e.poll_fds().into_iter().flatten() {
            push(fd);
        }
    }
    nsrun::poll_readable_fds(&fds[..n], timeout)
}

/// Choose the poll timeout for `run_one`: long kernel park when at least one
/// capture pipe is open and no child is already in grandchild-drain grace,
/// falling back to [`REAP_FALLBACK_SLICE`] only when a process closed stdio
/// early or is already reaped waiting out the 300ms grandchild drain.
pub(crate) fn run_wait_budget(child: &Child, exec: Option<&ExecProc>) -> Duration {
    let child_has_pipe = child.poll_fds().iter().any(Option::is_some);
    let exec_needs_short =
        exec.is_some_and(|e| e.is_reaped() || !e.poll_fds().iter().any(Option::is_some));
    if child.is_reaped() || !child_has_pipe || exec_needs_short {
        REAP_FALLBACK_SLICE
    } else {
        IDLE_SAFETY_TIMEOUT
    }
}
