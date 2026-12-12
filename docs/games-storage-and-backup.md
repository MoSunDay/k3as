# k3as Game Persistent Storage Anchors, `anyhome` Evaluation & Daily Backup CronWorkflow (SSOT — TODO 06-3)

## 1. Persistent Storage Anchors (Node-Pinned)

| Game | Target Node | Read-Only Asset Anchor (`:ro`) | Read-Write State/DB Anchor (`:rw`) | Backup Root (`:rw`, 14d retention) |
|------|-------------|--------------------------------|------------------------------------|------------------------------------|
| `game-maple` | `node04` | `/data/maplestory-wasm` (`32G`), `/data/MapleStory-Server/wz` | MySQL `maplestory` (`/var/lib/mysql`), `/data/MapleStory-Server/logs` | `/data/k3as-backups/games` |
| `game-mu` | `node02` | `/data/mu/web-dist`, `/data/mu/web-assets`, `/data/mu/server` | MySQL 5.5 (`/data/mu/mysql55-data` `:3308`), `/data/mu/web-assets/uploads` | `/data2/k3as-backups/games` |
| `game-dhzg` | `node02` | `/data2/dhzg/client/export/web`, `/data2/dhzg/client/assets/audio` (`559` tracks) | `/data2/dhzg/dhzg.db` (SQLite) | `/data2/k3as-backups/games` |
| `game-xianmeng` | `node04` | `/data/xianmeng/{bin,web-client,assets}` | `/data/xianmeng/data/xianmeng.sqlite` (Turso/SQLite WAL/MVCC) | `/data/k3as-backups/games` |
| `game-kop` | `node02` | `/data/hdw/kop/web`, `/var/lib/kop/assets`, `/var/lib/kop/resource` | `/var/lib/kop/data/{account,gamedb,trade}.db` (SQLite WAL) | `/data2/k3as-backups/games` |

## 2. `anyhome` NFS Evaluation for Large Static Game Assets

- **Evaluated workloads**: `32G` MapleStory WASM/WZ (`node04`), `18G` dhzg audio + Godot WASM (`node02`), `8.9G` MU assets (`node02`), `1.2G` KOP assets (`node02`).
- **Decision**: Use **node-pinned `:ro` `init-pro.io/host-mounts`** (enforced read-only via `nsrun mount_setattr`) rather than serving multi-GB game assets over `anyhome` NFSv3 (`192.168.31.57:11111`):
  1. Eliminates cross-node LAN saturation and NFSv3 metadata/seek jitter on HTTP `Range: bytes=` audio streaming (`dhzg`) and WASM chunk loads (`maple`).
  2. Avoids coupling game asset serving to the `anyhome` control-plane NFS process on `node02`.
  3. Reserves `anyhome` NFS for small cross-node Agent/Workflow workspaces (`<= 100 MB`) and optional off-node backup archive mirroring.

## 3. Strictly Read-Only Online Backup Architecture

- **Zero live DB mutation invariant**: Backup jobs NEVER execute `INSERT`/`UPDATE`/`DELETE`/`DROP`/`TRUNCATE` against live databases.
- **SQLite WAL (`dhzg`, `kop`)**: Uses Python `sqlite3.connect("file:<db>?mode=ro", uri=True)` + SQLite Online Backup API (`src.backup(dst, pages=256)`), followed by `PRAGMA integrity_check` on the **backup copy only**, gzip compression, and `.sha256` + `manifest.json`.
- **Turso MVCC (`xianmeng`)**: Uses live `POST /admin/backup` (`VACUUM INTO`, zero lock contention with running MVCC server) or offline `game-server backup`, verifies `.db-log` sidecar is empty, cleans temporary sidecars, compresses to `.sqlite.gz` + `.sha256`. Isolated restore drills verify SQLite B-tree `PRAGMA integrity_check` (normalizing Turso MVCC header bytes `[18:20]` `0xff,0xff` -> `1,1` on a private read-only copy) and native Turso reopen via `game-server backup` on the unmodified restored artifact.
- **MySQL (`maple` on `node04`, `mu` on `node02`)**: Uses `mysqldump --single-transaction --quick --lock-tables=false --routines --triggers` with credentials loaded strictly in-memory from host `0600`/`0640` files (`MYSQL_PWD` child env or `--defaults-extra-file`, never on CLI argv and never logged).
- **Orchestration**: `argoproj.io/v1alpha1` `CronWorkflow` on `k3as`:
  - `manifests/games/backups/cronworkflow-node02-daily.yaml` — `0 3 * * *` (`Asia/Shanghai`) on `node02` (`mu`, `dhzg`, `kop`)
  - `manifests/games/backups/cronworkflow-node04-daily.yaml` — `30 3 * * *` (`Asia/Shanghai`) on `node04` (`maple`, `xianmeng`)
- **Retention**: Automatic pruning of snapshot directories older than **14 days** (`--retain-days 14`).

## 4. Isolated Restore Drill SOP

```bash
# Always restores into an isolated temp directory; NEVER modifies live DBs
python3 scripts/game-restore-drill.py --snapshot-dir /data2/k3as-backups/games/<YYYYMMDD-HHMMSS>
```
