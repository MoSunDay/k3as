//! `EngineBackend` (T4.12, Q49): [`crate::cri_backend::CriBackend`]
//! over per-container engine processes. Sandboxes are pause engines
//! sharing the host netns (Q52): no CLONE_NEWNET for the pause child;
//! containers join `/proc/<pause_pid>/ns/net` (= host netns) and log to
//! the CRI text file directly (Q50). Since T4.13 the image store is REAL:
//! registry-v2 pulls land in the content-addressed CAS
//! (`engine/images`, Q53/Q54), layers are unpacked ONCE into shared
//! per-layer dirs, and each container gets a per-container overlayfs
//! view (or the whiteout-aware fused-copy fallback when the kernel path
//! is unavailable). CNI stays never-by-design for builtin pods (Q52:
//! host netns). Since T4.14 (Q55) HOST directories are the DEFAULT
//! rootfs source: the Q53 pull chain is opt-in (`--builtin-rootfs image`
//! or the pod annotation `init-pro.io/rootfs: image`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::cri_backend::{ContainerView, CriBackend, ImageGcStats, SandboxView};

use super::host_direct_run;
use super::image::pull::Puller;
use super::image::{ConfigBody, ImageStore, PulledImage};
use super::launch;
use super::net;
use super::pump::{self, Ctrl};
use super::registry::{Entry, Pending, Proc, Registry};
use super::rootfs::{self, RootfsMode};
use super::spec;
use engine_client::EngineClient;
use runtime::{ContainerConfig, PodSandboxConfig};

/// Default SIGTERM grace before SIGKILL on stop (kube's 30s is generous
/// for test pods). T4.13 M4 (Q53): a pod annotation
/// `init-pro.io/stop-grace-seconds` overrides it per container (clamped
/// to 1..=600s; see [`EngineBackend::stop_grace`]).
const STOP_GRACE: Duration = Duration::from_secs(10);
const KILL_GRACE: Duration = Duration::from_secs(5);

pub struct EngineBackend {
    engine_dir: PathBuf,
    images_dir: PathBuf,
    /// T4.14 (Q55): the CAS root `<data_dir>/engine/images` — also the
    /// staging face for named host rootfs dirs.
    images_root: PathBuf,
    /// T4.14 (Q55): engine-level rootfs source; the pod annotation
    /// `init-pro.io/rootfs` overrides per pod (see `mode_for`).
    rootfs_mode: RootfsMode,
    sandbox_image: String,
    node_ip: String,
    /// T4.13 M2: the content-addressed image store under
    /// `<data_dir>/engine/images` (Q53/Q54) + the pull client bound to the
    /// configured registry.
    store: ImageStore,
    puller: Puller,
    registry: Registry,
    /// T4.13 M3 (Q53): overlayfs availability probed once at startup.
    /// True = per-container overlayfs views over shared unpacked layers;
    /// false keeps the whiteout-aware fused-copy fallback.
    overlay_ok: bool,
    /// Optional flannel Pod-netns controller (active when agent sets an
    /// explicit flannel backend alongside `--container-engine builtin`).
    flannel_net: Option<std::sync::Arc<net::FlannelPodNet>>,
}

/// Engine errors that mean "gone already" — removes are idempotent.
fn already_gone(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("not found")
        || m.contains("no such file")
        || m.contains("not exist")
        || m.contains("already removed")
}

/// Where a container's `/` comes from (T4.13 M3, Q53): a plain directory
/// (host dir, fused merge, or a T4.12 staged name) or a per-container
/// overlayfs view over shared unpacked layers.
enum ResolvedRootfs {
    Dir(PathBuf),
    Overlay {
        mountpoint: PathBuf,
        lower: Vec<PathBuf>,
        upper: PathBuf,
        work: PathBuf,
    },
}

/// Named-image-user resolution (T4.13 M4, Q53): scan the candidate
/// rootfs/layer dirs TOPMOST first (the last layer that ships
/// `/etc/passwd` wins, matching unpack order) and look the name up in
/// it. Reads only; a missing passwd anywhere means `None`.
fn named_user_lookup(dirs: &[PathBuf]) -> impl Fn(&str) -> Option<(u32, u32)> + use<'_> {
    move |name: &str| {
        dirs.iter()
            .rev()
            .filter_map(|dir| std::fs::read_to_string(dir.join("etc/passwd")).ok())
            .find_map(|content| spec::parse_passwd_uids(&content).get(name).copied())
    }
}

/// Distinctive id: time-ordered hex + a process-local counter.
fn new_id(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed) as u16;
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    format!("{prefix}{t:012x}{n:04x}")
}

impl EngineBackend {
    /// `registry_addr` (T4.13 M2, Q54): the default registry image
    /// references without their own host pull from.
    pub fn new(
        data_dir: &Path,
        sandbox_image: &str,
        node_ip: &str,
        registry_addr: &str,
    ) -> std::io::Result<Self> {
        let engine_dir = launch::engine_dir(data_dir);
        std::fs::create_dir_all(&engine_dir)?;
        let images_dir = data_dir.join("images");
        let images_root = data_dir.join("engine").join("images");
        let store = ImageStore::open(&images_root)?;
        // T4.13 M3 (Q53): one root-gated probe decides the rootfs path —
        // per-container overlayfs views or the fused-copy fallback.
        let overlay_ok = super::image::probe::overlay_supported(&images_root.join(".probe"));
        tracing::info!(
            target: "init-pro",
            overlay_ok,
            "builtin image rootfs: {} (Q53)",
            if overlay_ok {
                "per-container overlayfs views"
            } else {
                "fused-copy fallback"
            }
        );
        let puller = Puller::new(registry_addr, store.clone());
        Ok(Self {
            engine_dir,
            images_dir,
            images_root,
            // T4.14 (Q55): host directories are the default rootfs source.
            rootfs_mode: RootfsMode::Host,
            sandbox_image: sandbox_image.to_string(),
            node_ip: node_ip.to_string(),
            store,
            puller,
            registry: Registry::default(),
            overlay_ok,
            flannel_net: None,
        })
    }

    /// T4.13 M5: soft quota cap (bytes) on the builtin image store —
    /// checked BEFORE a pull downloads blobs/layers; 0 = unlimited (the
    /// default, matching the CLI flag's default-off posture).
    pub fn with_image_quota(mut self, bytes: u64) -> Self {
        self.puller = self.puller.with_quota(bytes);
        self
    }

    /// T4.14 (Q55): engine-level rootfs source from `--builtin-rootfs`.
    pub fn with_rootfs_mode(mut self, mode: RootfsMode) -> Self {
        self.rootfs_mode = mode;
        self
    }

    /// Enable per-Pod `CLONE_NEWNET` + flannel `cni0` bridge IPAM.
    pub fn with_flannel_subnet_env(mut self, subnet_env: PathBuf) -> Self {
        let state_dir = self.images_root.parent().unwrap_or(&self.engine_dir);
        self.flannel_net = Some(std::sync::Arc::new(net::FlannelPodNet::open(
            state_dir, subnet_env,
        )));
        self
    }

    /// T4.14 (Q55): the rootfs mode for one pod — the engine default,
    /// overridden by the `init-pro.io/rootfs: host|image` annotation.
    fn mode_for(&self, annotations: &BTreeMap<String, String>) -> Result<RootfsMode, String> {
        rootfs::resolve_mode(self.rootfs_mode, annotations)
    }

    /// Restart hygiene (Q49): the agent's death killed the containers
    /// (client EOF), but engine processes linger idle. Ping every
    /// socket: live idlers get Shutdown; dead paths are unlinked.
    pub async fn recover(&self) {
        let mut cleaned = 0usize;
        if let Ok(rd) = std::fs::read_dir(&self.engine_dir) {
            for entry in rd.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("sock") {
                    continue;
                }
                if pump::probe(&path).await.is_ok() {
                    if let Ok(client) = EngineClient::connect(&path).await {
                        let _ = client.shutdown().await;
                    }
                }
                let _ = std::fs::remove_file(&path);
                cleaned += 1;
            }
        }
        // T4.13 M3 (Q53): the engines that owned the overlay views are
        // gone; their upper/work scratch is dead weight. The shared layer
        // dirs stay (they are the point of the unpack-once cache).
        self.store.clear_views();
        if let Some(fnet) = &self.flannel_net {
            fnet.cleanup_stale().await;
        }
        // T4.13 M5 (Q53): startup GC trigger — sweep CAS blobs, per-layer
        // dirs and fused merges no ref file still owns (the ref table is
        // the unit of ownership; the API delete face drops refs). Safe
        // ONLY because engines die with the agent (Q48/Q49 PDEATHSIG
        // chain): no live overlay view can reference a swept layer. If
        // engines ever outlive the agent, this must first confirm no
        // live views (review follow-up note, Sprint 43).
        match super::image::gc::gc_offload(self.store.clone()).await {
            Ok((blobs, merged, layers)) => tracing::info!(
                target: "init-pro", blobs, layers, merged,
                "builtin image GC: {blobs} blob(s), {layers} layer dir(s), {merged} merged dir(s) removed"
            ),
            Err(e) => tracing::warn!(
                target: "init-pro", error = %e,
                "builtin image GC failed at startup (continuing)"
            ),
        }
        tracing::info!(
            target: "init-pro", cleaned,
            "builtin engine recovery: stopped stray engines (T4.12)"
        );
    }

    fn socket_for(&self, id: &str) -> PathBuf {
        self.engine_dir.join(format!("{id}.sock"))
    }

    /// Image rootfs resolution (T4.14/Q55): host mode = (1) an absolute
    /// host directory, (2) a name staged under `<data_dir>/engine/images/`
    /// (legacy `<data_dir>/images/` kept as fallback) — else the
    /// actionable missing-image error. Image mode keeps the T4.13 chain:
    /// absolute dir, then the CAS ref (overlayfs view or fused merge),
    /// then the legacy staging.
    fn resolve(
        &self,
        image: &str,
        container_id: &str,
        mode: RootfsMode,
    ) -> Result<ResolvedRootfs, String> {
        let direct = Path::new(image);
        if direct.is_absolute() && direct.is_dir() {
            return Ok(ResolvedRootfs::Dir(direct.to_path_buf()));
        }
        if mode == RootfsMode::Host {
            // Q55: the mount table, not the CAS, is the rootfs source.
            return match rootfs::staged_dir(&self.images_root, &self.images_dir, image) {
                Some(dir) => Ok(ResolvedRootfs::Dir(dir)),
                None => Err(rootfs::host_mode_missing_image(image, &self.images_root)),
            };
        }
        if let Some(img) = self.cas_ref(image) {
            self.store.ensure_layers(&img)?;
            if self.overlay_ok {
                let view = self.store.new_view(container_id)?;
                return Ok(ResolvedRootfs::Overlay {
                    mountpoint: view.mountpoint,
                    lower: img
                        .layers
                        .iter()
                        .map(|l| self.store.layer_dir(&l.digest))
                        .collect(),
                    upper: view.upper,
                    work: view.work,
                });
            }
            return self
                .store
                .ensure_merged_fused(&img)
                .map(ResolvedRootfs::Dir);
        }
        let staged = self.images_dir.join(image);
        if staged.is_dir() {
            return Ok(ResolvedRootfs::Dir(staged));
        }
        Err(format!("builtin engine: image {image:?} not pulled"))
    }

    /// Presence-only check for `pull_image` (IfNotPresent semantics): no
    /// side effects, so nothing is created before the pull decision.
    /// Host mode (Q55) counts ONLY host directories as present — a CAS
    /// ref is not a host rootfs, so EnsureImage fails with the
    /// stage-or-annotate remedies instead of silently blocking later.
    fn image_present(&self, image: &str) -> bool {
        let direct = Path::new(image);
        if direct.is_absolute() && direct.is_dir() {
            return true;
        }
        if self.rootfs_mode == RootfsMode::Host {
            return rootfs::staged_dir(&self.images_root, &self.images_dir, image).is_some();
        }
        self.cas_ref(image).is_some() || self.images_dir.join(image).is_dir()
    }

    /// The CAS pull record for `image`, if one exists: exact normalized
    /// reference first, then digest lookup for `repo@sha256:` spellings.
    fn cas_ref(&self, image: &str) -> Option<PulledImage> {
        let pr = super::image::parse_ref(image, self.puller.host()).ok()?;
        let key = super::image::reference::normalized(&pr);
        self.store
            .get_ref(&key)
            .or_else(|| self.store.find_ref_by_digest(&pr.digest?))
    }

    /// The image config body behind `image` (T4.13 M4, Q53): `None` for
    /// host-dir/staged images without a CAS record; the config blob is
    /// read from the CAS and parsed whenever the image was pulled.
    fn image_config_body(&self, image: &str) -> Result<Option<ConfigBody>, String> {
        let Some(img) = self.cas_ref(image) else {
            return Ok(None);
        };
        let blob = self.store.blob_path(&img.config.digest);
        let bytes = std::fs::read(&blob)
            .map_err(|e| format!("read image config {}: {e}", blob.display()))?;
        let parsed = super::image::parse_image_config(&bytes)?;
        Ok(Some(parsed.config))
    }

    async fn wait_state(&self, id: &str, want: &str, budget: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + budget;
        let notify = self.registry.state_notify();
        loop {
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match self.registry.state(id) {
                Some((state, _)) if state != want => {}
                _ => return true, // matched, or removed => settled
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return !matches!(self.registry.state(id), Some((s, _)) if s != want);
            }
        }
    }

    /// Stop a sandbox: virtual host-net sandboxes (`Proc::Sandbox(None)`)
    /// settle immediately with zero I/O; flannel isolated-netns pause engines
    /// receive `Shutdown` (killing PID 1 inside the netns immediately instead
    /// of sending SIGTERM which PID 1 ignores) and drop stdin before reap.
    async fn stop_sandbox_engine(&self, id: &str) {
        let Some(mut child) = self.registry.take_child(id) else {
            self.registry.set_sandbox_notready(id);
            return;
        };
        if let Some(socket) = self.registry.socket(id) {
            if let Ok(client) = EngineClient::connect(&socket).await {
                let _ = tokio::time::timeout(STOP_GRACE, client.shutdown()).await;
            }
            let _ = std::fs::remove_file(&socket);
        }
        drop(child.stdin.take());
        let _ = launch::reap_offload(child, STOP_GRACE).await;
        self.registry.set_sandbox_notready(id);
    }

    fn sandbox_entry(cfg: &PodSandboxConfig) -> (String, String, String, BTreeMap<String, String>) {
        (
            cfg.metadata.name.clone(),
            cfg.metadata.namespace.clone(),
            cfg.metadata.uid.clone(),
            cfg.labels.clone(),
        )
    }

    /// The SIGTERM grace for one container (T4.13 M4, Q53): the pod
    /// annotation `init-pro.io/stop-grace-seconds` overrides the default
    /// [`STOP_GRACE`], clamped to 1..=600s so a typo cannot wedge the
    /// sync loop. Unparseable/absent values keep the default.
    fn stop_grace(&self, id: &str) -> Duration {
        self.registry
            .pending(id)
            .and_then(|p| {
                p.pcfg
                    .annotations
                    .get("init-pro.io/stop-grace-seconds")
                    .and_then(|v| v.parse::<u64>().ok())
            })
            .map(|s| Duration::from_secs(s.clamp(1, 600)))
            .unwrap_or(STOP_GRACE)
    }

    /// The Q53/Q55 launch plan for a NOT-selected container (T4.15,
    /// Q60): sandbox netns join, per-mode image chain (opt-in pull,
    /// rootfs resolve, image config merge) and the CRI->engine spec
    /// mapping with the overlay view. Byte-compatible with the
    /// pre-T4.15 behavior; the host-direct path never reaches it.
    async fn launch_plan(
        &self,
        id: &str,
        pending: &Pending,
    ) -> Result<engine_proto::ContainerSpec, String> {
        if !self.registry.is_sandbox_ready(&pending.sandbox_id) {
            return Err(format!("sandbox {} is not ready", pending.sandbox_id));
        }
        let sandbox_netns = self.registry.netns_of(&pending.sandbox_id);
        // T4.14 (Q55): the pod annotation may flip this container onto the
        // Q53 pull chain while the engine default stays host.
        let mode = self.mode_for(&pending.pcfg.annotations)?;
        let image = pending.ccfg.image.image.clone();
        if mode == RootfsMode::Image
            && self.rootfs_mode == RootfsMode::Host
            && !self.image_present(&image)
        {
            // The annotation is an explicit opt-in to the pull chain:
            // EnsureImage already failed (presence-only in host mode), so
            // the create pulls once here and surfaces a pull error.
            self.puller.pull(&image).await?;
        }
        let (rootfs, overlay, layer_dirs) = match self.resolve(&image, id, mode)? {
            ResolvedRootfs::Dir(dir) => (dir.clone(), None, vec![dir]),
            ResolvedRootfs::Overlay {
                mountpoint,
                lower,
                upper,
                work,
            } => (
                mountpoint,
                Some(engine_proto::OverlaySpec {
                    lower: lower
                        .iter()
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect(),
                    upper: upper.to_string_lossy().into_owned(),
                    work: work.to_string_lossy().into_owned(),
                }),
                // `/etc/passwd` reads happen per-layer (the view itself is
                // only mounted inside the engine child).
                lower,
            ),
        };
        // T4.13 M4 (Q53): the image config is the launch source of truth —
        // entrypoint/cmd/env/user/workingDir merge under the CRI request
        // (explicit pod command overrides; pod env appends last-wins).
        // Host mode (Q55/R1): NO image config — the pod spec is the whole
        // launch truth (an explicit command is required).
        let img = if mode == RootfsMode::Image {
            self.image_config_body(&image)?
        } else {
            None
        };
        let resolve_named_user = named_user_lookup(&layer_dirs);
        let launch = spec::merge_launch(&pending.ccfg, img.as_ref(), Some(&resolve_named_user))?;
        let mut es = spec::container_spec(id, &rootfs, pending, sandbox_netns, launch, false)?;
        // T4.13 M3 (Q53): the engine child mounts the overlay view over
        // `rootfs` before entering it; plain dirs keep `overlay: None`.
        es.overlay = overlay;
        Ok(es)
    }
}

#[async_trait::async_trait]
impl CriBackend for EngineBackend {
    async fn list_image_tags(&self) -> Result<Vec<String>, String> {
        let mut tags = vec![self.sandbox_image.clone()];
        if let Ok(rd) = std::fs::read_dir(&self.images_dir) {
            for entry in rd.flatten() {
                if entry.path().is_dir() {
                    if let Ok(name) = entry.file_name().into_string() {
                        tags.push(name);
                    }
                }
            }
        }
        // T4.14 (Q55): host-rootfs staging face under engine/images.
        tags.extend(rootfs::staged_names(&self.images_root));
        // T4.13 M2: pulled CAS refs read as present so sync's IfNotPresent
        // short-circuits without a network round-trip.
        tags.extend(self.store.list_refs().into_iter().map(|r| r.reference));
        Ok(tags)
    }

    async fn pull_image(&self, image: &str) -> Result<(), String> {
        if image == self.sandbox_image {
            // The pause engine parks before exec — no rootfs needed.
            return Ok(());
        }
        if self.image_present(image) {
            return Ok(());
        }
        if self.rootfs_mode == RootfsMode::Host {
            // T4.14 (Q55/R4): host-mode EnsureImage is a side-effect-free
            // presence check — never a network pull. The error carries
            // every remedy (stage a dir / absolute path / annotate).
            return Err(rootfs::host_mode_missing_image(image, &self.images_root));
        }
        // T4.13 M2 (Q53/Q54): real registry-v2 pull into the CAS.
        self.puller.pull(image).await.map(|_| ())
    }

    /// T4.13 M5 image-delete face: drop the ref FILE (by normalized ref,
    /// or by manifest digest for `repo@sha256:` spellings), then GC —
    /// blobs/layers/merged dirs no surviving ref owns are swept; layers
    /// SHARED with a kept ref survive (dedupe by digest). Unknown image
    /// is `Ok(())` (idempotent, `crictl rmi` semantics). The caller owns
    /// the in-use question: deleting a ref an in-flight pod still needs
    /// frees its layers at the next GC.
    async fn remove_image(&self, image: &str) -> Result<(), String> {
        let Some(img) = self.cas_ref(image) else {
            return Ok(());
        };
        // T4.13 review follow-up (crictl rmi semantics): a live container
        // holds the shared layer dir as its overlayfs lowerdir — sweeping
        // it now would delete the dir under a running mount. Refuse until
        // the container is removed; matching goes through cas_ref so tag
        // and digest spellings of the same reference both count as in-use.
        for (id, used) in self.registry.images() {
            if self
                .cas_ref(&used)
                .is_some_and(|u| u.reference == img.reference)
            {
                return Err(format!(
                    "builtin engine: image {image} in use by container {id} (remove the container first)"
                ));
            }
        }
        self.store.remove_ref(&img.reference);
        super::image::gc::gc_offload(self.store.clone()).await?;
        Ok(())
    }

    /// C3: one statvfs per cycle; only a pressured root walks the store.
    async fn image_gc(&self, in_use: &[String]) -> ImageGcStats {
        pressure::pass(self, in_use).await
    }

    async fn list_sandboxes(&self) -> Result<Vec<SandboxView>, String> {
        // Q52: builtin pods share the host netns — a READY sandbox's IP is
        // the node IP (registry views start ip:None; overlaid here).
        Ok(self
            .registry
            .sandbox_views()
            .into_iter()
            .map(|mut sb| {
                if sb.state == "SANDBOX_READY" && sb.ip.is_none() {
                    sb.ip = Some(self.node_ip.clone());
                }
                sb
            })
            .collect())
    }

    async fn list_containers(&self) -> Result<Vec<ContainerView>, String> {
        Ok(self.registry.container_views())
    }

    async fn run_pod_sandbox(&self, cfg: &PodSandboxConfig) -> Result<String, String> {
        // T4.15 (Q60): the host-direct triple is evaluated BEFORE any
        // image or engine work. An invalid selection fails the sandbox
        // create with the actionable reason — no pause engine spawns, no
        // container is ever created (never-containerd, never-fallback).
        // A SELECTED pod keeps the Q52 pause shape below (host netns,
        // start gate, waitpid teardown) unchanged.
        let host_direct = host_direct_run::selected(self.rootfs_mode, &cfg.annotations)?;
        let id = new_id("sb-");
        let socket = self.socket_for(&id);
        let pod_netns =
            net::use_pod_netns(self.flannel_net.is_some(), host_direct, &cfg.annotations);
        let (proc, pid, netns, lease) = if pod_netns {
            let child = launch::spawn_engine(&socket, true, false)
                .map_err(|e| format!("spawn pause engine: {e}"))?;
            let child = launch::settle(child, &socket, "pause engine").await?;
            let pause_pid = EngineClient::connect(&socket)
                .await
                .map_err(|e| format!("pause engine ping: {e}"))?
                .ping_pid()
                .await
                .map_err(|e| format!("pause engine ping: {e}"))?
                .ok_or_else(|| "pause engine answered without a pid".to_string())?;
            let fnet = self.flannel_net.as_ref().expect("flannel_net checked");
            let l = match fnet.attach(&id, pause_pid).await {
                Ok(l) => l,
                Err(e) => {
                    let _ = launch::reap_offload(child, KILL_GRACE).await;
                    let _ = std::fs::remove_file(&socket);
                    return Err(format!("sandbox flannel net attach: {e}"));
                }
            };
            (
                Proc::Sandbox(Some(child)),
                Some(pause_pid),
                Some(format!("/proc/{pause_pid}/ns/net")),
                Some(l),
            )
        } else {
            // Host-Direct & Host-Net virtual sandbox: zero pause fork+exec,
            // zero UDS/log overhead; containers remain in the host netns.
            (Proc::Sandbox(None), None, None, None)
        };
        let (name, namespace, uid, labels) = Self::sandbox_entry(cfg);
        self.registry.insert(Entry {
            id: id.clone(),
            socket,
            proc,
            state: "SANDBOX_READY".into(),
            exit_code: None,
            pid,
            netns,
            ip: lease.as_ref().map(|l| l.ip.clone()),
            veth: lease.map(|l| l.veth),
            name,
            namespace,
            uid,
            attempt: cfg.metadata.attempt,
            labels,
            image: self.sandbox_image.clone(),
            pending: None,
            ctrl: None,
        });
        Ok(id)
    }

    async fn create_container(
        &self,
        pod_sandbox_id: &str,
        ccfg: &ContainerConfig,
        pcfg: &PodSandboxConfig,
    ) -> Result<String, String> {
        let id = new_id("c-");
        // T4.15 (Q60): same gate as the sandbox — an invalid selection
        // registers nothing (no partial container creation, no image
        // work, no containerd fallback).
        host_direct_run::selected(self.rootfs_mode, &pcfg.annotations)?;
        self.registry.insert(Entry {
            id: id.clone(),
            socket: self.socket_for(&id),
            proc: Proc::Container { engine_pid: 0 },
            state: "CONTAINER_CREATED".into(),
            exit_code: None,
            pid: None,
            netns: None,
            ip: None,
            veth: None,
            name: ccfg.metadata.name.clone(),
            namespace: pcfg.metadata.namespace.clone(),
            uid: pcfg.metadata.uid.clone(),
            attempt: ccfg.metadata.attempt,
            labels: ccfg.labels.clone(),
            image: ccfg.image.image.clone(),
            pending: Some(Pending {
                ccfg: ccfg.clone(),
                pcfg: pcfg.clone(),
                sandbox_id: pod_sandbox_id.to_string(),
            }),
            ctrl: None,
        });
        Ok(id)
    }

    async fn start_container(&self, id: &str) -> Result<(), String> {
        let Some(socket) = self.registry.socket(id) else {
            return Err(format!("start: unknown container {id}"));
        };
        let pending = self
            .registry
            .pending(id)
            .ok_or_else(|| format!("start: container {id} has nothing pending"))?;
        // T4.15 (Q60): evaluate the strict triple ONCE, before ANY image
        // planning. `Selected` takes the pure host-direct launch plan
        // (no resolve/pull/presence/image-config step is reachable);
        // `Err` (a broken triple behind a literal `/`) fails the start
        // with the HD5 refusal and NOTHING executes — never a containerd
        // fallback, never an image rootfs.
        let host_direct = host_direct_run::selected(self.rootfs_mode, &pending.pcfg.annotations)?;
        let es = if host_direct {
            host_direct_run::launch_spec(id, &pending)?
        } else {
            self.launch_plan(id, &pending).await?
        };
        let wrap = |stage: &str, e: String| host_direct_run::maybe_failure(host_direct, stage, &e);
        let child = launch::spawn_engine(&socket, false, false)
            .map_err(|e| wrap("engine spawn", format!("spawn engine: {e}")))?;
        let child = launch::settle(child, &socket, "engine").await;
        let child = child.map_err(|e| wrap("engine boot", e))?;
        let client = EngineClient::connect(&socket)
            .await
            .map_err(|e| wrap("engine connect", format!("connect engine: {e}")))?;
        let mut stream = client
            .run(es)
            .await
            .map_err(|e| wrap("engine run", format!("engine refused run: {e}")))?;
        let child = pump::wait_started(&self.registry, id, &socket, &mut stream, child, STOP_GRACE)
            .await
            .map_err(|e| wrap("engine run", format!("engine start failed: {e}")))?;
        let ctrl = pump::spawn_pump(self.registry.clone(), id.to_string(), socket, stream, child);
        self.registry.set_ctrl(id, ctrl);
        Ok(())
    }

    async fn stop_container(&self, id: &str) -> Result<(), String> {
        match self.registry.state(id) {
            None => return Ok(()),
            Some((state, _)) if state != "CONTAINER_RUNNING" => return Ok(()),
            _ => {}
        }
        let grace = self.stop_grace(id);
        if let Some(ctrl) = self.registry.ctrl(id) {
            let _ = ctrl.send(Ctrl::Signal(15)).await;
            if self.wait_state(id, "CONTAINER_EXITED", grace).await {
                return Ok(());
            }
            let _ = ctrl.send(Ctrl::Signal(9)).await;
            if self.wait_state(id, "CONTAINER_EXITED", KILL_GRACE).await {
                return Ok(());
            }
            let _ = ctrl.send(Ctrl::Shutdown).await;
            self.wait_state(id, "CONTAINER_EXITED", KILL_GRACE).await;
        }
        Ok(())
    }

    async fn remove_container(&self, id: &str) -> Result<(), String> {
        if !self.registry.contains(id) {
            return Ok(()); // idempotent
        }
        if let Some(ctrl) = self.registry.ctrl(id) {
            let _ = ctrl.send(Ctrl::Shutdown).await;
            self.wait_state(id, "CONTAINER_EXITED", KILL_GRACE).await;
        }
        // T4.13 M3 (Q53): drop the container's overlay view scratch.
        self.store.remove_view(id);
        self.registry.remove(id);
        Ok(())
    }

    async fn stop_pod_sandbox(&self, id: &str) -> Result<(), String> {
        if self.registry.contains(id) {
            self.stop_sandbox_engine(id).await;
            if let Some(fnet) = &self.flannel_net {
                fnet.detach(id, self.registry.take_veth(id)).await;
            }
        }
        Ok(())
    }

    async fn remove_pod_sandbox(&self, id: &str) -> Result<(), String> {
        self.stop_pod_sandbox(id).await?;
        self.registry.remove(id);
        Ok(())
    }

    async fn exec_container(
        &self,
        container_id: &str,
        cmd: &[String],
        timeout: Duration,
    ) -> Result<(i32, String), String> {
        match super::exec::exec(&self.registry, container_id, cmd.to_vec(), timeout).await {
            Ok(v) => Ok(v),
            Err(e) if already_gone(&e) => Ok((255, e)),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests;

mod pressure; // C3 disk-pressure image GC (split out at the 800-line rule)

/// T4.13 `remove_image` semantics (Q53 + review follow-up): split out
/// of backend.rs at the 800-line rule, same shape as `image/unpack.rs`.
#[cfg(test)]
mod rm_image_tests;

/// T4.15 (Q60) host-direct routing tests: the selection gates create
/// and start BEFORE any image planning, with HD5 error strings.
#[cfg(test)]
mod launch_plan_tests;
