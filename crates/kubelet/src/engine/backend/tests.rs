use super::*;

pub(super) fn temp_data_dir(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "init-pro-engine-backend-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

pub(super) fn sandbox_entry(dir: &Path, id: &str, state: &str) -> Entry {
    Entry {
        id: id.to_string(),
        socket: dir.join("engine").join(format!("{id}.sock")),
        proc: Proc::Sandbox(None),
        state: state.to_string(),
        exit_code: None,
        pid: Some(7),
        netns: Some("/proc/7/ns/net".to_string()),
        ip: None,
        veth: None,
        name: id.to_string(),
        namespace: "default".to_string(),
        uid: String::new(),
        attempt: 0,
        labels: BTreeMap::new(),
        image: String::new(),
        pending: None,
        ctrl: None,
    }
}

/// Q52 node-IP overlay: READY sandboxes without a per-pod IP report the node
/// IP; sandboxes with a flannel Pod IP keep their own IP; NOTREADY stay None.
#[tokio::test]
async fn ready_sandboxes_overlay_node_ip_and_preserve_flannel_ip() {
    let dir = temp_data_dir("ip-overlay");
    std::fs::create_dir_all(&dir).unwrap();
    let backend = EngineBackend::new(
        &dir,
        "registry.local/pause:0",
        "192.0.2.7",
        "127.0.0.1:15000",
    )
    .unwrap();
    backend
        .registry
        .insert(sandbox_entry(&dir, "sb-ready", "SANDBOX_READY"));
    let mut flannel_sb = sandbox_entry(&dir, "sb-flannel", "SANDBOX_READY");
    flannel_sb.ip = Some("10.244.1.5".to_string());
    backend.registry.insert(flannel_sb);
    backend
        .registry
        .insert(sandbox_entry(&dir, "sb-dead", "SANDBOX_NOTREADY"));

    let views = backend.list_sandboxes().await.expect("list sandboxes");
    let ready = views.iter().find(|v| v.id == "sb-ready").unwrap();
    let flannel = views.iter().find(|v| v.id == "sb-flannel").unwrap();
    let dead = views.iter().find(|v| v.id == "sb-dead").unwrap();
    assert_eq!(ready.ip.as_deref(), Some("192.0.2.7"));
    assert_eq!(flannel.ip.as_deref(), Some("10.244.1.5"));
    assert_eq!(dead.ip, None);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Round-3 BEFORE/AFTER benchmark: container state-transition wakeup latency
/// (`wait_state` polling 100ms vs event-driven `Notify`).
#[tokio::test]
#[ignore]
async fn bench_container_wait_state_wakeup() {
    use std::time::{Duration, Instant};

    let dir = temp_data_dir("bench-wait-state");
    std::fs::create_dir_all(&dir).unwrap();
    let backend = EngineBackend::new(
        &dir,
        "registry.local/pause:0",
        "192.0.2.7",
        "127.0.0.1:15000",
    )
    .unwrap();

    let iters = 20usize;
    let t0 = Instant::now();
    for i in 0..iters {
        let cid = format!("c-bench-{i}");
        backend.registry.insert(Entry {
            id: cid.clone(),
            socket: dir.join(format!("{cid}.sock")),
            proc: Proc::Container { engine_pid: 1 },
            state: "CONTAINER_RUNNING".into(),
            exit_code: None,
            pid: Some(100),
            netns: None,
            ip: None,
            veth: None,
            name: cid.clone(),
            namespace: "default".into(),
            uid: String::new(),
            attempt: 0,
            labels: BTreeMap::new(),
            image: String::new(),
            pending: None,
            ctrl: None,
        });
        let reg = backend.registry.clone();
        let cid_bg = cid.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1)).await;
            reg.set_exited(&cid_bg, 0);
        });
        assert!(
            backend
                .wait_state(&cid, "CONTAINER_EXITED", Duration::from_secs(5))
                .await
        );
        backend.registry.remove(&cid);
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let _ = std::fs::remove_dir_all(&dir);
    println!(
        "BENCH_JSON: {{\"bench\":\"kubelet_wait_state_wakeup\",\"iters\":{iters},\"elapsed_ms\":{elapsed_ms:.3}}}"
    );
}

/// Round-3 BEFORE/AFTER benchmark: Host-Direct sandbox lifecycle (20x create+stop+remove).
/// Compares spawning a real `init-pro engine serve --pause --host-net` subprocess
/// (the pre-08-2 codepath) against `EngineBackend::run_pod_sandbox` + stop + remove.
#[tokio::test]
#[ignore]
async fn bench_host_direct_sandbox_lifecycle() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let dir = temp_data_dir("bench-hd-sb");
    std::fs::create_dir_all(&dir).unwrap();
    let iters = 5usize;

    // Locate compiled `init-pro` binary to measure the exact pre-08-2 pause-engine path.
    let bin = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("target/debug/init-pro");
    assert!(
        bin.is_file(),
        "expected compiled init-pro at {}",
        bin.display()
    );

    let t_pause = Instant::now();
    for i in 0..iters {
        let sock = dir.join(format!("pause-{i}.sock"));
        let child = Command::new(&bin)
            .args(["engine", "serve", "--socket"])
            .arg(&sock)
            .args(["--pause", "--host-net", "--exit-on-stdin-eof"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn pause engine");
        let child = launch::settle(child, &sock, "pause engine")
            .await
            .expect("settle");
        let pid = EngineClient::connect(&sock)
            .await
            .expect("connect")
            .ping_pid()
            .await
            .expect("ping")
            .expect("pause pid");
        assert!(pid > 0);
        if let Ok(client) = EngineClient::connect(&sock).await {
            let _ = tokio::time::timeout(Duration::from_secs(2), client.signal("sb", 15)).await;
        }
        let _ = launch::reap_offload(child, Duration::from_secs(5)).await;
        let _ = std::fs::remove_file(&sock);
    }
    let pause_ms = t_pause.elapsed().as_secs_f64() * 1000.0;

    // Measure AFTER: EngineBackend virtual host-net sandbox lifecycle (same iters + 100x burst).
    let backend = EngineBackend::new(
        &dir,
        "registry.local/pause:0",
        "192.0.2.7",
        "127.0.0.1:15000",
    )
    .unwrap()
    .with_rootfs_mode(RootfsMode::Host);
    let mut cfg = runtime::PodSandboxConfig::default();
    cfg.metadata.name = "hd-bench".into();
    cfg.metadata.namespace = "default".into();
    cfg.metadata.uid = "uid-hd".into();
    cfg.annotations
        .insert(super::rootfs::ROOTFS_ANNOTATION.into(), "/".into());

    let t_virt = Instant::now();
    for _ in 0..iters {
        let sb = backend.run_pod_sandbox(&cfg).await.expect("virtual sb");
        backend.stop_pod_sandbox(&sb).await.expect("stop");
        backend.remove_pod_sandbox(&sb).await.expect("remove");
    }
    let virt_ms = t_virt.elapsed().as_secs_f64() * 1000.0;
    let speedup_x = pause_ms / virt_ms.max(0.001);
    let _ = std::fs::remove_dir_all(&dir);
    println!(
        "BENCH_JSON: {{\"bench\":\"host_direct_sandbox_lifecycle\",\"iters\":{iters},\"pause_ms\":{pause_ms:.3},\"virtual_ms\":{virt_ms:.3},\"speedup_x\":{speedup_x:.1}}}"
    );
}

#[tokio::test]
async fn host_direct_virtual_sandbox_lifecycle_spawns_zero_processes() {
    let dir = temp_data_dir("virtual-sb");
    std::fs::create_dir_all(&dir).unwrap();
    let backend = EngineBackend::new(
        &dir,
        "registry.local/pause:0",
        "192.0.2.7",
        "127.0.0.1:15000",
    )
    .unwrap()
    .with_rootfs_mode(RootfsMode::Host);

    let mut cfg = runtime::PodSandboxConfig::default();
    cfg.metadata.name = "hd-pod".into();
    cfg.metadata.namespace = "default".into();
    cfg.metadata.uid = "u-hd".into();
    cfg.annotations
        .insert(super::rootfs::ROOTFS_ANNOTATION.into(), "/".into());

    let sb_id = backend.run_pod_sandbox(&cfg).await.expect("run virtual sb");
    let views = backend.list_sandboxes().await.expect("list");
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].id, sb_id);
    assert_eq!(views[0].state, "SANDBOX_READY");
    assert_eq!(views[0].ip.as_deref(), Some("192.0.2.7"));
    assert!(backend.registry.is_sandbox_ready(&sb_id));
    assert!(backend.registry.netns_of(&sb_id).is_none());

    // Zero socket or log files created on disk for virtual sandbox.
    let engine_files: Vec<_> = std::fs::read_dir(&backend.engine_dir)
        .unwrap()
        .flatten()
        .collect();
    assert!(engine_files.is_empty(), "expected no pause engine files");

    backend.stop_pod_sandbox(&sb_id).await.expect("stop");
    assert!(!backend.registry.is_sandbox_ready(&sb_id));
    backend.remove_pod_sandbox(&sb_id).await.expect("remove");
    assert!(backend.list_sandboxes().await.unwrap().is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn host_direct_pod_sync_plan_emits_no_ensure_image_actions() {
    use crate::objects::{ContainerSpec, PodView};
    use crate::probes::PodProbeState;
    use crate::sync::{plan, Action, Snapshot};

    let mut annotations = BTreeMap::new();
    annotations.insert(super::rootfs::ROOTFS_ANNOTATION.into(), "/".into());
    let view = PodView {
        key: "default/hd-infer".into(),
        name: "hd-infer".into(),
        namespace: "default".into(),
        uid: "uid-hd-1".into(),
        deleted: false,
        marker: "1".into(),
        restart_policy: "Always".into(),
        annotations,
        containers: vec![ContainerSpec {
            name: "app".into(),
            image: "declarative-only/not-a-dir:v1".into(),
            image_pull_policy: "Always".into(),
            command: vec!["/bin/true".into()],
            args: vec![],
            startup_probe: None,
            readiness_probe: None,
            liveness_probe: None,
            volume_mounts: vec![],
            env: vec![],
            env_from: vec![],
            resources: Default::default(),
        }],
        volumes: vec![],
    };
    let mut desired = BTreeMap::new();
    desired.insert("default/hd-infer".into(), view);

    // 1. No sandbox yet: CreateSandbox only, ZERO EnsureImage!
    let actions = plan(
        &desired,
        &Snapshot::default(),
        "registry.local/pause:0",
        Path::new("/tmp"),
        "2026-12-20",
        &PodProbeState::default(),
        &BTreeMap::new(),
    );
    assert!(
        !actions.iter().any(|a| matches!(a, Action::EnsureImage(_))),
        "host-direct sandbox plan must emit zero EnsureImage actions: {actions:?}"
    );
    assert!(actions
        .iter()
        .any(|a| matches!(a, Action::CreateSandbox { .. })));

    // 2. Sandbox READY: CreateStartContainer only, ZERO EnsureImage!
    let snap = Snapshot {
        images: vec![],
        sandboxes: vec![SandboxView {
            id: "sb-hd".into(),
            state: "SANDBOX_READY".into(),
            labels: BTreeMap::new(),
            name: "hd-infer".into(),
            namespace: "default".into(),
            uid: "uid-hd-1".into(),
            ip: Some("192.0.2.7".into()),
        }],
        containers: vec![],
    };
    let actions2 = plan(
        &desired,
        &snap,
        "registry.local/pause:0",
        Path::new("/tmp"),
        "2026-12-20",
        &PodProbeState::default(),
        &BTreeMap::new(),
    );
    assert!(
        !actions2.iter().any(|a| matches!(a, Action::EnsureImage(_))),
        "host-direct container plan must emit zero EnsureImage actions: {actions2:?}"
    );
    assert!(actions2
        .iter()
        .any(|a| matches!(a, Action::CreateStartContainer { .. })));
}
