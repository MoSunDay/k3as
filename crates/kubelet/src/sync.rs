//! Pure reconcile core (TODO **T4.2**): [`plan`] diffs the desired pod set
//! against a CRI [`Snapshot`] and emits an ordered [`Action`] list that
//! [`execute`] applies through the [`CriBackend`] trait (Q26/Q27 seam).
//! `plan` is pure (tested in `tests/sync_plan.rs`) and keeps ONE forward
//! step per pod per cycle, so recreate follows teardown next cycle.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use runtime::cri_json::{
    container_labels, pod_labels, ContainerMetadata, ImageSpec, KeyValue, SandboxMetadata,
    LABEL_POD_NAME, LABEL_POD_NAMESPACE,
};
use runtime::{ContainerConfig, LinuxContainerConfig, PodSandboxConfig};

use crate::cri_backend::{ContainerView, CriBackend, SandboxView};
use crate::host_mounts::{self, HostMount};
use crate::http::HttpJson;
use crate::objects::{ContainerSpec, PodView};
use crate::probes::PodProbeState;

/// Observed CRI state at one instant.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub images: Vec<String>,
    pub sandboxes: Vec<SandboxView>,
    pub containers: Vec<ContainerView>,
}

/// One CRI mutation. Ordered by [`plan`], applied by [`execute`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// `crictl pull` (planned per the image pull policy — Sprint 20 S3:
    /// Always re-pulls, IfNotPresent pulls only when absent, Never never).
    EnsureImage(String),
    /// `crictl runp` with the pod's sandbox config.
    CreateSandbox {
        pod_key: String,
        cfg: PodSandboxConfig,
    },
    /// `crictl create` + `crictl start` (fresh container). The config is
    /// boxed to keep the variant small (ContainerConfig carries mounts).
    CreateStartContainer {
        pod_key: String,
        sandbox_id: String,
        ccfg: Box<ContainerConfig>,
        pcfg: PodSandboxConfig,
    },
    /// `crictl start` an existing stopped container.
    StartContainer { pod_key: String, id: String },
    /// `crictl stop` + `crictl rm` (already-gone tolerated).
    RemoveContainer { pod_key: String, id: String },
    /// `crictl stopp` + `crictl rmp` (already-gone tolerated).
    StopRemoveSandbox { pod_key: String, id: String },
}

impl Action {
    /// The pod this action targets (`None` for image-level pulls).
    pub fn pod_key(&self) -> Option<&str> {
        match self {
            Action::EnsureImage(_) => None,
            Action::CreateSandbox { pod_key, .. }
            | Action::CreateStartContainer { pod_key, .. }
            | Action::StartContainer { pod_key, .. }
            | Action::RemoveContainer { pod_key, .. }
            | Action::StopRemoveSandbox { pod_key, .. } => Some(pod_key),
        }
    }
}

/// Diff desired vs observed -> the action list for this cycle. `probes`
/// carries the Sprint 20 S1 probe outcomes: a liveness failure restarts
/// the container (restartPolicy permitting) even while it is RUNNING.
/// `date` (UTC `YYYY-MM-DD`, T4.6/Q39) is INJECTED so `plan` stays pure:
/// it becomes the `<pod-uid>/<date>/` segment of every sandbox
/// `log_directory` — pinned at plan time, fixed for the container's life.
/// `envs` (T4.7) is the create-time env resolution table (fetched by
/// [`crate::env_fetch::resolve_table`] BEFORE plan): containers carry
/// their resolved pairs, and a resolution ERROR blocks that container's
/// create this cycle (upstream `CreateContainerConfigError` — the runner
/// posts the event; the next cycle retries once the object appears).
pub fn plan(
    desired: &BTreeMap<String, PodView>,
    snap: &Snapshot,
    sandbox_image: &str,
    log_root: &Path,
    date: &str,
    probes: &PodProbeState,
    envs: &crate::env_fetch::EnvTable,
) -> Vec<Action> {
    plan_with_gpu(
        desired,
        snap,
        sandbox_image,
        log_root,
        date,
        probes,
        envs,
        None,
    )
}

/// GPU-aware plan (T7.2, Q61): identical to [`plan`] plus the per-cycle
/// [`crate::gpu::GpuPrepared`] view — containers with pinned GPU devices
/// get their vendor visibility env (`CUDA_VISIBLE_DEVICES` /
/// `HIP_VISIBLE_DEVICES`, via [`crate::env::upsert_gpu_env`]) upserted
/// into the resolved pairs at the create call site (last-write-wins over
/// any user value of the same name, upstream device-manager parity).
/// `gpu = None` (the plain [`plan`] path) behaves byte-identically to
/// the pre-T7.2 planner.
#[allow(clippy::too_many_arguments)] // keeps the 7-arg `plan` delegate stable
pub fn plan_with_gpu(
    desired: &BTreeMap<String, PodView>,
    snap: &Snapshot,
    sandbox_image: &str,
    log_root: &Path,
    date: &str,
    probes: &PodProbeState,
    envs: &crate::env_fetch::EnvTable,
    gpu: Option<&crate::gpu::GpuPrepared>,
) -> Vec<Action> {
    let mut actions = Vec::new();
    // Index observations: sandboxes by "ns/name" (garbage labels skipped),
    // containers by (pod key, container name).
    let mut sb_by_pod: BTreeMap<String, Vec<&SandboxView>> = BTreeMap::new();
    for sb in &snap.sandboxes {
        if sb.namespace.is_empty() || sb.name.is_empty() {
            continue;
        }
        sb_by_pod
            .entry(format!("{}/{}", sb.namespace, sb.name))
            .or_default()
            .push(sb);
    }
    let mut ct_by_pod: BTreeMap<String, Vec<&ContainerView>> = BTreeMap::new();
    for c in &snap.containers {
        if let Some(key) = container_pod_key(c, &snap.sandboxes) {
            ct_by_pod.entry(key).or_default().push(c);
        }
    }

    let mut seen = BTreeSet::new();
    for (key, view) in desired {
        seen.insert(key.clone());
        // T4.14 (Q55): the host-mounts annotation resolves once per pod —
        // an invalid annotation blocks every container create this cycle
        // (upstream CreateContainerConfigError; the runner posts the
        // event, the cycle retries once the annotation is fixed).
        let hosts = host_mounts::collect(view);
        let observed = sb_by_pod.get(key).cloned().unwrap_or_default();
        let pod_containers = ct_by_pod.get(key).cloned().unwrap_or_default();
        let (ours, stale): (Vec<_>, Vec<_>) = observed
            .into_iter()
            .partition(|sb| sb.uid.is_empty() || sb.uid == view.uid);
        for sb in &stale {
            teardown(&mut actions, key, sb, &pod_containers);
        }
        if view.deleted {
            for sb in &ours {
                teardown(&mut actions, key, sb, &pod_containers);
            }
            continue;
        }
        if !stale.is_empty() {
            // One forward step per pod per cycle: recreate the pod on the
            // cycle after the stale (wrong-uid) sandbox is gone.
            continue;
        }
        let ready: Vec<_> = ours
            .iter()
            .filter(|sb| sb.state == "SANDBOX_READY")
            .collect();
        if ready.is_empty() {
            // Sandbox absent or unhealthy. Unhealthy first gets torn down
            // (single step; recreation happens the cycle after). Absent
            // means: ensure images + create the sandbox now.
            if !ours.is_empty() {
                for sb in &ours {
                    teardown(&mut actions, key, sb, &pod_containers);
                }
                continue;
            }
            for c in &pod_containers {
                actions.push(Action::RemoveContainer {
                    pod_key: key.clone(),
                    id: c.id.clone(),
                });
            }
            // The sandbox image (pause) is always pulled with IfNotPresent
            // semantics: upstream pulls the sandbox image on demand and no
            // user policy applies (Sprint 20 S3 keeps that behavior).
            ensure_image(&mut actions, &snap.images, sandbox_image, "IfNotPresent");
            for spec in &view.containers {
                ensure_image(
                    &mut actions,
                    &snap.images,
                    &spec.image,
                    &spec.image_pull_policy,
                );
            }
            actions.push(Action::CreateSandbox {
                pod_key: key.clone(),
                cfg: sandbox_cfg(view, log_root, date),
            });
            continue;
        }
        // Healthy sandbox: keep the first READY one, tear down extras.
        let keep = ready[0];
        for sb in ready
            .into_iter()
            .skip(1)
            .chain(ours.iter().filter(|s| s.state != "SANDBOX_READY"))
        {
            teardown(&mut actions, key, sb, &pod_containers);
        }
        // Restart policy drives the per-container branch (Sprint 20 S1):
        // Always (default) recreates anything not RUNNING plus liveness
        // failures; OnFailure only after a non-zero exit or a liveness
        // failure (exited-0 stays); Never leaves dead containers as-is,
        // only first creation happens. Recreate emits Remove + Create in
        // one cycle (ONE forward step per pod per cycle).
        for spec in &view.containers {
            let observed: Vec<_> = pod_containers
                .iter()
                .filter(|c| c.name == spec.name)
                .collect();
            let running = observed.iter().any(|c| c.state == "CONTAINER_RUNNING");
            // Review P2 (incarnation fence): the Failure must describe an
            // incarnation STILL observed here under THIS uid (the fold fence
            // `tracks_incarnation`): a not-yet-RUNNING replacement (or a pod
            // the pass skips) leaves the old Failure behind, and it must
            // never recreate an OnFailure replacement that already exited 0.
            let liveness_failed = probes.liveness_failed(key, &spec.name)
                && observed.iter().any(|c| {
                    probes.tracks_incarnation(key, &view.uid, &spec.name, &c.id, c.attempt)
                });
            let recreate = match view.restart_policy.as_str() {
                "Never" => observed.is_empty(),
                "OnFailure" => {
                    if running {
                        liveness_failed
                    } else {
                        let completed = observed
                            .iter()
                            .any(|c| c.state == "CONTAINER_EXITED" && c.exit_code == 0);
                        !completed || liveness_failed
                    }
                }
                _ => !running || liveness_failed,
            };
            if !recreate {
                continue;
            }
            // T4.7: a create-time env resolution error (missing required
            // ConfigMap/Secret) blocks THIS container's create — upstream
            // CreateContainerConfigError. No image pull, no removal: the
            // runner posts the event and the next cycle retries.
            if let Some(err) = env_block(envs, key, &spec.name) {
                tracing::warn!(
                    target: "init-pro",
                    pod = %key, container = %spec.name, error = %err,
                    "kubelet: env resolution blocked the container create (cycle retries)"
                );
                continue;
            }
            // T4.14 (Q55): a bad host-mounts annotation blocks the whole
            // pod's creates for the cycle (same upstream error class).
            if let Err(err) = &hosts {
                tracing::warn!(
                    target: "init-pro",
                    pod = %key, error = %err,
                    "kubelet: host-mounts annotation blocked the create (cycle retries)"
                );
                continue;
            }
            let attempt = observed
                .iter()
                .map(|c| c.attempt)
                .max()
                .map_or(0, |a| a + 1);
            for c in observed {
                actions.push(Action::RemoveContainer {
                    pod_key: key.clone(),
                    id: c.id.clone(),
                });
            }
            ensure_image(
                &mut actions,
                &snap.images,
                &spec.image,
                &spec.image_pull_policy,
            );
            actions.push(Action::CreateStartContainer {
                pod_key: key.clone(),
                sandbox_id: keep.id.clone(),
                ccfg: Box::new(container_cfg(
                    view,
                    spec,
                    attempt,
                    log_root,
                    resolved_env_with_gpu(envs, key, &spec.name, gpu),
                    hosts.as_deref().unwrap_or_default(),
                )),
                pcfg: sandbox_cfg(view, log_root, date),
            });
        }
    }

    // Observed sandboxes whose pod is gone (deleted/unscheduled) tear down.
    for (key, sbs) in &sb_by_pod {
        if seen.contains(key) {
            continue;
        }
        for sb in sbs {
            let cs: Vec<&ContainerView> = snap
                .containers
                .iter()
                .filter(|c| c.sandbox_id == sb.id)
                .collect();
            teardown(&mut actions, key, sb, &cs);
        }
    }
    actions
}

fn sandbox_cfg(view: &PodView, log_root: &Path, date: &str) -> PodSandboxConfig {
    PodSandboxConfig {
        metadata: SandboxMetadata {
            name: view.name.clone(),
            namespace: view.namespace.clone(),
            uid: view.uid.clone(),
            attempt: 0,
        },
        labels: pod_labels(&view.name, &view.namespace, &view.uid),
        // T4.13 M4 (Q53): pod `metadata.annotations` ride along — the
        // builtin engine reads `init-pro.io/stop-grace-seconds` at stop.
        annotations: view.annotations.clone(),
        // Hostname passthrough (Sprint 20 S4, T4.2 Scope B): v1 uses the
        // pod name verbatim so containers stop inheriting the sandbox
        // host's hostname. Full upstream FQDN semantics
        // (`spec.hostname`/`spec.subdomain` composition) are deferred to
        // a later sprint.
        hostname: view.name.clone(),
        // T4.6 (Q39): date-segmented log directory
        // `<log_root>/<uid>/<YYYY-MM-DD>/`; `container_cfg`'s `log_path`
        // stays relative so containerd joins the pair itself. `exec.rs`
        // mkdirs this before `runp`.
        log_directory: crate::log_rotate::dated_dir(log_root, &view.uid, date)
            .to_string_lossy()
            .into_owned(),
    }
}

/// The env resolution error blocking one container's create, if any
/// (T4.7). Absent table entries mean "no env refs" — never a block.
fn env_block(envs: &crate::env_fetch::EnvTable, key: &str, container: &str) -> Option<String> {
    envs.get(key)?.get(container)?.error.clone()
}

/// The resolved env pairs for one container (empty when it declares no
/// refs — no table entry).
fn resolved_env(
    envs: &crate::env_fetch::EnvTable,
    key: &str,
    container: &str,
) -> Vec<(String, String)> {
    envs.get(key)
        .and_then(|m| m.get(container))
        .map(|o| o.envs.clone())
        .unwrap_or_default()
}

/// The resolved env pairs for one container with the pinned GPU devices'
/// vendor visibility env upserted LAST (T7.2, Q61): last-write-wins over
/// any user value of the same name (upstream device-manager parity — on
/// a GPU-capable node the device plane owns `CUDA_VISIBLE_DEVICES`).
/// `gpu = None` is the plain [`resolved_env`] view.
fn resolved_env_with_gpu(
    envs: &crate::env_fetch::EnvTable,
    key: &str,
    container: &str,
    gpu: Option<&crate::gpu::GpuPrepared>,
) -> Vec<(String, String)> {
    let mut pairs = resolved_env(envs, key, container);
    if let Some((resource, devices)) = gpu.and_then(|g| g.devices_for(key, container)) {
        crate::gpu::device::inject_gpu_runtime_env(&mut pairs, resource, devices);
    }
    pairs
}

/// The single GPU/host-direct backend guard (T7.2, Q61; Q60 parity).
/// `None` when the pod needs nothing from the GPU plane. Otherwise an
/// actionable create-blocking reason:
/// - a GPU or `/` host-direct pod under the containerd backend (both
///   demand the builtin engine — NO containerd fallback, Q60/Q61);
/// - a GPU pod on a node that is not GPU-capable (builtin engine + host
///   rootfs + healthy host-direct probe, GPU5);
/// - a GPU pod without the literal `init-pro.io/rootfs: "/"` annotation
///   (ordinary inference rides host-direct, Q61).
pub(crate) fn gpu_backend_guard(
    view: &PodView,
    engine_builtin: bool,
    gpu_capable: bool,
) -> Option<String> {
    let host_direct = crate::gpu::view_is_host_direct(view);
    let uses_gpu = crate::gpu::view_uses_gpu(view);
    if !uses_gpu && !host_direct {
        return None;
    }
    if !engine_builtin {
        return Some(
            "GpuUnavailable: GPU/host-direct pods require the builtin engine; \
             containerd execution is forbidden (Q60/Q61, no fallback)"
                .to_string(),
        );
    }
    if uses_gpu {
        if !gpu_capable {
            return Some(
                "GpuUnavailable: node is not GPU-capable (builtin engine with host \
                 rootfs and a healthy host-direct probe required; GPU5/Q61)"
                    .to_string(),
            );
        }
        if !host_direct {
            return Some(format!(
                "GPU pods must set the annotation {}: \"/\" \
                 (host-direct ordinary inference; Q61)",
                crate::engine::ROOTFS_ANNOTATION
            ));
        }
    }
    None
}

/// Pod UIDs whose ledger entries are safe to release (GPU4): absent from
/// the desired set AND no observed sandbox carries the uid — teardown
/// fully finished. Callers pass the PRE-execute snapshot deliberately
/// (the same race-free one-cycle-later contract as the volume cleanup
/// pass): a sandbox removed by THIS cycle's execute is released next
/// cycle, never mid-flight.
pub(crate) fn completed_gpu_teardowns(
    ledger_uids: &[String],
    desired: &BTreeMap<String, PodView>,
    snap: &Snapshot,
) -> Vec<String> {
    let live: BTreeSet<&str> = desired
        .values()
        .filter(|v| !v.deleted)
        .map(|v| v.uid.as_str())
        .collect();
    ledger_uids
        .iter()
        .filter(|uid| {
            !live.contains(uid.as_str()) && !snap.sandboxes.iter().any(|sb| sb.uid == **uid)
        })
        .cloned()
        .collect()
}

fn container_cfg(
    view: &PodView,
    spec: &ContainerSpec,
    attempt: u32,
    log_root: &Path,
    envs: Vec<(String, String)>,
    hosts: &[HostMount],
) -> ContainerConfig {
    ContainerConfig {
        metadata: ContainerMetadata {
            name: spec.name.clone(),
            attempt,
        },
        image: ImageSpec {
            image: spec.image.clone(),
        },
        command: spec.command.clone(),
        args: spec.args.clone(),
        // T4.7: create-time env/envFrom projection (never hot-updated —
        // k8s parity; the resolution table was fetched before `plan`).
        envs: envs
            .into_iter()
            .map(|(key, value)| KeyValue { key, value })
            .collect(),
        labels: container_labels(&view.name, &view.namespace, &view.uid, &spec.name),
        log_path: format!("{}.{attempt}.log", spec.name),
        // Sprint 20 S2 (T4.2 Scope B): pod volumes become CRI host mounts
        // (configMap/secret read-only); unknown volume names are skipped
        // so the CRI create fails and the cycle retries after the volume
        // pass converges.
        mounts: {
            // T4.14 (Q55): named pod volumes PLUS the hostdir kind — the
            // validated host-mounts annotation binds straight through.
            let mut mounts =
                crate::volumes::resolve_mounts(spec, &view.volumes, &view.uid, log_root);
            mounts.extend(host_mounts::cri_mounts(hosts));
            mounts
        },
        // T4.9: cpu shares/quota/period + memory limit from the spec's
        // requests/limits (upstream milliCPUToShares/milliCPUToQuota
        // conventions; the mapping lives in crate::resources).
        linux: LinuxContainerConfig {
            resources: crate::resources::linux_resources(&spec.resources),
        },
    }
}

/// Teardown order: every container stop+rm first, then the sandbox stopp+rmp.
pub(crate) fn teardown(
    actions: &mut Vec<Action>,
    pod_key: &str,
    sb: &SandboxView,
    pod_containers: &[&ContainerView],
) {
    let mut mine: Vec<&ContainerView> = pod_containers
        .iter()
        .filter(|c| c.sandbox_id == sb.id)
        .copied()
        .collect();
    mine.sort_by(|a, b| a.id.cmp(&b.id));
    for c in mine {
        actions.push(Action::RemoveContainer {
            pod_key: pod_key.to_string(),
            id: c.id.clone(),
        });
    }
    actions.push(Action::StopRemoveSandbox {
        pod_key: pod_key.to_string(),
        id: sb.id.clone(),
    });
}

/// Sprint 20 S3 (T4.2 Scope B): decide whether one image needs a pull this
/// cycle. `policy` is the RESOLVED policy from the pod spec (see
/// `objects::resolve_image_pull_policy`):
/// - `Always` — re-pull every sync cycle (upstream kubelet behavior).
/// - `Never` — never pull; create proceeds and fails at the CRI layer if
///   the image is absent, and the cycle retries (v1 behavior).
/// - `IfNotPresent` (default for pinned tags) — pull only when absent.
///   This is the airgap fallback (Q27): locally imported OCI images (via
///   `ctr -n k8s.io images import`) are found here without any network.
///
/// `imagePullSecrets` is EXPLICITLY DEFERRED (Sprint 20 / T4.2 card):
/// pulls are unauthenticated until a later sprint.
fn ensure_image(actions: &mut Vec<Action>, present: &[String], image: &str, policy: &str) {
    if image.is_empty() {
        return;
    }
    match policy {
        "Always" => {}
        "Never" => return,
        // IfNotPresent (and any unknown value falls back to it): pull only
        // when absent.
        _ => {
            if present.iter().any(|t| t == image) {
                return;
            }
        }
    }
    actions.push(Action::EnsureImage(image.to_string()));
}

/// Pod key of a container: `io.kubernetes.*` labels first, else inherit the
/// identity of its sandbox (garbage containers without either -> None).
pub(crate) fn container_pod_key(c: &ContainerView, sandboxes: &[SandboxView]) -> Option<String> {
    let ns = c.labels.get(LABEL_POD_NAMESPACE).map(String::as_str);
    let name = c.labels.get(LABEL_POD_NAME).map(String::as_str);
    if let (Some(ns), Some(name)) = (ns, name) {
        if !ns.is_empty() && !name.is_empty() {
            return Some(format!("{ns}/{name}"));
        }
    }
    let sb = sandboxes.iter().find(|s| s.id == c.sandbox_id)?;
    if sb.namespace.is_empty() || sb.name.is_empty() {
        return None;
    }
    Some(format!("{}/{}", sb.namespace, sb.name))
}

/// Bound for the whole shutdown teardown ([`drain_sandboxes`]): generous
/// enough for several retry sweeps of `crictl stop/rm/stopp/rmp` round-trips,
/// tight enough that a wedged CRI cannot hang the agent's drain (T4.1
/// follow-up, Sprint 28).
pub const SANDBOX_DRAIN_BUDGET: Duration = Duration::from_secs(15);

/// Pause between drain sweeps when the previous sweep left sandboxes behind
/// (crictl/CRI state needs a beat to settle before a retry).
const DRAIN_SWEEP_BACKOFF: Duration = Duration::from_millis(250);

/// Shutdown teardown (T4.1 follow-up, Sprint 28): drive CRI to zero
/// sandboxes so no shim outlives the containerd daemon the agent is about to
/// stop. Sweeps until CRI reports none or `budget` expires:
///
/// 1. stop + remove every container (`task`) of each sandbox FIRST — a
///    RUNNING sandbox makes CRI `StopPodSandbox` stop live containers inside
///    the request, which blows crictl's 2s deadline (`DeadlineExceeded`);
///    the sync path never sees this because `plan` tears containers down a
///    cycle before the sandbox.
/// 2. then `stopp` + `rmp` the sandbox itself.
///
/// Already-gone objects are tolerated (NotFound); transient rejections heal
/// on the next sweep. The budget bounds the whole pass — on expiry it logs
/// and returns; the caller stops containerd regardless, after THIS task is
/// joined. Returns the number of sandbox attempts issued across sweeps.
pub async fn drain_sandboxes(cri: &dyn CriBackend, budget: Duration) -> usize {
    let sweeps = async {
        let mut attempts = 0usize;
        loop {
            let sandboxes = match cri.list_sandboxes().await {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!(
                        target: "init-pro",
                        error = %e,
                        "kubelet drain: CRI sandbox list failed"
                    );
                    return attempts;
                }
            };
            if sandboxes.is_empty() {
                return attempts;
            }
            let containers = cri.list_containers().await.unwrap_or_default();
            let mut rejected = false;
            for sb in &sandboxes {
                attempts += 1;
                for c in containers.iter().filter(|c| c.sandbox_id == sb.id) {
                    if let Err(e) = cri.stop_container(&c.id).await {
                        rejected = true;
                        tracing::debug!(
                            target: "init-pro",
                            container = %c.id,
                            error = %e,
                            "kubelet drain: container stop rejected (retried)"
                        );
                    }
                    if let Err(e) = cri.remove_container(&c.id).await {
                        rejected = true;
                        tracing::debug!(
                            target: "init-pro",
                            container = %c.id,
                            error = %e,
                            "kubelet drain: container rm rejected (retried)"
                        );
                    }
                }
                if let Err(e) = cri.stop_pod_sandbox(&sb.id).await {
                    rejected = true;
                    tracing::debug!(
                        target: "init-pro",
                        sandbox = %sb.id,
                        error = %e,
                        "kubelet drain: stopp rejected (retried)"
                    );
                }
                if let Err(e) = cri.remove_pod_sandbox(&sb.id).await {
                    rejected = true;
                    tracing::debug!(
                        target: "init-pro",
                        sandbox = %sb.id,
                        error = %e,
                        "kubelet drain: rmp rejected (retried)"
                    );
                }
            }
            if rejected {
                tokio::time::sleep(DRAIN_SWEEP_BACKOFF).await;
            }
        }
    };
    match tokio::time::timeout(budget, sweeps).await {
        Ok(n) => n,
        Err(_) => {
            tracing::warn!(
                target: "init-pro",
                budget_ms = budget.as_millis() as u64,
                "kubelet drain: sandbox teardown budget exceeded"
            );
            0
        }
    }
}

/// T4.14 (Q55): POST upstream-parity `Failed` Warning events for sync
/// actions that errored — host-mode EnsureImage misses (matched back to
/// the pods referencing the image, since `Action::EnsureImage` carries no
/// pod key) and container create failures (missing rootfs dir, failed
/// bind source). Deduped by pod+message: one event per distinct failure,
/// not per cycle; keys go stale-cold via the `live` retain.
pub async fn emit_action_error_events(
    client: &HttpJson,
    node_name: &str,
    wanted: &BTreeMap<String, PodView>,
    outcomes: &[(Action, Result<(), String>)],
    last: &mut BTreeMap<String, String>,
    now: &str,
) {
    let mut live: BTreeSet<String> = BTreeSet::new();
    for (action, res) in outcomes {
        let Err(message) = res else {
            continue;
        };
        let targets: Vec<(&str, &PodView, String)> = match action {
            // The pull failed for every pod that wants this image.
            Action::EnsureImage(image) => wanted
                .values()
                .filter(|v| !v.deleted && v.containers.iter().any(|c| c.image == *image))
                .map(|v| {
                    (
                        v.key.as_str(),
                        v,
                        format!("image {image:?}: pull/presence failed"),
                    )
                })
                .collect(),
            Action::CreateStartContainer { pod_key, ccfg, .. } => {
                let Some(view) = wanted.get(pod_key) else {
                    continue;
                };
                let name = ccfg.metadata.name.clone();
                vec![(
                    pod_key.as_str(),
                    view,
                    format!("container {name}: create failed"),
                )]
            }
            _ => continue,
        };
        for (pod_key, view, what) in targets {
            let dedup = format!("{pod_key}\0{message}");
            live.insert(dedup.clone());
            if last.contains_key(&dedup) {
                continue;
            }
            let event = failed_event(
                &view.namespace,
                &view.name,
                &view.uid,
                &what,
                message,
                node_name,
                now,
            );
            let path = format!("/api/v1/namespaces/{}/events", view.namespace);
            match client.post_json(&path, &event).await {
                Ok((201, _)) => {
                    last.insert(dedup, message.clone());
                }
                Ok((code, body)) => tracing::debug!(
                    target: "init-pro",
                    code = code, %body,
                    "kubelet: action error event POST rejected"
                ),
                Err(e) => tracing::debug!(
                    target: "init-pro",
                    error = %e,
                    "kubelet: action error event POST failed"
                ),
            }
        }
    }
    last.retain(|k, _| live.contains(k));
}

/// One `Failed` Warning event (Q55): `message` is the actionable backend
/// error, `what` names the image or container it belongs to.
fn failed_event(
    namespace: &str,
    pod: &str,
    uid: &str,
    what: &str,
    message: &str,
    node: &str,
    now: &str,
) -> serde_json::Value {
    serde_json::json!({
        "apiVersion": "v1",
        "kind": "Event",
        "metadata": {
            "generateName": format!("{pod}."),
            "namespace": namespace,
        },
        "involvedObject": {
            "kind": "Pod",
            "apiVersion": "v1",
            "namespace": namespace,
            "name": pod,
            "uid": uid,
        },
        "reason": "Failed",
        "message": format!("{what}: {message}"),
        "type": "Warning",
        "count": 1,
        "firstTimestamp": now,
        "lastTimestamp": now,
        "source": {"component": "kubelet", "host": node},
    })
}
