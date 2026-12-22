//! Session unit tests (split from `session.rs` for the <=800 line cap).

use super::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

static SEQ: AtomicU32 = AtomicU32::new(0);

/// A private listener path per test; `std::env::temp_dir` is `/tmp`.
fn listening() -> (UnixListener, UnixStream, PathBuf) {
    let path = std::env::temp_dir().join(format!(
        "engine-session-{}-{}.sock",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let listener = UnixListener::bind(&path).expect("bind");
    let client = UnixStream::connect(&path).expect("connect");
    (listener, client, path)
}

fn ctx() -> SessionCtx {
    SessionCtx {
        netns_default: None,
        log_default: None,
        mounts_default: Vec::new(),
    }
}

/// Test-side reader: the engine frames identically to engine-proto's
/// canonical `read_frame` (u32 LE length + kind byte + payload).
fn recv_event(stream: &mut UnixStream) -> Event {
    let frame = engine_proto::read_frame(stream)
        .expect("read frame")
        .expect("a frame, not EOF");
    decode_json(&frame.payload).expect("event json")
}

#[test]
fn busy_reply_answers_a_pending_peer_then_closes_it() {
    let (listener, mut client, path) = listening();
    listener.set_nonblocking(true).expect("nonblocking");
    reply_busy(&listener);
    match recv_event(&mut client) {
        Event::Error { message } => {
            assert_eq!(message, "engine busy: one container at a time")
        }
        other => panic!("expected busy error, got {other:?}"),
    }
    // The peer is dropped, not parked: the next read is a clean EOF.
    assert!(engine_proto::read_frame(&mut client)
        .expect("eof read")
        .is_none());
    drop(client);
    let _ = std::fs::remove_file(path);
}

/// A sink whose every write fails, standing in for a full disk (C9).
struct FailingSink;

impl LogSink for FailingSink {
    fn chunk(&mut self, _: bool, _: &[u8]) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "simulated ENOSPC",
        ))
    }

    fn finish(&mut self) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "simulated ENOSPC",
        ))
    }
}

#[test]
fn a_log_write_error_stops_capture_instead_of_the_session() {
    let mut log = Some(FailingSink);
    // C9: the failing write must fall through -- no Result to `?`, no
    // panic -- and the session keeps running.
    log_chunk(&mut log, "c1", false, b"hello\n");
    assert!(log.is_none(), "capture must stop after the first failure");
    // Idempotent: every later chunk is a no-op, so the operator gets one
    // warning per container instead of one per output chunk.
    log_chunk(&mut log, "c1", true, b"more\n");
    assert!(log.is_none());
}

#[test]
fn a_log_finish_error_stops_capture_instead_of_the_session() {
    let mut log = Some(FailingSink);
    log_finish(&mut log, "c1");
    assert!(
        log.is_none(),
        "a failed exit flush must not abort the session"
    );
    log_finish(&mut log, "c1");
}

#[test]
fn capture_survives_a_healthy_writer() {
    // The degrade must be edge-triggered: a writer that works is kept.
    let dir = std::env::temp_dir().join(format!("engine-session-log-{}", std::process::id()));
    let path = dir.join("c.log");
    let _ = std::fs::remove_file(&path);
    let mut log = Some(LogWriter::open(&path).expect("open log"));
    log_chunk(&mut log, "c1", false, b"line\n");
    assert!(log.is_some(), "a working writer is never dropped");
    log_finish(&mut log, "c1");
    assert!(log.is_some());
    let text = std::fs::read_to_string(&path).expect("log text");
    assert!(text.ends_with(" stdout F line\n"), "got {text:?}");
    drop(log);
    let _ = std::fs::remove_file(&path);
}

/// The real failure mode from the field: the log file is on a full
/// filesystem. `/dev/full` answers every write with ENOSPC.
#[test]
fn a_full_disk_degrades_log_capture_instead_of_aborting() {
    const FULL: &str = "/dev/full";
    if !std::path::Path::new(FULL).exists() {
        eprintln!("skipping: {FULL} is not present on this system");
        return;
    }
    let mut log = Some(LogWriter::open(std::path::Path::new(FULL)).expect("open /dev/full"));
    log_chunk(&mut log, "c-full", false, b"hello\n");
    assert!(
        log.is_none(),
        "ENOSPC must stop capture, never the container"
    );
    // The writer is gone, so nothing is retried against the full disk.
    log_chunk(&mut log, "c-full", true, b"more\n");
    log_finish(&mut log, "c-full");
}

#[test]
fn an_empty_handshake_is_a_clean_continue() {
    let (listener, client, path) = listening();
    let (server_side, _) = listener.accept().expect("accept");
    // Half-close: the engine sees EOF instead of a wedged read timeout.
    client
        .shutdown(std::net::Shutdown::Write)
        .expect("shutdown");
    assert_eq!(
        handle(server_side, &listener, &ctx(), &mut None).expect("session"),
        Outcome::Continue
    );
    drop(client);
    let _ = std::fs::remove_file(path);
}

#[test]
fn ungreeted_handshake_times_out_quickly_when_deadline_expired() {
    let (listener, _client, path) = listening();
    let (mut server_side, _) = listener.accept().expect("accept");
    server_side.set_nonblocking(true).expect("nonblocking");
    let mut fb = FrameBuffer::new();
    let past = Some(Instant::now() - Duration::from_millis(1));
    let err = poll_bounded(&mut fb, &mut server_side, past, None, &mut None)
        .expect_err("expired handshake deadline must fail");
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    let _ = std::fs::remove_file(path);
}

#[test]
fn greeted_idle_session_exits_promptly_on_ping_then_eof() {
    let (listener, mut client, path) = listening();
    let (server_side, _) = listener.accept().expect("accept");
    let ping = encode_json(&Request::Ping).unwrap();
    engine_proto::write_frame(&mut client, FrameKind::Json, &ping).unwrap();
    client.shutdown(std::net::Shutdown::Write).unwrap();
    let t0 = Instant::now();
    let out = handle(server_side, &listener, &ctx(), &mut None).expect("session");
    assert_eq!(out, Outcome::Continue);
    assert!(
        t0.elapsed() < Duration::from_millis(200),
        "must not busy-sleep"
    );
    assert!(matches!(recv_event(&mut client), Event::Pong { pid: None }));
    let _ = std::fs::remove_file(path);
}
