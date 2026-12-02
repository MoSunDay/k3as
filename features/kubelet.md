# kubelet (T4.2)

The kubelet equivalent: `crates/kubelet` (one of the 21 workspace
members), dependency-light and pure-functional. It watches its assigned
pods, drives them to running over the T4.1 CRI seam, and reports pod + node
status back to the apiserver. Q26 is the CRI-client strategy, Q27 the
airgap workload image (`plans/init-pro/decisions.md`); as-built detail
in `plans/init-pro/plan/04-node.md` (T4.2). Scope A+B+C all done —
T4.2 closed at Sprint 24 (Q31): Scope B (Sprint 20) HTTP probe engine,
emptyDir/configMap/secret volumes, imagePullPolicy, hostname (golden
G26); Scope C (Sprint 24) `kubectl logs`/`exec` end-to-end over the
apiserver relay -> kubelet listener -> crictl (golden G30), with
`scripts/local-up.sh` promoted to the official single-node UX. See
`agents.md` and root `CHANGELOG.md` (Sprint 24).

## Shape (public API)

- `kubelet::spawn(cfg: KubeletConfig, cri: Arc<dyn CriBackend>,
  shutdown: infra::Shutdown) -> Vec<tokio::task::JoinHandle<()>>` —
  five long-running loops (watch, sync, node/lease, local log/exec
  listener, and since T4.6/Q39 the copytruncate log-rotation sweep);
  the caller owns the handles.
- `KubeletConfig::new(server_url, node_name, data_dir)`;
  `kubelet::default_node_name()`; sandbox image override via
  `INIT_PRO_SANDBOX_IMAGE`.
- Agent wiring (`crates/cli`): the kubelet spawns only when
  `--server` is `http://` — `https://` is rejected with a warning and
  the kubelet is skipped (the apiserver is HTTP-only, Q21).
  `--node-name` flag added. Drain order: kubelet → runtime
  (containerd) → apiserver → controllers → scheduler.

## Loops and same-sweep hardening

1. **watch** — own minimal HTTP/1.1 client + chunked framing
   (`http.rs`, `framing.rs`, `watch.rs`): LIST then watch
   `/api/v1/pods`, maintaining a desired map filtered by
   `spec.nodeName == node_name`.
2. **sync** — level-driven: diff desired vs a CRI snapshot →
   sandbox/container create/start/stop/remove; then a status pass
   PUTting `pods/status` only when semantically changed.
3. **node** — registers the Node object and heartbeats the
   `kube-node-lease` Lease; node `status` is PUT only on a semantic
   change (capacity/allocatable/conditions/addresses), with clock-only
   changes refreshed at most every 300 s (B2, long-run sweep).
4. **local logs+exec listener** — since T4.2 Scope C (Q31): a plain-HTTP
   server on `<node-ip>:<kubelet-port>` (`server.rs`) serving
   `/pods/{pod_uid}/containers/{container}/log|exec`; the apiserver
   relay dials it instead of shelling crictl locally.
5. **log rotation sweep** — since T4.6 (Q39): logs live in date
   directories `<data_dir>/pods/<pod-uid>/<YYYY-MM-DD>/<container>.
   <attempt>.log` (date pinned at plan time); a 60s sweep copytruncates
   any live file >= 100 MiB (5 generations retained, `log_rotate.rs`),
   never touching the `volumes/` sibling tree.
6. **bounded re-LIST + teardown (P-D, same sweep)** — the pod watch and
   the Agent watch back off their re-LIST pause 500 ms doubling to 5 min
   (`watch_backoff.rs`, K10; a cycle that ran >= 60 s resets the
   counter); the agent's shutdown bounds the kubelet drain
   (`stopp`+`rmp`) at 20 s (C6); kubelet HTTP body reads carry a byte cap
   and `RawBody` parses the chunk size as hex (RFC 7230, K7); probe
   period/timeout/threshold are clamped to >= 1 (K9).

## Status model

- `phase` Running/Pending; conditions `PodScheduled` + `Ready`;
  `containerStatuses` with `containerID` `cri://<id>` and
  `restartCount` = crictl attempt number.
- Backed by a new apiserver subresource `PUT pods/status`
  (`crates/apiserver/src/pod_status.rs`): read-first, merges ONLY
  `.status`, CAS on the entry's `mod_revision`.
- Sprint 18 (S1): podIP/podIPs + hostIP=127.0.0.1 emission — every
  SANDBOX_READY sandbox is enriched with `crictl inspectp -o json`
  (`runtime::cri_json::PodSandboxInspect` + `cri.rs`
  `inspect_pod_sandbox`), and `status.rs` surfaces
  `status.network.ip`; podIP is part of the semantic-change key so a
  late-arriving CNI address re-triggers the PUT. The Node object
  advertises an InternalIP address (`objects.rs`).

## 2026-12-01 review-closeout as-built (T4.2 + T7.7/Q63)

- **Probe declarations are tri-state** (`probes.rs`): a declared but
  malformed or unsupported probe parses to `ProbeHandler::Invalid` with a
  reason, never runs, and keeps its container NotReady (Warning event); a
  NAMED `httpGet`/`tcpSocket` port is invalid instead of a silent fallback
  to 80. `terminationGracePeriodSeconds` is a recognized knob validated as
  a POSITIVE integer (`0` rejected) and otherwise ignored;
  `tcpSocket.host` is rejected (probes always target the pod IP).
- **UID-incarnation isolation** (`probes.rs`, `probe_dispatch.rs`,
  `status.rs`): a probe result is folded only into the incarnation it ran
  against (`PodProbeState::tracks_incarnation`, defined in `probes.rs`);
  sandbox selection is by pod UID, never namespace/name alone; the same
  fence covers the sandbox/status caches.
- **Status writes** (`status.rs`): the real pod UID plus dedupe of
  ready/hostIP/podIPs (the semantic-change key), so a late CNI address or a
  same-name recreate cannot be mis-attributed.
- **Hardened workspace bounded isolated I/O**
  (`agent_sandbox_workspace_io*.rs`, `agent_exec_workspace_plan.rs` /
  `_stage.rs`): each `std::fs` step runs on its own detached worker under
  one lease and one budget; a step that does not return quarantines the
  MOUNT ROOT; two independent pools (`Workspace` / `Stage`); transient I/O
  verdicts map to retryable `Pending`, deterministic failures stay terminal
  `Failed`. Attempt identity is never reused while a detached worker lives,
  and `Drop` requires the same lease (`gen`-fenced release).
- **Bounded fair probe pass** (`probe_dispatch.rs`): due-age ascending,
  then stable identity, so the cap rotates across pods that stayed due.
- **Same-UID reset marker** (`agents_slot.rs`, `agents.rs`): the orphan
  reset marker is cleared only by the exact `Pending`/`Restarted` echo of
  the same UID (`objs::is_reset_echo`); a `Running` record leaves it.
- **Boundary**: the legacy non-hardened runner's spawn/chdir and the inline
  `/proc/self/mounts` read remain OUTSIDE the new I/O isolation.

## CRI seam + airgap image (Q26/Q27)

- CRI via the `crates/runtime` `CriCtl` backend (vendored-crictl
  subprocess, Q26 route B) behind the `CriBackend` trait.
- Workload image (registries blocked in this env): static pause
  (`gcc -static -Os`) + hand-assembled OCI layout via
  `scripts/build-pause-image.sh` → `init-pro.local/pause:0.1`,
  imported through the staged `ctr` — no registry access.
- CNI: containerd CRI requires an eth0 IP on sandboxes. Since T4.3
  Scope A (Q34) the staged conflist is `10-flannel.conflist`
  (runtime/stage.rs) — the flannel meta-plugin delegating to
  bridge/host-local — so each node hands out IPs from its own
  `spec.podCIDR` /24, allocated by the node_cidr controller from
  `--cluster-cidr` (default 10.42.0.0/16) instead of one fixed subnet.

## End-to-end (the G25 flow)

```sh
cargo build --workspace --locked
scripts/build-pause-image.sh /tmp/pause.tar init-pro.local/pause:0.1
./target/debug/init-pro server --data-dir /tmp/srv --bind-address 127.0.0.1 --https-listen-port 6443 &
INIT_PRO_SANDBOX_IMAGE=init-pro.local/pause:0.1 ./target/debug/init-pro agent \
    --data-dir /tmp/ag --server http://127.0.0.1:6443 --node-name node1 &
INIT_PRO_DATA_DIR=/tmp/ag ./target/debug/init-pro ctr -n k8s.io images import /tmp/pause.tar
./target/debug/init-pro kubectl apply -f deployment.yaml   # -> Running+Ready
```

## Known limits

Real image pulls, node capacity/status richness; no `attach` or
port-forward — the relay is logs/exec only (documented Q31 deviation).

## Proof

- Historical (T4.2 Scope A era, Sprint 18): ~139 tests in
  `crates/kubelet/` (91 in `src/` + 48 in `tests/`, incl. a fake-CRI
  end-to-end over a real HTTP fake apiserver); the workspace tally was
  then ~937 (the Sprint 18 bump was +3 status tests for
  podIP/podIPs/hostIP) — superseded. Latest recorded (2026-12-01
  review-closeout all-gates r1 — **r1 code face**, old-code-face history
  since the 2026-12-01c review-fix r2; superseded by the 2026-12-02
  trial-closure face — fresh workspace tally in `plans/init-pro/index.md`):
  kubelet lib **510 passed / 0 failed** inside the workspace **2198 passed
  / 0 failed / 0 ignored** run (details in the last bullet below).
- Golden G25 — 3 assertions: pod Running+Ready on the agent node;
  killed container restarted with a new id; Deployment delete → zero
  sandboxes. Gated on the vendor bundle + `cc`, SKIPs otherwise.
- 2026-12-01 review-closeout all-gates (**r1 code face — old-code-face
  history since the 2026-12-01c review-fix r2**; the r2 all-gates run and a
  r2 face is committed (24a79ee); the 2026-12-02 trial-closure face carries
  the fresh evidence; see the
  `plans/init-pro/index.md` 2026-12-01c entry): kubelet lib **510/0** inside
  the workspace 2198/0/0 run (`/tmp/all-gates-review-closeout-r1.log`, rc
  0, gate dir `/tmp/init-pro-all-gates.uBfFFd`, 06:55:35 -> 07:19:58);
  golden 97/0 (G25/G26/G30 in the inventory; `SKIP g24` best-effort — 97 OK
  lines when that best-effort pull SKIPs, 98 when it passes), coverage 46
  suites / 319 cases / 0 uncovered; source fingerprint `c2087720…` before
  = after; host 49 monitor windows `external_heavy_io=none`. No hardware
  claim. Same r1 code face: clean 10800 s soak r1 PASS 7/7 (2026-12-01
  07:56:46 -> 10:56:46 +08:00, log
  `/tmp/soak-review-closeout-clean-10800-r1.log`, rc 0; same `ec9cd211…`
  binary as the all-gates r1 gate; SK2 8516 iterations ERRS=0; SK3 RSS
  49/136/115M < 209M; SK6 SIGTERM -> exit 0 in 0 s; 359 monitor windows
  zero external hits) — a server-process long-run that closes only that r1
  code face's SK3/RSS acceptance, not a heap root-cause analysis and not a
  kubelet hardware claim; full facts in `CHANGELOG.md`. The 2026-12-01 r4
  PASS remains old-code-face history. Boundary note: the kubelet crate (and
  `common/workspace.rs`) also carries uncommitted edits with mtimes after
  the r1 gate (2026-12-01 20:32–22:22: `agent_exec_workspace*.rs`,
  `probe_dispatch*.rs`, `nfs_mount.rs`, `sync.rs`, `agent_exec*.rs`,
  `runner.rs`, `agents.rs`); their semantics are NOT registered in this
  card and the r1 evidence above says nothing about them.
