//! The deterministic hang-injection hook of the isolated executor
//! (`agent_sandbox_workspace_io.rs`): a gated worker parks BEFORE its op
//! until the test releases it -- never a real NFS stall -- so the
//! quarantine cases are deterministic and bounded. Test builds carry the
//! gate; production builds get a no-op `park`.

#[cfg(test)]
pub(crate) use gated::*;
#[cfg(not(test))]
pub(crate) use noop::park;

#[cfg(test)]
mod gated {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex, OnceLock};
    use std::time::{Duration, Instant};

    /// One gate, armed for exactly ONE dispatch of one key.
    pub(crate) struct Gate {
        entered: AtomicUsize,
        released: Mutex<bool>,
        cv: Condvar,
    }

    impl Gate {
        pub(crate) fn entered(&self) -> usize {
            self.entered.load(Ordering::SeqCst)
        }

        /// Let the parked worker run its op and return (the key is released).
        pub(crate) fn release(&self) {
            *self.released.lock().unwrap() = true;
            self.cv.notify_all();
        }

        fn park(&self) {
            self.entered.fetch_add(1, Ordering::SeqCst);
            let mut released = self.released.lock().unwrap();
            while !*released {
                released = self.cv.wait(released).unwrap();
            }
        }
    }

    /// Per key, one gate per armed dispatch, FIFO: the first dispatch of
    /// the key takes the first armed gate, the second the second -- so a
    /// test can park exactly N workers of ONE key (the per-key contention
    /// cases) and still say which worker it releases.
    static GATES: OnceLock<Mutex<HashMap<PathBuf, Vec<Arc<Gate>>>>> = OnceLock::new();

    fn gates() -> &'static Mutex<HashMap<PathBuf, Vec<Arc<Gate>>>> {
        GATES.get_or_init(|| Mutex::new(HashMap::new()))
    }

    /// Arm the gate: the NEXT dispatch of `key` parks until `release`.
    /// Arming twice parks the next TWO dispatches, in order.
    pub(crate) fn arm(key: &Path) -> Arc<Gate> {
        let gate = Arc::new(Gate {
            entered: AtomicUsize::new(0),
            released: Mutex::new(false),
            cv: Condvar::new(),
        });
        gates()
            .lock()
            .unwrap()
            .entry(key.to_path_buf())
            .or_default()
            .push(Arc::clone(&gate));
        gate
    }

    fn take(key: &Path) -> Option<Arc<Gate>> {
        let mut gates = gates().lock().unwrap();
        let queue = gates.get_mut(key)?;
        let gate = queue.remove(0);
        if queue.is_empty() {
            gates.remove(key);
        }
        Some(gate)
    }

    /// Bounded wait for a deterministic event (a worker entering its gate,
    /// a key being released): a regression fails instead of hanging.
    pub(crate) async fn wait_until(max: Duration, mut cond: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + max;
        while !cond() {
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        true
    }

    pub(crate) fn park(key: &Path) {
        take(key).inspect(|g| g.park());
    }
}

#[cfg(not(test))]
mod noop {
    use std::path::Path;

    #[inline]
    pub(crate) fn park(_key: &Path) {}
}
