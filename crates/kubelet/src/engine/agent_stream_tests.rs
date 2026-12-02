//! T7.7 (Q63) review: `wait_verdict` must PARK when every kill-switch
//! sender is gone instead of busy-spinning on `changed()` (which returns
//! `Err` again immediately). Deterministic: the scripted source counts its
//! polls; a spin would produce thousands, the parked wait one or two.

use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use engine_client::StreamEvent;
use tokio::sync::watch;

use super::*;

/// A source that never yields an event and counts how often it is polled.
struct PendingSource {
    polls: Arc<AtomicUsize>,
}

impl EventSource for PendingSource {
    async fn next_event(&mut self) -> io::Result<Option<StreamEvent>> {
        self.polls.fetch_add(1, Ordering::SeqCst);
        std::future::pending::<io::Result<Option<StreamEvent>>>().await
    }
}

/// A source that yields one event, then stays pending.
struct OnceSource {
    event: Option<io::Result<Option<StreamEvent>>>,
}

impl EventSource for OnceSource {
    async fn next_event(&mut self) -> io::Result<Option<StreamEvent>> {
        match self.event.take() {
            Some(ev) => ev,
            None => std::future::pending::<io::Result<Option<StreamEvent>>>().await,
        }
    }
}

/// THE regression: all senders dropped => `changed()` is ready with `Err`
/// every time. The wait must park on the stream + deadline, not spin.
#[tokio::test]
async fn sender_gone_parks_instead_of_busy_spinning() {
    let (tx, mut rx) = watch::channel(true);
    drop(tx); // all senders gone
    let polls = Arc::new(AtomicUsize::new(0));
    let mut source = PendingSource {
        polls: Arc::clone(&polls),
    };
    let started = Instant::now();

    let (verdict, stderr) =
        wait_verdict_on(&mut source, "att-1", Duration::from_millis(50), &mut rx).await;

    assert_eq!(
        verdict,
        SandboxVerdict::Timeout,
        "the exec budget still bounds the wait"
    );
    assert!(stderr.is_empty());
    assert!(
        started.elapsed() >= Duration::from_millis(45),
        "the wait did not wait out the exec budget"
    );
    let polled = polls.load(Ordering::SeqCst);
    assert!(
        polled <= 4,
        "the wait busy-spun on the closed watch channel: {polled} stream polls"
    );
}

/// Semantics preserved: a `false` seen before the senders vanish still
/// cancels the wait at once (the kill switch is not weakened by the fix).
#[tokio::test]
async fn sender_gone_after_a_cancel_still_cancels() {
    let (tx, mut rx) = watch::channel(true);
    tx.send(false).expect("receiver alive");
    drop(tx);
    let mut source = PendingSource {
        polls: Arc::new(AtomicUsize::new(0)),
    };

    let (verdict, _) =
        wait_verdict_on(&mut source, "att-2", Duration::from_secs(3600), &mut rx).await;

    assert_eq!(verdict, SandboxVerdict::Cancelled);
}

/// A stream event still ends the wait after the senders are gone (the
/// parked branch is not a dead end).
#[tokio::test]
async fn sender_gone_still_returns_the_stream_verdict() {
    let (tx, mut rx) = watch::channel(true);
    drop(tx);
    let mut source = OnceSource {
        event: Some(Ok(Some(StreamEvent::Exited { code: 3 }))),
    };

    let (verdict, _) =
        wait_verdict_on(&mut source, "att-3", Duration::from_secs(3600), &mut rx).await;

    assert_eq!(verdict, SandboxVerdict::Exited(3));
}
