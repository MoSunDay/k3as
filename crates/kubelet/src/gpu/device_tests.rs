use std::collections::BTreeMap;

use super::*;

#[test]
fn logical_to_physical_mapping_matches_cuda_visible_devices_renumbering() {
    assert_eq!(logical_orlm_gpus_arg(&[2]), "0");
    assert_eq!(logical_to_physical_map(&[2]), vec![(0, 2)]);

    assert_eq!(logical_orlm_gpus_arg(&[0, 1]), "0,1");
    assert_eq!(logical_to_physical_map(&[0, 1]), vec![(0, 0), (1, 1)]);

    assert_eq!(logical_orlm_gpus_arg(&[1, 2]), "0,1");
    assert_eq!(logical_to_physical_map(&[1, 2]), vec![(0, 1), (1, 2)]);
}

#[test]
fn verify_nvidia_devices_checks_required_and_records_optional_nodes() {
    let dir = std::env::temp_dir().join(format!("init-pro-nvdev-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Missing all -> explicit GpuUnavailable with no-fallback message.
    let err = verify_nvidia_devices(&dir, &[0, 1]).unwrap_err();
    assert!(err.starts_with("GpuUnavailable:"), "{err}");
    assert!(err.contains("nvidiactl"), "{err}");
    assert!(err.contains("never falls back to containerd"), "{err}");

    // Populate required + one optional node.
    for name in [
        "nvidiactl",
        "nvidia-uvm",
        "nvidia0",
        "nvidia1",
        "nvidia-modeset",
    ] {
        std::fs::write(dir.join(name), b"").unwrap();
    }
    let plan = verify_nvidia_devices(&dir, &[0, 1]).expect("all required present");
    assert_eq!(plan.physical_indices, vec![0, 1]);
    assert_eq!(plan.logical_indices, vec![0, 1]);
    assert_eq!(plan.required_paths.len(), 4);
    assert_eq!(plan.optional_paths, vec![dir.join("nvidia-modeset")]);

    // Missing nvidia2 fails cleanly.
    let err2 = verify_nvidia_devices(&dir, &[2]).unwrap_err();
    assert!(err2.contains("nvidia2"), "{err2}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn inject_gpu_runtime_env_sets_canonical_nvidia_vars_and_overrides_stale() {
    let mut envs = vec![
        ("PATH".to_string(), "/usr/bin".to_string()),
        ("CUDA_VISIBLE_DEVICES".to_string(), "all".to_string()),
        ("NVIDIA_DRIVER_CAPABILITIES".to_string(), "all".to_string()),
    ];
    assert!(inject_gpu_runtime_env(
        &mut envs,
        GPU_RESOURCE_NVIDIA,
        &[1, 2]
    ));
    let map: BTreeMap<String, String> = envs.into_iter().collect();
    assert_eq!(
        map.get("CUDA_VISIBLE_DEVICES").map(String::as_str),
        Some("1,2")
    );
    assert_eq!(
        map.get(ENV_NVIDIA_VISIBLE_DEVICES).map(String::as_str),
        Some("1,2")
    );
    assert_eq!(
        map.get(ENV_NVIDIA_DRIVER_CAPABILITIES).map(String::as_str),
        Some("compute,utility")
    );
    assert_eq!(
        map.get(ENV_GPU_LOGICAL_INDICES).map(String::as_str),
        Some("0,1")
    );
    assert_eq!(map.get("PATH").map(String::as_str), Some("/usr/bin"));

    // AMD injects only HIP_VISIBLE_DEVICES.
    let mut amd = Vec::new();
    assert!(inject_gpu_runtime_env(&mut amd, GPU_RESOURCE_AMD, &[0]));
    assert_eq!(
        amd,
        vec![("HIP_VISIBLE_DEVICES".to_string(), "0".to_string())]
    );
}

#[test]
fn host_direct_launch_spec_combines_gpu_env_cgroup_limits_and_ro_model_mount() {
    use crate::engine::registry::Pending;
    use runtime::cri_json::{ContainerMetadata, ImageSpec, KeyValue, Mount, SandboxMetadata};
    use runtime::{ContainerConfig, PodSandboxConfig};

    let mut env_pairs = vec![("MODEL_DIR".to_string(), "/models".to_string())];
    assert!(inject_gpu_runtime_env(
        &mut env_pairs,
        GPU_RESOURCE_NVIDIA,
        &[2]
    ));

    let mut pending = Pending {
        ccfg: ContainerConfig {
            metadata: ContainerMetadata {
                name: "orlm".into(),
                attempt: 0,
            },
            image: ImageSpec { image: "/".into() },
            command: vec!["/usr/local/bin/orlm".into(), "serve".into()],
            envs: env_pairs
                .into_iter()
                .map(|(key, value)| KeyValue { key, value })
                .collect(),
            mounts: vec![Mount {
                container_path: "/models".into(),
                host_path: "/opt/models".into(),
                readonly: true,
            }],

            log_path: "orlm.0.log".into(),
            ..Default::default()
        },
        pcfg: PodSandboxConfig {
            metadata: SandboxMetadata {
                name: "llm-qwen".into(),
                namespace: "default".into(),
                uid: "uid-qwen".into(),
                attempt: 0,
            },
            log_directory: "/tmp/init-pro-gpu-dev-test-logs".into(),
            annotations: BTreeMap::from([("init-pro.io/rootfs".into(), "/".into())]),
            ..Default::default()
        },
        sandbox_id: "sb-gpu".into(),
    };

    pending.ccfg.linux.resources.cpu_period = 100_000;
    pending.ccfg.linux.resources.cpu_quota = 400_000;
    pending.ccfg.linux.resources.memory_limit_in_bytes = 8 * 1024 * 1024 * 1024;
    let launch = crate::engine::spec::merge_launch(&pending.ccfg, None, None).unwrap();
    let cs =
        crate::engine::spec::container_spec("c-gpu", Path::new("/"), &pending, None, launch, true)
            .unwrap();
    assert!(cs.host_root);
    assert_eq!(cs.memory_max, Some(8 * 1024 * 1024 * 1024));
    assert_eq!(cs.cpu_max.as_deref(), Some("400000 100000"));
    assert_eq!(cs.mounts.len(), 1);
    assert!(cs.mounts[0].readonly);
    assert_eq!(cs.mounts[0].source, "/opt/models");
    assert!(cs.env.iter().any(|e| e == "CUDA_VISIBLE_DEVICES=2"));
    assert!(cs
        .env
        .iter()
        .any(|e| e == "NVIDIA_DRIVER_CAPABILITIES=compute,utility"));
    assert!(cs.env.iter().any(|e| e == "INIT_PRO_GPU_LOGICAL_INDICES=0"));
    let _ = std::fs::remove_dir_all("/tmp/init-pro-gpu-dev-test-logs");
}
