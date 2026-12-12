# k3as Game `clone3` Deployment Scaffold & Secret Contract (SSOT — TODO 06-2)

Standard engineering contract for deploying all 5 in-scope games (`game-maple`, `game-mu`, `game-dhzg`, `game-xianmeng`, `game-kop`) onto `k3as` built-in `clone3` (`--container-engine builtin`, `--builtin-rootfs host`) behind the built-in `openrusty` Router.

## 1. Directory Layout

```text
manifests/games/
  README.md                  # This contract
  _templates/                # Reusable validated templates (Deployment, StatefulSet, Service, Ingress, Secret.example)
  maple/                     # Batch 1 (Init 07) — node04
  mu/                        # Batch 1 (Init 07) — node02
  dhzg/                      # Batch 2 (Init 08) — node02
  xianmeng/                  # Batch 2 (Init 08) — node04
  kop/                       # Batch 3 (Init 09) — node02
```

## 2. Mandatory `clone3` Workload Rules

1. **Rootfs & Host Mounts (`:ro` vs `:rw` isolation)**:
   - Declare `init-pro.io/rootfs: "/"` (or a staged host-rootfs under `<data-dir>/engine/images/<name>`).
   - Declare `init-pro.io/host-mounts` using exact `container-path=host-path:ro|rw` syntax (enforced via `nsrun` `mount_setattr`):
     - **`:ro`** for binaries, static web roots, WZ/NX/SWF/audio/game data assets;
     - **`:rw`** strictly limited to database directories, logs, backups, and upload directories.
   - Never overlap `init-pro.io/host-mounts` container paths with `spec.containers[].volumeMounts[].mountPath`.
2. **Resource Limits (cgroup v2)**:
   - Every container MUST define `resources.requests` and `resources.limits` for both `cpu` and `memory` so a single game cannot OOM or starve the host.
3. **Graceful Shutdown & Health Probes**:
   - Every pod MUST set `terminationGracePeriodSeconds: 30` (or higher for large DB flushes).
   - Binaries that save state on `SIGINT` (rather than `SIGTERM`) should be wrapped with `trap 'kill -INT $PID; wait $PID' TERM INT` so `clone3` `SIGTERM` cleanly triggers save-and-exit.
   - Every container MUST declare both `readinessProbe` and `livenessProbe` (`httpGet` or `tcpSocket`).
4. **Node Isolation (`node03` LLM GPU Protection)**:
   - Game pods MUST pin to `node02` or `node04` (`nodeSelector` / `nodeName`) and MUST NEVER tolerate `init-pro.io/workload=llm-inference:NoSchedule`.

## 3. Zero-Hardcoded-Secret Security Baseline

- **Zero credentials in Git**: Database passwords, login signing secrets, and admin tokens MUST NEVER appear in any committed manifest, script, or config.
- **Secret Delivery**:
  - Inject env vars via `envFrom: [{ secretRef: { name: <game>-secrets } }]` or `env[].valueFrom.secretKeyRef`.
  - Mount Secret files via `volumes[].secret` (materialized by `k3as` kubelet at mode **`0600`**).
- **Operational Workflow**:
  - Commit only `<game>-secret.yaml.example` with `REPLACE_WITH_*` placeholders.
  - Populate live cluster Secrets from host-local `0600` env files via `scripts/apply-game-secret.sh`.
- **Automated Gates**:
  ```bash
  bash scripts/scan-game-secrets.sh manifests/games
  python3 scripts/validate-game-manifests.py manifests/games --apiserver http://192.168.31.57:6443
  ```
