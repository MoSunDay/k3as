//! TODO 04-4 integration acceptance:
//! 1. `/health` + `/v1/models` (`gpu_resident`/`ram_cached`) + Prometheus `/metrics`
//!    scraping and debounced writeback into `Llm.status.metrics`.
//! 2. Zero-restart declarative hot-swap via `spec.runtime.defaultModel` and
//!    `init-pro.io/llm-{unload-models,load-model}` annotations calling ORLM
//!    `POST /v1/models/{unload,load}` while keeping ONE PID and preserving
//!    `crossModelSessions` (`salt_context` intact).
//! 3. Graceful `Terminating` drain: on deletion, `Llm.status.phase` becomes
//!    `Terminating` BEFORE `SIGTERM`, holds shutdown while `orlm_requests_inflight > 0`,
//!    then delivers `SIGTERM` once inflight drops to `0` and releases GPUs.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use api::SchemaRegistry;
use kubelet::gpu::inventory::GpuInventorySource;
use kubelet::gpu::{self, GpuHandle, GpuRuntime};
use kubelet::llms::spawn_llm_runner;
use kubelet::llms_exec::LlmRunnerConfig;
use kubelet::llms_metrics::{ANNOTATION_LOAD_MODEL, ANNOTATION_UNLOAD_MODELS};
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

fn write_stateful_orlm(dir: &Path, trace_file: &Path, inflight_file: &Path) -> PathBuf {
    let bin = dir.join("fake-orlm-hotswap");
    let script = format!(
        r#"#!/usr/bin/env python3
import http.server, json, os, signal, socketserver, sys, time

port, models, default_model = 19101, [], None
args, i = sys.argv[1:], 0
while i < len(args):
    if args[i] == "--port" and i + 1 < len(args):
        port = int(args[i + 1]); i += 2
    elif args[i] == "-m" and i + 1 < len(args):
        models.append(args[i + 1].split("=")[0]); i += 2
    elif args[i] == "--default-model" and i + 1 < len(args):
        default_model = args[i + 1]; i += 2
    else:
        i += 1

trace, inflight_file, pid = {trace:?}, {inflight:?}, os.getpid()
st = {{"loaded": [default_model or models[0]], "swaps": 0, "sessions": 3, "sw_s": 0.0, "stop": False}}
def log(ev): open(trace, "a").write(f"{{time.time():.6f}} {{pid}} {{ev}}\n")
def inflight():
    try: return int(open(inflight_file).read().strip())
    except Exception: return 0
log("START")

class Tcp(socketserver.TCPServer):
    allow_reuse_address = True

class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def send_j(self, code, payload):
        b = json.dumps(payload).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)
    def do_GET(self):
        if self.path == "/health":
            ram = [m for m in models if m not in st["loaded"]]
            self.send_j(200, {{"status":"ok","max_context_tokens":312000,"loaded_models":st["loaded"],"ram_models":ram,"active_sessions":st["sessions"]}})
        elif self.path == "/v1/models":
            data = [{{"id":m,"object":"model","owned_by":"orlm","status":"gpu_resident" if m in st["loaded"] else "ram_cached","in_host_ram":True}} for m in models]
            self.send_j(200, {{"object":"list","data":data}})
        elif self.path == "/metrics":
            prom = (
                f"orlm_requests_inflight {{inflight()}}\n"
                "orlm_ema_decode_tokens_per_second 48.74\n"
                "orlm_gpu_kv_utilization_ratio 0.4265\n"
                "orlm_salt_cache_hit_token_ratio 0.8732\n"
                f"orlm_model_switches_total {{st['swaps']}}\n"
                "orlm_active_contexts 5\n"
                f"orlm_cross_model_sessions {{st['sessions']}}\n"
                f"orlm_last_model_switch_seconds {{st['sw_s']:.6f}}\n"
                "orlm_max_context_tokens 312000\n"
            ).encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/plain; version=0.0.4")
            self.send_header("Content-Length", str(len(prom)))
            self.end_headers()
            self.wfile.write(prom)
        else:
            self.send_response(404); self.end_headers()
    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers.get("Content-Length","0"))).decode() or "{{}}")
        alias = req.get("model", "")
        if alias not in models:
            return self.send_j(404, {{"error":"model not found"}})
        if self.path == "/v1/models/load":
            st["loaded"] = [alias]; st["swaps"] += 1; st["sw_s"] = 0.115
            log(f"ADMIN_LOAD model={{alias}} sessions={{st['sessions']}}")
            self.send_j(200, {{"status":"gpu_resident","model":alias,"switch_ms":115.0,"evicted_salt_contexts":2,"max_context_tokens":312000}})
        elif self.path == "/v1/models/unload":
            st["loaded"] = [m for m in st["loaded"] if m != alias]
            log(f"ADMIN_UNLOAD model={{alias}} sessions={{st['sessions']}}")
            self.send_j(200, {{"status":"ram_cached","model":alias,"switch_ms":12.0,"evicted_salt_contexts":0,"max_context_tokens":312000}})
        else:
            self.send_response(404); self.end_headers()

def on_term(*_):
    log(f"SIGTERM inflight={{inflight()}}")
    st["stop"] = True
signal.signal(signal.SIGTERM, on_term)
srv = Tcp(("127.0.0.1", port), H)
srv.timeout = 0.05
while not st["stop"]:
    srv.handle_request()
srv.server_close()
log("STOP")
"#,
        trace = trace_file.display().to_string(),
        inflight = inflight_file.display().to_string(),
    );
    fs::write(&bin, script).unwrap();
    let mut perms = fs::metadata(&bin).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&bin, perms).unwrap();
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

async fn read_doc(store: &Arc<dyn StorageBackend>, key: &Key) -> Option<Value> {
    store.get(key).await.ok().flatten().map(|e| e.value)
}

fn multimodel_llm(uid: &str, port: u16, default_model: &str) -> Value {
    json!({
        "apiVersion": "init-pro.io/v1",
        "kind": "Llm",
        "metadata": { "name": "orlm-pool", "namespace": "ai", "uid": uid },
        "spec": {
            "engine": "orlm",
            "nodeName": "gpu-node-03",
            "gpu": { "count": 2, "resource": "nvidia.com/gpu" },
            "models": [
                { "alias": "qwen4", "path": "/opt/models/qwen4", "default": true },
                { "alias": "coder", "path": "/opt/models/coder", "default": false }
            ],
            "runtime": { "keepInRam": true, "defaultModel": default_model },
            "serve": { "port": port }
        }
    })
}

#[tokio::test]
async fn metrics_writeback_zero_restart_hotswap_and_terminating_drain() {
    let tmp = std::env::temp_dir().join(format!("k3as-llm-04-4-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let trace = tmp.join("trace.log");
    let inflight = tmp.join("inflight.txt");
    fs::write(&inflight, "1\n").unwrap();
    let fake_bin = write_stateful_orlm(&tmp, &trace, &inflight);
    let orlm_port = free_port();

    let store: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
    let url = spawn_apiserver(store.clone()).await;
    let gpu: GpuHandle = Arc::new(std::sync::Mutex::new(GpuRuntime::open(
        &tmp,
        GpuInventorySource::Fake {
            resource: "nvidia.com/gpu".into(),
            count: 2,
        },
    )));

    let shutdown = infra::Shutdown::new();
    let mut cfg = LlmRunnerConfig::new(url, "gpu-node-03".into(), "127.0.0.1".into(), tmp.clone());
    cfg.orlm_bin_override = Some(fake_bin);
    cfg.probe_interval = Duration::from_millis(60);
    cfg.metrics_debounce = Duration::from_millis(80);
    cfg.drain_timeout = Duration::from_secs(5);
    cfg.drain_poll = Duration::from_millis(40);
    cfg.stop_grace = Duration::from_secs(2);
    let handles = spawn_llm_runner(cfg, gpu.clone(), shutdown.clone());

    let key = Key::new("init-pro.io", "llms", "ai", "orlm-pool");
    store
        .create(&key, multimodel_llm("uid-pool-1", orlm_port, "qwen4"))
        .await
        .unwrap();

    // 1. Reaches Ready with /v1/models residency + Prometheus /metrics summary.
    eventually!(5000, async {
        read_doc(&store, &key).await.is_some_and(|v| {
            v.pointer("/status/phase").and_then(Value::as_str) == Some("Ready")
                && v.pointer("/status/metrics/tokensPerSec")
                    .and_then(Value::as_f64)
                    == Some(48.7)
        })
    });
    let ready = read_doc(&store, &key).await.unwrap();
    assert_eq!(
        ready.pointer("/status/loadedModels"),
        Some(&json!(["qwen4"]))
    );
    assert_eq!(
        ready.pointer("/status/residentModels"),
        Some(&json!(["qwen4", "coder"]))
    );
    assert_eq!(
        ready.pointer("/status/metrics/activeBatch"),
        Some(&json!(1))
    );
    assert_eq!(
        ready.pointer("/status/metrics/kvCacheUsagePct"),
        Some(&json!(42.7))
    );
    assert_eq!(
        ready.pointer("/status/metrics/cacheSaltHitRatioPct"),
        Some(&json!(87.3))
    );
    assert_eq!(
        ready.pointer("/status/metrics/crossModelSessions"),
        Some(&json!(3))
    );

    // 2. Declarative hot-swap via spec.runtime.defaultModel (NO process restart!).
    let mut v2 = read_doc(&store, &key).await.unwrap();
    v2["spec"]["runtime"]["defaultModel"] = json!("coder");
    store.update(&key, v2, None).await.unwrap();

    eventually!(5000, async {
        read_doc(&store, &key).await.is_some_and(|v| {
            v.pointer("/status/phase").and_then(Value::as_str) == Some("Ready")
                && v.pointer("/status/loadedModels") == Some(&json!(["coder"]))
        })
    });
    let swapped = read_doc(&store, &key).await.unwrap();
    assert_eq!(
        swapped.pointer("/status/metrics/modelSwapsTotal"),
        Some(&json!(1))
    );
    assert_eq!(
        swapped.pointer("/status/metrics/crossModelSessions"),
        Some(&json!(3))
    );

    // 3. Explicit unload + load annotations: still the exact same single PID!
    let mut v3 = read_doc(&store, &key).await.unwrap();
    v3["metadata"]["annotations"] = json!({
        ANNOTATION_UNLOAD_MODELS: "coder",
        ANNOTATION_LOAD_MODEL: "qwen4",
    });
    store.update(&key, v3, None).await.unwrap();

    eventually!(5000, async {
        read_doc(&store, &key).await.is_some_and(|v| {
            v.pointer("/status/phase").and_then(Value::as_str) == Some("Ready")
                && v.pointer("/status/loadedModels") == Some(&json!(["qwen4"]))
        })
    });

    let mid = fs::read_to_string(&trace).unwrap();
    assert_eq!(
        mid.lines().filter(|l| l.contains(" START")).count(),
        1,
        "hot-swap must NOT restart ORLM:\n{mid}"
    );
    assert!(mid.contains("ADMIN_LOAD model=coder"), "{mid}");
    assert!(mid.contains("ADMIN_UNLOAD model=coder"), "{mid}");
    assert!(mid.contains("ADMIN_LOAD model=qwen4"), "{mid}");

    // 4. Graceful Terminating drain: hold 2 inflight requests, mark deleting, verify
    //    phase=Terminating BEFORE SIGTERM, then drop inflight to 0 -> SIGTERM + GPU release!
    fs::write(&inflight, "2\n").unwrap();
    let mut v4 = read_doc(&store, &key).await.unwrap();
    v4["metadata"]["deletionTimestamp"] = json!("2026-12-12T04:30:00Z");
    store.update(&key, v4, None).await.unwrap();

    eventually!(3000, async {
        read_doc(&store, &key).await.is_some_and(|v| {
            v.pointer("/status/phase").and_then(Value::as_str) == Some("Terminating")
        })
    });
    tokio::time::sleep(Duration::from_millis(160)).await;
    let during_drain = fs::read_to_string(&trace).unwrap();
    assert!(
        !during_drain.contains("SIGTERM"),
        "SIGTERM fired before inflight drained:\n{during_drain}"
    );

    fs::write(&inflight, "0\n").unwrap();
    eventually!(4000, async {
        gpu::lock(&gpu).ledger.allocated_count("nvidia.com/gpu") == 0
    });
    let final_trace = fs::read_to_string(&trace).unwrap();
    assert!(final_trace.contains("SIGTERM inflight=0"), "{final_trace}");
    assert!(final_trace.contains("STOP"), "{final_trace}");

    shutdown.trigger();
    for h in handles {
        let _ = tokio::time::timeout(Duration::from_secs(2), h).await;
    }
    let _ = fs::remove_dir_all(&tmp);
}
