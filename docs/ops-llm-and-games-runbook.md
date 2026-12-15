# k3as Unified Operations Runbook: ORLM `Llm`, GPU Fleet & 5 `clone3` Games

Single operational manual for daily maintenance, model hot-swap, game rollouts, online backups, disaster recovery, and security patrols across `node02`, `node03`, and `node04`.

---

## 1. Cluster Topology & Service Anchors

| Node | IP | Core Daemons | Hosted Workloads (`k3as clone3`) | Persistent Data / Backups |
|------|----|--------------|----------------------------------|---------------------------|
| `node02` | `192.168.31.57` | `k3as-server` (`:6443`, `:80`, `:443`, `:8180`), `k3as-node-agent` | `game-mu` (`mu-core-0` 5/5 `CLONE_NEWNET`, `mu-static`), `game-dhzg` (`dhzg-server` TCP `:8888`, `dhzg-web`), `game-kop` (`kop-server` TCP `:19733`, `kop-web`), `default/{code-grapher,echo}` | `/data/mu`, `/data2/dhzg`, `/var/lib/kop`, `/data/hdw/kop`; backups `/data2/k3as-backups/games` |
| `node03` | `192.168.31.224` | `k3as-node-agent` (3×V100 `sm_70`) | `llm-system/qwen4-35b-a3b` (`:9001`, GPUs `[0,1]`), `llm-system/qwen38-27b` (`:9003`, GPU `[2]`) | `/opt/models/*`, `/opt/orlm/spill` |
| `node04` | `192.168.31.159` | `k3as-agent` (`:8180` edge LLM Router), `opencoder-server` (`:8091`), `mysql` (`127.0.0.1:3306`) | `game-maple` (4 Pods, TCP `:8484`), `game-xianmeng` (`xianmeng-server` `:8082`, `xianforge-studio` `:18085`) | `/data/MapleStory-Server`, `/data/maplestory-wasm`, `/data/xianmeng`; backups `/data/k3as-backups/games` |

- **Router TLS CA**: `node02:/root/k3as-d/server/server/router-tls/ca.crt` (covers `192.168.31.57`, `192.168.31.159`, `k3as.local`, `{llm,cg,echo,maple,mu,dhzg,xianmeng,kop}.k3as.local`).
- **Dual-entry routing matrix**: see [router-ingress-topology.md](router-ingress-topology.md).
- **Retired legacy artifacts & rollback anchors**: see [legacy-retirement-audit.md](legacy-retirement-audit.md).

---

## 2. Node Lifecycle & Binary Rollout SOP

### 2.1 Safe `init-pro` Release Upgrade (`node02` / `node03` / `node04`)
```bash
# 1. Build & audit on node04
cd /root/k3as
bash scripts/unsafe-audit.sh && bash scripts/engine-singlethread-check.sh
cargo build --release --locked --bin init-pro

# 2. Back up current binary on target node BEFORE replacing
ssh node02 'cp -a /root/k3as-d/bin/init-pro /root/k3as-backups/init-pro.prev'
scp target/release/init-pro node02:/root/k3as-d/bin/init-pro.new

# 3. Atomic swap + paired restart (CRITICAL on node02: restart BOTH server & node-agent!)
ssh node02 'mv /root/k3as-d/bin/init-pro.new /root/k3as-d/bin/init-pro && \
            systemctl restart k3as-server.service k3as-node-agent.service'

# 4. Verify all pods + flannel CLONE_NEWNET endpoints + Router routes
python3 scripts/games-patrol.py
```
> **Important (`node02` flannel rule)**: Whenever `k3as-node-agent` restarts, verify `CLONE_NEWNET` Pods (`mu-core-0`, `mu-static`, `dhzg-web`, `kop-web`) via `games-patrol.py`; recreate any Pod whose veth detached.

### 2.2 Node Drain & Maintenance
- Check active Pods/Llms before stopping an agent: `curl -sS http://192.168.31.57:6443/api/v1/pods` and `/apis/init-pro.io/v1/llms`.
- Never evict `node03` active GPUs while training or inference jobs are active; `kubelet::runner` `WaitForCacheSync` preserves GPU leases across clean agent restarts.

---

## 3. ORLM `Llm` & GPU Operations SOP

### 3.1 Inspect Live `Llm` & GPU Capacity
```bash
# Inspect all Llm resources and GPU allocations
curl -sS http://192.168.31.57:6443/apis/init-pro.io/v1/namespaces/llm-system/llms | jq '.items[] | {name:.metadata.name, phase:.status.phase, gpus:.spec.gpu.deviceIndices, endpoint:.status.endpoint}'
# Inspect node GPU capacity vs allocatable
curl -sS http://192.168.31.57:6443/api/v1/nodes/node03 | jq '.status | {capacity, allocatable}'
# Verify openrusty LLM Router models
curl -sS http://192.168.31.57:8180/v1/models
curl -sS http://192.168.31.159:8180/v1/models
```

### 3.2 Declarative Model Hot-Swap & Gate Verification
- **Hot-swap (RAM-resident pool)**: annotate the `Llm` with `llm.init-pro.io/unload-models` / `llm.init-pro.io/load-models` (see `manifests/llm/orlm-multimodel-swap-example.yaml`); `kubelet::llms` invokes `POST /v1/models/{unload,load}` in-place without recreating GPUs.
- **Offline CI gate**: `bash scripts/llm-router-e2e.sh` (also runs in `scripts/all-gates.sh`).
- **Real 3×V100 hardware gate**: `bash scripts/llm-real-gpu-e2e.sh` (logs saved to `node04:/data/k3as-backups/gates/`).

---

## 4. Single-Game Rolling Update & Secret Rotation SOP

1. **Secret rotation (ZERO plaintext in Git/manifests)**:
   ```bash
   umask 077 && TMP=$(mktemp /tmp/game-sec.XXXXXX)
   # populate KEY=VALUE lines in $TMP without echoing to terminal
   bash scripts/apply-game-secret.sh <namespace> <secret-name> "$TMP" http://192.168.31.57:6443
   rm -f "$TMP"
   ```
   > `k3as` kubelet projects `Secret.data` as plain strings (never base64); always use `scripts/apply-game-secret.sh`.
2. **Pre-deploy gates (MANDATORY before touching live Pods)**:
   ```bash
   bash scripts/scan-game-secrets.sh manifests/games
   python3 scripts/validate-game-manifests.py manifests/games/game-<name> --apiserver http://192.168.31.57:6443
   ```
3. **Host-mount `:ro,noexec` rule**: binaries MUST live in `/usr/local/bin/` (for `rootfs: "/"`) or inside staged `CLONE_NEWNET` rootfs (`scripts/stage-mu-rootfs.sh`, `scripts/stage-static-rootfs.sh`); never `execve` from a `:ro` `host-mounts` directory.
4. **Safe Deployment refresh**: for `strategy: Recreate` stateful games, take a read-only backup first (Section 5), apply updated manifest, wait for `Running / Ready=True`, and run the game's verifier (`scripts/verify-{maple-mu,dhzg,xianmeng,kop}-router-e2e.py`).
5. **KNOWN ISSUE - Recreate hold never clears for host-direct Pods without a GPU (INF4, T7.6)**: the Deployment controller pins the new ReplicaSet at 0 until the hosting node writes `status.initProRuntime.released[<podUID>]` (`Progressing=False / OldRuntimeTeardownPending / release-unacked`), but the kubelet only records `released` from the GPU ledger, i.e. for Pods that held a GPU allocation. A `init-pro.io/rootfs: "/"` Pod with no GPU request (e.g. `game-maple/maple-web`) therefore hangs at 0 replicas after any template change (observed 2026-12-15). Operator workaround once the old runtime is verifiably gone (`ss -ltnp` shows no listener, `/sys/fs/cgroup/init-pro/c-<id>` is gone, no `engine serve --socket .../c-<id>` process):
   ```bash
   curl -s -X PATCH -H 'Content-Type: application/merge-patch+json' \
     -d '{"metadata":{"annotations":{"init-pro.io/teardown-since":null,"init-pro.io/teardown-pending":null}}}' \
     http://192.168.31.57:6443/apis/apps/v1/namespaces/<ns>/deployments/<name>
   ```
   Clearing both annotations makes `evaluate_recreate_hold` take the FastPath and the new Pod starts within seconds. Never clear them while the old container still runs (that is the race INF4 exists to prevent).
   **Root cause (two kubelet gaps, both fixed in-repo 2026-12-15, `crates/kubelet/src/gpu{.rs,/ledger.rs,/lease.rs}`)**: (1) only GPU holders ever produced a `released` record, so device-less host-direct Pods never acked; (2) even GPU acks were written ONCE a few seconds after the hold began, so the controller's `at > teardown-since + 60s` clock-skew rule could never be met. The kubelet now remembers every live host-direct Pod in the GPU ledger (`host_direct_pending`, additive v2 field), acks its `teardown-complete` record once the Pod is gone from desired AND the observed snapshot, and re-stamps that record every 10s for 10 minutes so the hold completes by itself ~60–70s after the old runtime is gone. **The fix is binary-side**: it takes effect only after the hosting node runs a post-fix `init-pro` (Section 2.1 SOP). Until then the annotation-clearing workaround above is still required for any template change to a host-direct Deployment.

---

## 5. Strictly Read-Only Online Backup, Restore Drill & One-Click Rollback

- **Automated daily `CronWorkflow`s**:
  - `default/games-backup-node02-daily` (`03:00 Asia/Shanghai` → `mu`, `dhzg`, `kop` → `node02:/data2/k3as-backups/games`, 14d retention).
  - `default/games-backup-node04-daily` (`03:30 Asia/Shanghai` → `maple`, `xianmeng` → `node04:/data/k3as-backups/games`, 14d retention).
- **Manual on-demand backup + isolated restore drill**:
  ```bash
  # On node04 (maple MySQL + xianmeng Turso MVCC hot /admin/backup)
  SNAP=$(/usr/local/bin/k3as-game-backup --node node04 | jq -r .snapshot_dir)
  python3 /root/k3as/scripts/game-restore-drill.py --snapshot "$SNAP"

  # On node02 (mu MySQL via nsenter CLONE_NEWNET + dhzg/kop SQLite online backup API)
  ssh node02 '/usr/local/bin/k3as-game-backup --node node02'
  ```
- **Emergency rollback to pre-migration host services**:
  - Every cutover stored a tested `rollback.sh` under `node02:/root/k3as-backups/{07-3,07-4,08-1,08-2,08-3,09-1,09-2}/` and `node04:/root/k3as-backups/{07-1,07-2,08-3,09-2}/`. Scale down or delete the `k3as` Deployment first to release ports, then run the target `rollback.sh`.
- **KNOWN ISSUE (2026-12-15): `games-backup-node02-daily` CronWorkflow fails at the MU mysqldump leg.** The backup Pod runs in its own PID/net namespaces, so `k3as-game-backup` cannot see the host `mysqld` process and its `nsenter -t <pid> -n` fallback never engages; mysqldump then aims at the Pod's own loopback and exits with `Can't connect to server on '127.0.0.1' (115)`. `mu`/`dhzg`/`kop` therefore had no fresh snapshot since 2026-12-12. **Mitigation until the engine gains a host-PID escape (or MySQL is exposed on the pod IP): run the host-side backup after every change and at least daily** —
  ```bash
  ssh node02 '/usr/local/bin/k3as-game-backup --node node02'
  ```
  A host-side run is equivalent (same artifact layout + `.sha256` manifests) and `games-patrol.py` accepts it as the freshness source of record. `games-backup-node04-daily` is unaffected (maple/xianmeng DBs are host-reachable).

---

## 6. Unified Health Patrol, Security Audit & Scheduled Automation

```bash
# 1. One-command patrol for all 5 games + secrets + backups + port isolation (49 checks)
python3 /root/k3as/scripts/games-patrol.py --format md
python3 /root/k3as/scripts/games-patrol.py --format json --out-json /data/k3as-backups/gates/latest-patrol.json

# 2. Dual-entry HTTP/HTTPS/WSS Router topology probe
ssh node02 'cat /root/k3as-d/server/server/router-tls/ca.crt' > /tmp/k3as-ca.crt
python3 /root/k3as/scripts/verify-router-topology.py --router-ip 192.168.31.57 --apiserver http://192.168.31.57:6443 --ca-cert /tmp/k3as-ca.crt --probe-ip 192.168.31.159

# 3. Host legacy cleanliness check (zero Docker/Nginx/systemd game leftovers)
bash /root/k3as/scripts/verify-host-cleanup.sh node04
ssh node02 'bash -s node02' < /root/k3as/scripts/verify-host-cleanup.sh
bash /root/k3as/scripts/verify-host-cleanup.sh pods
```
- **Periodic automation**: invoke `python3 /root/k3as/scripts/games-patrol.py --format json` from an `opencoder` `/schedule` cron job (non-zero exit code on any check failure, with exact `scope`/`check`/`target` attribution).

---

## 7. Game Client Entry Invariants (learned from the 2026-12-15 "MU / Maple unplayable" incident)

1. **Never probe `mu-game:4089` (or any game gateway port)**: every TCP connect triggers `ClientUpwardHandler.channelConnected` -> `GatewaySocketClient.connect(127.0.0.1:4088)` and the dial is never reclaimed. One kubelet tcpSocket probe produced 56k ESTAB sockets and `EADDRNOTAVAIL` in the pod netns. Probe the HTTP servlet (`7417`) instead — `manifests/games/game-mu/mu-core-statefulset.yaml` carries the comment.
2. **LAN path aliases are not free**: under `strip-prefix` the LAN host only serves `/<game>/...`; absolute asset/resource URLs fall through to the `code-grapher` catch-all SPA and return HTML. Two rules follow:
   - SPA builds must resolve their base from `location.pathname` at boot (MU: `window.__APP_BASE__` + Vite `base: "./"`; Maple WASM: `basePrefix` in `index.html`).
   - Backends minting absolute URLs must mirror the Router's `X-Forwarded-Prefix` (MU `server.xml` -> `<res ip="/mu/qj/res_pristine"/>`, `<cfgpath ip="/mu/qj/configs"/>`). Without it the MU client requested `/qj/configs/90011.swf` at the domain root, got HTML, and never reached the game server.
3. **Client socket endpoints stay loopback**: MU keeps `<login ip="127.0.0.1" port="4089"/>` because Ruffle `socketProxy` maps `127.0.0.1:{4089,14189,843}` to the same-origin `/ws/game` bridge on both entries. Do not "fix" them to the node IP.
4. **Browser gameplay gate** (the only gate that catches the whole class above):
   ```bash
   ssh node02 'cat /root/k3as-d/server/server/router-tls/ca.crt' > /tmp/k3as-router-ca.crt
   ssh node02 'cat /root/k3as-d/server/server/router-tls/tls.crt' > /tmp/k3as-router-tls.crt
   # Section 3 covers both LAN aliases; exporting a test account also runs the
   # authenticated MU gameplay leg (login -> /mu/play/1 -> /mu/ws/game frames).
   MU_E2E_USER=<web-account> MU_E2E_PASS=<password> \
     python3 /root/k3as/scripts/verify-maple-mu-router-e2e.py \
       --router-ip 192.168.31.57 --ca-cert /tmp/k3as-router-ca.crt --tls-cert /tmp/k3as-router-tls.crt
   ```
   Positive gameplay evidence beyond the WS frames: `mu-game` logs `CenterManager - one player s1.<name> enter game`, and `mugame_0001.mu_role.login_time/logout_time` advance for the test account.
5. **A legacy entry must redirect, never half-serve**: `http://192.168.31.159:8000/` (pre-migration Maple html-server port) is kept alive by the host-direct `maple-web` Pod, but a bare static server cannot answer the WASM client's same-origin `/ws` + `/assets-ws` (`config.json` `SameOriginRouter=true` derives them from `window.location`), so the login screen booted and could never connect. The container `maple-legacy-redirect` (`scripts/maple-legacy-redirect.py`, 302 -> `https://192.168.31.57/maple/<path>?<query>`, `Cache-Control: no-store`, `/healthz` -> 200, Host header never reflected) owns `:8000`; the static server moved to `:8001` behind the unchanged `maple-web:8000` Service. Host prerequisites on node04: `/usr/local/bin/maple-legacy-redirect` installed from the repo script and `/usr/bin/python3` present; the command uses the absolute interpreter path because `nsrun` exec has no `PATH` (a relative `python3` fails with ENOENT and crash-loops). Gate: section 3 navigates the legacy bookmark and asserts it boots on the Router host with WS 101 (`--node04-ip ''` skips where the shim is not deployed). The target is HTTPS on purpose: the pthread WASM client needs `SharedArrayBuffer`, which only exists in a secure context, so `http://192.168.31.57/maple/` loads the shell but cannot run the client (CDP: `isSecureContext=false`, `sab=undefined`). Treat `https://192.168.31.57/maple/` as the only zero-config Maple entry (one-time self-signed Router CA acceptance). Domain names (`maple.k3as.local`, ...) resolve nowhere by default - there is no LAN DNS wildcard; clients need the `/etc/hosts` line from `docs/router-ingress-topology.md` §3.2 or must use the IP alias.
