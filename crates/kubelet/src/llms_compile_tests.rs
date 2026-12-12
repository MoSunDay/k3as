//! Pure unit tests for `LlmSpec -> Engine ContainerSpec` compilation (TODO **04-3**).

use std::path::Path;

use serde_json::json;

use super::*;
use crate::llms_spec::parse_llm_record;

#[test]
fn single_model_single_gpu_cli_mounts_and_env() {
    let obj = json!({
        "apiVersion": "init-pro.io/v1",
        "kind": "Llm",
        "metadata": {"name": "coder", "namespace": "ai", "uid": "uid-coder"},
        "spec": {
            "nodeName": "node03",
            "gpu": {"count": 1, "deviceIndices": [2]},
            "models": [{
                "alias": "qwen-coder",
                "path": "/models/qwen-coder.gguf",
                "mtpDraft": 0,
                "precision": "bf16",
                "default": true
            }],
            "runtime": {"maxBatch": 4, "cudaGraph": false},
            "serve": {"port": 9003}
        }
    });
    let rec = parse_llm_record(&obj).unwrap();
    let (pcfg, ccfg, spill) = compile_llm_cri_configs(
        &rec,
        Path::new("/opt/k3as/agent/bin/orlm"),
        &[2],
        "0.0.0.0",
        9003,
        Path::new("/opt/k3as/agent"),
        Path::new("/opt/k3as/agent/pods"),
        "2026-12-12",
        0,
    );

    // Physical GPU 2 goes to CUDA_VISIBLE_DEVICES; container sees logical --gpu 0!
    assert_eq!(ccfg.command, vec!["/opt/k3as/agent/bin/orlm"]);
    assert_eq!(
        ccfg.args,
        vec![
            "serve",
            "--host",
            "0.0.0.0",
            "--port",
            "9003",
            "--gpu",
            "0",
            "-m",
            "qwen-coder=/models/qwen-coder.gguf@no-mtp;bf16-dense",
            "--default-model",
            "qwen-coder",
            "--no-mtp",
            "--max-batch",
            "4",
            "--no-cuda-graph",
        ]
    );
    assert!(ccfg
        .envs
        .iter()
        .any(|kv| kv.key == "CUDA_VISIBLE_DEVICES" && kv.value == "2"));
    assert!(ccfg
        .envs
        .iter()
        .any(|kv| kv.key == "INIT_PRO_GPU_LOGICAL_INDICES" && kv.value == "0"));

    // Model file -> parent dir mounted :ro; spill mounted :rw isolated per ns/name.
    assert_eq!(spill, Path::new("/opt/k3as/agent/llms/spill/ai/coder"));
    assert!(ccfg
        .mounts
        .iter()
        .any(|m| m.host_path == "/models" && m.readonly));
    assert!(ccfg
        .mounts
        .iter()
        .any(|m| m.host_path == "/opt/k3as/agent/llms/spill/ai/coder" && !m.readonly));

    // Q60 host-direct annotation + log_rotate layout + workload kind label.
    assert_eq!(
        pcfg.annotations.get(ROOTFS_ANNOTATION).map(String::as_str),
        Some("/")
    );
    assert_eq!(
        pcfg.labels.get(LABEL_WORKLOAD_KIND).map(String::as_str),
        Some("Llm")
    );
    assert_eq!(
        pcfg.log_directory,
        "/opt/k3as/agent/pods/uid-coder/2026-12-12"
    );
    assert_eq!(ccfg.log_path, "orlm.0.log");
}

#[test]
fn multi_model_two_gpu_pp_mixed_affinity_spill_and_ram_headroom() {
    let obj = json!({
        "apiVersion": "init-pro.io/v1",
        "kind": "Llm",
        "metadata": {"name": "qwen4", "namespace": "default", "uid": "uid-q4"},
        "spec": {
            "nodeName": "node03",
            "resources": {
                "requests": {"cpu": "4", "memory": "16Gi"},
                "limits": {"cpu": "8", "memory": "24Gi"}
            },
            "gpu": {"count": 2, "computeArch": "sm_70"},
            "models": [
                {
                    "alias": "qwen4",
                    "path": "/models/Qwen4-35B-A3B-FP8",
                    "gpuPartition": "0,1",
                    "mtpDraft": 5,
                    "precision": "fp8",
                    "default": true
                },
                {
                    "alias": "qwen38",
                    "path": "/models/Qwen3.8-27B-FP8",
                    "gpuPartition": "0,1",
                    "mtpDraft": 3,
                    "precision": "fp8"
                }
            ],
            "runtime": {
                "adaptiveMtp": true,
                "cudaGraph": true,
                "maxBatch": 6,
                "hostRamGb": 32,
                "maxContexts": 16,
                "spillDir": "/mnt/pool/orlm-spill",
                "lazyGpu": true,
                "keepInRam": true,
                "pinModelWeights": true
            },
            "serve": {"port": 9001}
        }
    });
    let rec = parse_llm_record(&obj).unwrap();
    let (_pcfg, ccfg, spill) = compile_llm_cri_configs(
        &rec,
        Path::new("/opt/orlm/zig-out/bin/orlm"),
        &[1, 2],
        "0.0.0.0",
        9001,
        Path::new("/opt/k3as/agent"),
        Path::new("/opt/k3as/agent/pods"),
        "2026-12-12",
        1,
    );

    assert_eq!(spill, Path::new("/mnt/pool/orlm-spill/default/qwen4"));
    assert_eq!(
        ccfg.args,
        vec![
            "serve",
            "--host",
            "0.0.0.0",
            "--port",
            "9001",
            "--gpus",
            "0,1",
            "-m",
            "qwen4=/models/Qwen4-35B-A3B-FP8@gpus=0,1;mtp=5;fp8-dense",
            "-m",
            "qwen38=/models/Qwen3.8-27B-FP8@gpus=0,1;mtp=3;fp8-dense",
            "--default-model",
            "qwen4",
            "--host-ram-gb",
            "32",
            "--max-contexts",
            "16",
            "--max-batch",
            "6",
            "--adaptive-mtp",
            "--cuda-graph",
            "--spill-dir",
            "/mnt/pool/orlm-spill/default/qwen4",
            "--lazy-gpu",
            "--keep-in-ram",
            "--pin-model-weights",
        ]
    );

    // Physical [1, 2] -> CUDA_VISIBLE_DEVICES=1,2, logical=0,1
    assert!(ccfg
        .envs
        .iter()
        .any(|kv| kv.key == "CUDA_VISIBLE_DEVICES" && kv.value == "1,2"));
    assert!(ccfg
        .envs
        .iter()
        .any(|kv| kv.key == "INIT_PRO_GPU_LOGICAL_INDICES" && kv.value == "0,1"));

    // Both model directories mounted :ro; isolated spill dir mounted :rw.
    assert!(ccfg
        .mounts
        .iter()
        .any(|m| m.host_path == "/models/Qwen4-35B-A3B-FP8" && m.readonly));
    assert!(ccfg
        .mounts
        .iter()
        .any(|m| m.host_path == "/models/Qwen3.8-27B-FP8" && m.readonly));
    assert!(ccfg
        .mounts
        .iter()
        .any(|m| m.host_path == "/mnt/pool/orlm-spill/default/qwen4" && !m.readonly));

    // cgroup v2 CPU quota active AND memory limit raised to >= (32 + 8) = 40 GiB!
    assert_eq!(ccfg.linux.resources.cpu_period, 100_000);
    assert_eq!(ccfg.linux.resources.cpu_quota, 800_000);
    assert_eq!(
        ccfg.linux.resources.memory_limit_in_bytes,
        40_i64 * 1024 * 1024 * 1024
    );
    assert_eq!(ccfg.log_path, "orlm.1.log");
}

#[test]
fn fixed_mtp_emitted_when_mtp_enabled_without_adaptive() {
    let obj = json!({
        "apiVersion": "init-pro.io/v1",
        "kind": "Llm",
        "metadata": {"name": "m1", "namespace": "default"},
        "spec": {
            "gpu": {"count": 1},
            "models": [{"alias": "m1", "path": "/models/m1", "mtpDraft": 3}],
            "runtime": {"adaptiveMtp": false, "cudaGraph": true}
        }
    });
    let rec = parse_llm_record(&obj).unwrap();
    let argv = compile_orlm_argv(&rec, &[0], "0.0.0.0", 9001, None);
    assert!(argv.contains(&"--mtp-draft".to_string()));
    assert!(argv.contains(&"3".to_string()));
    assert!(argv.contains(&"--fixed-mtp".to_string()));
    assert!(argv.contains(&"--cuda-graph".to_string()));
}
