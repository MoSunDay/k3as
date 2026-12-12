# Legacy Game & Router Retirement Audit (TODO 09-2)

All 5 in-scope games (`game-maple`, `game-mu`, `game-dhzg`, `game-xianmeng`, `game-kop`) and the built-in `openrusty` Router/LLM Gateway are now 100% hosted by `k3as` (`clone3` engine). Every retired legacy unit, Nginx site, Docker container, and obsolete directory was backed up with a tested `rollback.sh` before removal, while all game static assets and database archives remain intact.

## 1. Retired Artifacts Inventory

| Node | Category | Retired Artifacts | Backup & Rollback Anchor | TODO |
|------|----------|-------------------|--------------------------|------|
| `node04` | Docker | 4 MapleStory containers (`ms-game-server`, `ms-web-server`, `ms-ws-proxy`, `ms-assets-server`) — **0 Docker containers remaining** | `node04:/root/k3as-backups/07-1/`, `07-2/` | `07-1`, `07-2` |
| `node04` | Legacy Repo | `/root/42` (obsolete LÖVE2D XianMeng prototype) | `node04:/root/k3as-backups/08-3/legacy-node04-root-42.tar.gz` | `08-3` |
| `node04` | systemd | `beidou.service` (old HeavenMS), `openrusty.service`, `openrusty.socket` (replaced by `k3as-agent` built-in LLM Router `:8180`) | `node04:/root/k3as-backups/09-2/rollback.sh` | `09-2` |
| `node02` | systemd (historical) | `maplestory.service`, `journey-*.service` (4 units), `game-server.service` (old UDP/9000 RUDP) | `node02:/root/k3as-backups/07-2/`, `08-3/rollback.sh` | `07-2`, `08-3` |
| `node02` | systemd (retired games) | 22 units/timers: `dhzg-server`, `kop-server`, `gateserver-log-watch` (obsolete Wine log watcher), `ggeserver*` (2), `mu-{mysql,secure,login,game,web,loopback-ports}` (6), `mu-matrix-nightly.{service,timer}` (2), `mu-stream-*` (9) | `node02:/root/k3as-backups/09-2/rollback.sh` | `07-3`, `07-4`, `08-1`, `09-1`, `09-2` |
| `node02` | Nginx | 4 game sites (`mu`, `dhzg-web.conf`, `kop`, `mlbb-poc.conf`) + stopped/disabled zero-site `nginx.service`; legacy ports `:83`, `:8086`, `:8092`, `:8093` closed | `node02:/root/k3as-backups/07-4/`, `08-2/`, `09-1/`, `09-2/rollback.sh` | `07-4`, `08-2`, `09-1`, `09-2` |
| `node02` | iptables | Manual `enp5s0` `DROP` rules for MU ports (superseded by `CLONE_NEWNET` `mu-core-0` Pod) | `node02:/root/k3as-backups/07-3/rollback.sh` | `07-3` |
| `node02` | Orphaned Test Procs | 3 `ppid=1` dead-port `kop-soak-perf` headless Chrome trees | Reaped cleanly (`09-2`) | `09-2` |

## 2. Preserved Production Services & Data Anchors

- **`node02`**: `k3as-server.service` (`:6443`, `:80`, `:443`, `:8180`), `k3as-node-agent.service`, `k3as-apiserver-guard.service`, game data anchors (`/data/mu`, `/data2/dhzg`, `/var/lib/kop`, `/data/hdw/kop`) and backups (`/data2/k3as-backups/games`).
- **`node04`**: `k3as-agent.service` (`:8180`), `opencoder-server.service` (`:8091`), `mysql.service` (`127.0.0.1:3306` for `game-maple`), `llama-server.service` (`:8081`), non-game host `nginx` (`:80 -> :7860`, `:8088 -> :8080`), game data anchors (`/data/MapleStory-Server`, `/data/maplestory-wasm`, `/data/xianmeng`) and backups (`/data/k3as-backups/games`).
- **`node03`**: Live ORLM `Llm` Pods (`qwen4-35b-a3b :9001`, `qwen38-27b :9003`) & active training workloads untouched.

## 3. Verification

```bash
bash scripts/verify-host-cleanup.sh node04
ssh node02 'bash -s node02' < scripts/verify-host-cleanup.sh
bash scripts/verify-host-cleanup.sh pods
```
