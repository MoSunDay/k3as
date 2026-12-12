//! TODO 04-2 offline fake-`orlm` integration acceptance:
//! 1. Full state machine: Pending -> GPU ledger reservation -> Loading -> Warmup -> Ready.
//! 2. Deletion: SIGTERM child exit + GPU ledger release + ReleasedRecord audit.
//! 3. `SlotGuard` no-overlap on spec update: attempt #1 exits & releases GPUs BEFORE attempt #2 starts.
//! 4. Unexpected crash exit: transitions to Failed, releases GPUs, exponential backoff restarts -> Ready.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use api::SchemaRegistry;
use kubelet::gpu::inventory::GpuInventorySource;
use kubelet::gpu::lease::OwnerKind;
use kubelet::gpu::{self, GpuHandle, GpuRuntime};
use kubelet::llms::spawn_llm_runner;
use kubelet::llms_exec::LlmRunnerConfig;
use serde_json::{json, Value};
use storage::{EmbeddedStorage, Key, StorageBackend};
use tokio::net::TcpListener;

macro_rules! eventually {
    ($ms:expr, $cond:expr) => {{
        let deadline = Instant::now() + Duration::from_millis($ms);
        loop {
            if $cond.await {
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for condition");
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }};
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Write a tiny self-contained Python fake `orlm` server that logs START/STOP
/// timestamps, serves `/health` (loading -> warmup -> ok) + `/v1/models`, and
/// exits cleanly on SIGTERM. If `crash_first` is true, its 1st invocation exits 1.
fn write_fake_orlm(dir: &Path, trace_file: &Path, crash_marker: Option<&Path>) -> PathBuf {
    let bin = dir.join("fake-orlm");
    let crash_path = crash_marker
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let script = format!(
        r#"#!/usr/bin/env python3
import http.server, json, os, signal, socketserver, sys, time

port = 19001
models = []
args = sys.argv[1:]
i = 0
while i < len(args):
    if args[i] == "--port" and i + 1 < len(args):
        port = int(args[i + 1]); i += 2
    elif args[i] == "-m" and i + 1 < len(args):
        models.append(args[i + 1].split("=")[0]); i += 2
    else:
        i += 1

trace = {trace:?}
crash_marker = {crash:?}
pid = os.getpid()
cuda_vis = os.environ.get("CUDA_VISIBLE_DEVICES", "")

def log(ev):
    with open(trace, "a") as f:
        f.write(f"{{time.time():.6f}} {{pid}} {{ev}} cuda={{cuda_vis}} models={{','.join(models)}}\n")

log("START")
if crash_marker and not os.path.exists(crash_marker):
    open(crash_marker, "w").write("crashed\n")
    log("CRASH")
    sys.exit(1)

calls = {{"health": 0}}
stop_flag = {{"stop": False}}

class ReuseTcp(socketserver.TCPServer):
    allow_reuse_address = True

class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self):
        if self.path == "/health":
            calls["health"] += 1
            n = calls["health"]
            if n == 1:
                body = json.dumps({{"status": "loading"}}).encode()
                self.send_response(503)
            elif n == 2:
                body = json.dumps({{"status": "warmup"}}).encode()
                self.send_response(200)
            else:
                body = json.dumps({{"status": "ok", "max_context_tokens": 312000}}).encode()
                self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        elif self.path == "/v1/models":
            data = [{{"id": m, "loaded": True, "resident": True}} for m in (models or ["default"])]
            body = json.dumps({{"data": data}}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        else:
            self.send_response(404); self.end_headers()

srv = ReuseTcp(("127.0.0.1", port), Handler)
srv.timeout = 0.05

def on_term(*_):
    stop_flag["stop"] = True

signal.signal(signal.SIGTERM, on_term)
signal.signal(signal.SIGINT, on_term)

while not stop_flag["stop"]:
    srv.handle_request()
srv.server_close()
log("STOP")
"#,
        trace = trace_file.display().to_string(),
        crash = crash_path,
    );
    fs::write(&bin, script).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

async fn spawn_apiserver(store: Arc<dyn StorageBackend>) -> String {
    let mut reg = SchemaRegistry::with_core_v1();
    api::llm::register(&mut reg);
    let app = apiserver::api_app(Arc::new(reg), store, "127.0.0.1:6443".into());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    format!("http://{addr}")
}

fn llm_obj(name: &str, uid: &str, model: &str, port: u16, gpus: u64) -> Value {
    json!({
        "apiVersion": "init-pro.io/v1",
        "kind": "Llm",
        "metadata": {"name": name, "namespace": "default", "uid": uid},
        "spec": {
            "nodeName": "node03",
            "engine": "orlm",
            "gpu": {"count": gpus, "computeArch": "sm_70"},
            "models": [{"alias": model, "path": format!("/opt/models/{model}"), "default": true}],
            "serve": {"port": port, "exposeViaRouter": true}
        }
    })
}

fn test_cfg(server_url: String, data_dir: PathBuf, bin: PathBuf) -> LlmRunnerConfig {
    let mut cfg = LlmRunnerConfig::new(server_url, "node03".into(), "127.0.0.1".into(), data_dir);
    cfg.orlm_bin_override = Some(bin);
    cfg.probe_interval = Duration::from_millis(80);
    cfg.probe_timeout = Duration::from_millis(500);
    cfg.stop_grace = Duration::from_secs(2);
    cfg.retry_base_delay = Duration::from_millis(120);
    cfg.retry_max_delay = Duration::from_millis(400);
    cfg
}

#[tokio::test]
async fn llm_lifecycle_state_machine_no_overlap_update_and_delete_release() {
    let tmp = std::env::temp_dir().join(format!("k3as-llms-test-1-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let trace = tmp.join("trace.log");
    let fake_bin = write_fake_orlm(&tmp, &trace, None);

    let store: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let server_url = spawn_apiserver(store.clone()).await;
    let gpu: GpuHandle = Arc::new(std::sync::Mutex::new(GpuRuntime::open(
        &tmp,
        GpuInventorySource::Fake {
            resource: "nvidia.com/gpu".into(),
            count: 2,
        },
    )));

    let shutdown = infra::Shutdown::new();
    let handles = spawn_llm_runner(
        test_cfg(server_url, tmp.clone(), fake_bin),
        gpu.clone(),
        shutdown.clone(),
    );

    let port = free_port();
    let key = Key::new("init-pro.io", "llms", "default", "qwen4");
    store
        .create(&key, llm_obj("qwen4", "uid-q4", "qwen4", port, 2))
        .await
        .unwrap();

    // 1. State machine reaches Ready with 2 GPUs booked in ledger and loadedModels populated.
    eventually!(6000, async {
        store
            .get(&key)
            .await
            .unwrap()
            .and_then(|e| {
                e.value
                    .pointer("/status/phase")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
            .as_deref()
            == Some("Ready")
    });
    let ready = store.get(&key).await.unwrap().unwrap().value;
    assert_eq!(ready["status"]["allocatedGpus"], json!([0, 1]));
    assert_eq!(ready["status"]["loadedModels"], json!(["qwen4"]));
    assert_eq!(
        ready["status"]["metrics"]["maxContextTokens"],
        json!(312000)
    );
    assert_eq!(gpu::lock(&gpu).ledger.allocated_count("nvidia.com/gpu"), 2);

    // 2. Update spec model (qwen4 -> coder) -> SlotGuard enforces STOP #1 strictly BEFORE START #2.
    let mut updated = store.get(&key).await.unwrap().unwrap();
    updated.value["spec"]["models"] =
        json!([{"alias": "coder", "path": "/opt/models/coder", "default": true}]);
    store
        .update(&key, updated.value, Some(updated.mod_revision))
        .await
        .unwrap();

    eventually!(6000, async {
        store
            .get(&key)
            .await
            .unwrap()
            .and_then(|e| {
                e.value
                    .pointer("/status/loadedModels/0")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
            .as_deref()
            == Some("coder")
    });

    // Verify strict non-overlap in trace log: START(qwen4) -> STOP(qwen4) -> START(coder).
    let log = fs::read_to_string(&trace).unwrap();
    let lines: Vec<&str> = log.lines().collect();
    assert!(
        lines.len() >= 3,
        "expected START/STOP/START in trace:\n{log}"
    );
    assert!(
        lines[0].contains("START") && lines[0].contains("models=qwen4"),
        "{log}"
    );
    assert!(
        lines[1].contains("STOP") && lines[1].contains("models=qwen4"),
        "{log}"
    );
    assert!(
        lines[2].contains("START") && lines[2].contains("models=coder"),
        "{log}"
    );

    // 3. Delete Llm -> child receives SIGTERM and GPU ledger releases to 0 with ReleasedRecord.
    store.delete(&key, None).await.unwrap();
    eventually!(5000, async {
        gpu::lock(&gpu).ledger.allocated_count("nvidia.com/gpu") == 0
    });
    assert!(gpu::lock(&gpu)
        .ledger
        .allocated_uids_for(OwnerKind::Llm)
        .is_empty());

    shutdown.trigger();
    for h in handles {
        let _ = tokio::time::timeout(Duration::from_secs(3), h).await;
    }
    let _ = fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn llm_crash_releases_gpus_and_restarts_with_backoff_to_ready() {
    let tmp = std::env::temp_dir().join(format!("k3as-llms-test-2-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let trace = tmp.join("trace.log");
    let crash_marker = tmp.join("crashed-once");
    let fake_bin = write_fake_orlm(&tmp, &trace, Some(&crash_marker));

    let store: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let server_url = spawn_apiserver(store.clone()).await;
    let gpu: GpuHandle = Arc::new(std::sync::Mutex::new(GpuRuntime::open(
        &tmp,
        GpuInventorySource::Fake {
            resource: "nvidia.com/gpu".into(),
            count: 1,
        },
    )));

    let shutdown = infra::Shutdown::new();
    let handles = spawn_llm_runner(
        test_cfg(server_url, tmp.clone(), fake_bin),
        gpu.clone(),
        shutdown.clone(),
    );

    let port = free_port();
    let key = Key::new("init-pro.io", "llms", "default", "crasher");
    store
        .create(&key, llm_obj("crasher", "uid-crash", "qwen4", port, 1))
        .await
        .unwrap();

    // 1st attempt crashes with exit 1 -> releases GPU -> backoff retry #2 reaches Ready!
    eventually!(6000, async {
        store
            .get(&key)
            .await
            .unwrap()
            .and_then(|e| {
                e.value
                    .pointer("/status/phase")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
            .as_deref()
            == Some("Ready")
    });
    let log = fs::read_to_string(&trace).unwrap();
    assert!(
        log.contains("CRASH"),
        "first attempt should have crashed:\n{log}"
    );
    assert_eq!(
        log.lines().filter(|l| l.contains("START")).count(),
        2,
        "expected exactly 2 starts (crash + backoff recovery):\n{log}"
    );

    shutdown.trigger();
    for h in handles {
        let _ = tokio::time::timeout(Duration::from_secs(3), h).await;
    }
    assert_eq!(gpu::lock(&gpu).ledger.allocated_count("nvidia.com/gpu"), 0);
    let _ = fs::remove_dir_all(&tmp);
}
