use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use engine_proto::{
    decode_json, encode_json, read_frame, write_frame, ContainerSpec, Event, FrameKind, Request,
};

fn init_pro_bin() -> PathBuf {
    if let Ok(p) = std::env::var("INIT_PRO_BIN") {
        return PathBuf::from(p);
    }
    let rel = PathBuf::from("/root/k3as/target/release/init-pro");
    if rel.exists() {
        return rel;
    }
    PathBuf::from("/root/k3as/target/debug/init-pro")
}

fn read_voluntary_ctxt_switches(pid: u32) -> u64 {
    let text = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    text.lines()
        .find_map(|l| l.strip_prefix("voluntary_ctxt_switches:"))
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

#[test]
#[ignore]
fn bench_engine_idle_wakeups_and_midrun_ping() {
    let bin = init_pro_bin();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("k3as-perf-eng-{nanos}"));
    std::fs::create_dir_all(&dir).unwrap();

    // 1. Idle --pause engine wakeups over 1.0s
    let pause_sock = dir.join("pause.sock");
    let mut pause_child = Command::new(&bin)
        .args([
            "engine",
            "serve",
            "--socket",
            pause_sock.to_str().unwrap(),
            "--pause",
            "--host-net",
            "--exit-on-stdin-eof",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn pause engine");
    for _ in 0..200 {
        if pause_sock.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(100));
    let sw0 = read_voluntary_ctxt_switches(pause_child.id());
    std::thread::sleep(Duration::from_secs(1));
    let sw1 = read_voluntary_ctxt_switches(pause_child.id());
    let idle_wakeups_per_sec = sw1.saturating_sub(sw0);
    let _ = pause_child.kill();
    let _ = pause_child.wait();

    // 2. Mid-run Ping latency while silent host-root container sleeps
    let run_sock = dir.join("run.sock");
    let mut run_child = Command::new(&bin)
        .args([
            "engine",
            "serve",
            "--socket",
            run_sock.to_str().unwrap(),
            "--exit-on-stdin-eof",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn run engine");
    for _ in 0..200 {
        if run_sock.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut stream = std::os::unix::net::UnixStream::connect(&run_sock).expect("connect");
    let mut spec = ContainerSpec::new("bench-c1", "/", vec!["/bin/sleep".into(), "10".into()]);
    spec.host_root = true;
    let run_req = encode_json(&Request::Run { spec }).unwrap();
    write_frame(&mut stream, FrameKind::Json, &run_req).unwrap();
    loop {
        let f = read_frame(&mut stream).unwrap().expect("started frame");
        if f.kind == FrameKind::Json {
            if let Ok(Event::Started { .. }) = decode_json::<Event>(&f.payload) {
                break;
            }
        }
    }
    let ping_req = encode_json(&Request::Ping).unwrap();
    let mut latencies_ms = Vec::new();
    for _ in 0..10 {
        // Stagger slightly so we hit the middle of any sleep slice
        std::thread::sleep(Duration::from_millis(7));
        let t0 = Instant::now();
        write_frame(&mut stream, FrameKind::Json, &ping_req).unwrap();
        loop {
            let f = read_frame(&mut stream).unwrap().expect("pong frame");
            if f.kind == FrameKind::Json {
                if let Ok(Event::Pong { .. }) = decode_json::<Event>(&f.payload) {
                    break;
                }
            }
        }
        latencies_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    let shut_req = encode_json(&Request::Shutdown).unwrap();
    let _ = write_frame(&mut stream, FrameKind::Json, &shut_req);
    let _ = run_child.kill();
    let _ = run_child.wait();
    let _ = std::fs::remove_dir_all(&dir);

    let avg_ping_ms = latencies_ms.iter().sum::<f64>() / latencies_ms.len() as f64;
    let max_ping_ms = latencies_ms.iter().cloned().fold(0.0_f64, f64::max);
    println!(
        "BENCH_JSON: {{\"bench\":\"engine\",\"idle_wakeups_per_sec\":{idle_wakeups_per_sec},\"midrun_ping_avg_ms\":{avg_ping_ms:.3},\"midrun_ping_max_ms\":{max_ping_ms:.3}}}"
    );
}
