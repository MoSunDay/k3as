# k3as 5-Game Live Inventory, Port Matrix & Legacy Decommissioning Baseline (SSOT — TODO 06-1)

> Verified live (read-only) on `node02` (`192.168.31.57`), `node04` (`192.168.31.159`), and local workstation (`/home/m/42`) on **2026-12-12**.
> All 5 games will run in `k3as` built-in `clone3` containers (`--container-engine builtin`, `--builtin-rootfs host`) with **all HTTP/WS traffic routed through built-in `openrusty` Router** (`0.0.0.0:80` & `0.0.0.0:443`). Zero credentials or secrets are recorded here.

---

## 1. Cluster Placement & Storage Baseline

| Node | IP | Role & Taint | Disk Free | Assigned Workloads |
|------|----|--------------|-----------|--------------------|
| `node02` | `192.168.31.57` | `k3as-server` (`:6443`, `:80`, `:443`, `:8180`) + `k3as-node-agent` | `/` 56G, `/data` 108G, `/data2` 364G | `game-mu`, `game-dhzg`, `game-kop`, `default/echo` |
| `node04` | `192.168.31.159` | `k3as-agent` (`:8180` Edge LLM Router) + `/root/k3as` | `/` 504G | `game-maple`, `game-xianmeng`, `default/code-grapher`, `opencoder-server` (`:8091`) |
| `node03` | `192.168.31.224` | `k3as-agent` (3×V100, tainted `init-pro.io/workload=llm-inference:NoSchedule`) | — | **LLM ONLY** (`llm-system/qwen4-35b-a3b`, `llm-system/qwen38-27b`) — **no games scheduled** |

---

## 2. Authoritative 5-Game Live Inventory

### 2.1 `game-maple` — 冒险岛 (MapleStory v83 + WASM)
- **Current host / runtime**: `node04` Docker (4 containers) + host `mysql.service` (`127.0.0.1:3306`) + host `nginx.service` (`:80`, `:8088` default placeholder).
- **Live containers & commands**:
  - `ms-game-server` (`eclipse-temurin:21-jre`, `Network=host`): `java -Xmx2048m -Dwzpath=wz/ ... net.server.Server`, bind `/data/MapleStory-Server -> /srv` (`210M`), listens TCP `:8484` (login) + `:7575` (channel, expandable `:7575..7975`).
  - `maplestory-wasm-html-server-1`: `web-server --port 8000 --directory .`, bind `/data/maplestory-wasm -> /app` (`32G`), publishes `:8000`.
  - `maplestory-wasm-ws-proxy-1`: `ws-proxy --ws-port 8080`, publishes `:8090->8080`.
  - `maplestory-wasm-assets-server-1`: `assets-server --port 8765 --directory .`, bind `/data/maplestory-wasm -> /app` (`32G`), publishes `:8765`.
- **Database**: Host MySQL 8 (`127.0.0.1:3306`, `/var/lib/mysql` `94M`). Read-only logical dump (`mysqldump --single-transaction`) before migration; migrate to dedicated `clone3` MySQL or sidecar/external Endpoint with env-injected credentials (Secret, never in manifest).
- **Target k3as placement**: Namespace `game-maple` on **`node04`** (colocated with `32G` `/data/maplestory-wasm` read-only hostPath & `210M` `/data/MapleStory-Server`).
- **Router & preserved ports**:
  - HTTP/WS via Router: `maple.k3as.local` & `192.168.31.57/maple/` (`strip-prefix: "true"`, `COOP: same-origin`, `COEP: require-corp`, `Range` 206, `ws-idle-timeout: 3600s`; subpaths `/ws` -> ws-proxy `:8080`, `/assets` -> assets-server `:8765`, `/` -> html-server `:8000`).
  - Preserved native TCP game ports on `node04`: `:8484`, `:7575` (and channel range `:7575..7580`).
- **Legacy artifacts to retire (after verification)**: 4 Docker containers (`ms-game-server`, `maplestory-wasm-*`), `node04` unused `nginx.service` (`:80`, `:8088`), already-disabled `beidou.service`, `node02` disabled `maplestory.service` / `journey-*.service`; archive-only `/root/HeavenMS` (`8.4G`) & `/root/Cosmic` (`364M`) untouched unless explicitly pruned.

### 2.2 `game-mu` — 奇迹 MU (Java 8 + MySQL 5.5 + Pure-Rust Web/WS)
- **Current host / runtime**: `node02` — 6 active systemd units + Nginx site `/etc/nginx/sites-enabled/mu` (`:83`):
  1. `mu-mysql.service`: `/data/mu/mysql55/bin/mysqld --defaults-file=/data/mu/mysql55/my.cnf` (`127.0.0.1:3308`).
  2. `mu-secure.service`: Java 8 (`-Xmx512M -jar secure.jar`), `/data/mu/server/muserver/843`, TCP `:843`.
  3. `mu-login.service`: Java 8 (`-Xmx1024M -jar login.jar`), `/data/mu/server/muserver/mulogin_7517`, TCP `:7517`, `:9001`.
  4. `mu-game.service`: Java 8 (`-Xmx2048M -jar muserver_01.jar`), `/data/mu/server/muserver/s1`, TCP `:4088`, `:4089`, `:7417`.
  5. `mu-web.service`: Rust `/opt/mu-web-server/mu-web-server` (`11M`, `User=www-data`), HTTP/WS `127.0.0.1:8083` + `0.0.0.0:9999`.
  6. `mu-loopback-ports.service`: `iptables`/`ip6tables` INPUT DROP on `enp5s0` for `843,4088,4089,7417,7517,9001` (keeps game backend ports strictly loopback-internal).
- **Assets & DB**: `/data/mu` (`8.9G` total, incl. `/data/mu/web-dist`, `/data/mu/web-assets`, `/data/mu/mysql55`, `/data/mu/server/muserver`).
- **Nginx `:83` security & route parity**:
  - Proxies `/api/`, `/ws/game`, `/internal/mu_auth`, `/qj/gl_web/server.xml`, `/play3d/server.xml`, `/game_login.php`, `/server_list.php`, `/dlq` -> `127.0.0.1:8083`.
  - Serves static `/data/mu/web-dist` (`/`, `/assets/`, `/art/`) and `/data/mu/web-assets` (`/qj/`, `/ruffle-fork3d-v2/`, `/home/upload/`).
  - **Security blocks** (mapped to `router.init-pro.io/deny-paths`): `*.bak,*.old,*.orig,*.save,*.swp,*.swo,*.tmp,*.sql,*.php,/admin0708,/qj/web.config,/internal/metrics,/qj/gl/server.xml,/qj/gl_auto/server.xml,/qj/gl_oracle/server.xml,dotfiles` (note: `/game_login.php` & `/server_list.php` handled by exact-path Ingress rules before wildcard deny or served via `/api/*` rewrite).
- **Target k3as placement**: Namespace `game-mu` on **`node02`** (colocated with `8.9G` `/data/mu`).
- **Router & preserved ports**:
  - HTTP/WS via Router: `mu.k3as.local` & `192.168.31.57/mu/` (`strip-prefix: "true"`, `deny-paths`, `ws-idle-timeout: 3600s`).
  - Internal loopback-only backend ports preserved inside `node02` pod/netns: `:3308`, `:843`, `:7517`, `:9001`, `:4088`, `:4089`, `:7417`, `:8083`, `:9999`.
  - Transition legacy port: Nginx `:83` retired only after Router cutover verified.
- **Legacy artifacts to retire**: 6 active `mu-*.service` units + 9 already-disabled `mu-stream-*.service` units + `mu-matrix-nightly.timer` + `/etc/nginx/sites-enabled/mu`.

### 2.3 `game-dhzg` — 大话战国 (Pure-Rust Server + Godot WASM + 559 Audio Assets)
- **Current host / runtime**: `node02` — `dhzg-server.service` (`/usr/local/bin/dhzg-server`, `WorkingDirectory=/root/dhzg -> /data2/dhzg`) + Nginx `/etc/nginx/sites-enabled/dhzg-web.conf` (HTTP `:8092` & HTTPS `:8093 ssl`).
- **Listening ports**: `0.0.0.0:8888` (native TCP) & `0.0.0.0:8889` (WS `/ws` & HTTP `/healthz`).
- **Assets & DB**: `/data2/dhzg` (`18G` total):
  - Live SQLite DB: `/data2/dhzg/dhzg.db` (`180 KB`, active writes — hot-backup via `sqlite3 .backup` before cutover).
  - Static web root: `/data2/dhzg/client/export/web` (`index.html` `no-cache`, Godot WASM) + `/data2/dhzg/client/assets/audio/` (559 audio files requiring `Accept-Ranges: bytes` / HTTP `206`).
- **Target k3as placement**: Namespace `game-dhzg` on **`node02`** (colocated with `18G` `/data2/dhzg`).
- **Router & preserved ports**:
  - HTTP/HTTPS/WSS via Router: `dhzg.k3as.local` & `192.168.31.57/dhzg/` on `:80` & **`:443` TLS/WSS** (`strip-prefix: "true"`, `Range` 206 passthrough, `ws-idle-timeout: 3600s`; `/ws` & `/healthz` -> `dhzg-server:8889`, `/` & `/assets/audio/` -> static asset server container).
  - Preserved native TCP port on `node02`: `:8888`.
- **Legacy artifacts to retire**: `dhzg-server.service` + `/etc/nginx/sites-enabled/dhzg-web.conf` (`:8092`, `:8093`).

### 2.4 `game-xianmeng` — 仙盟斩道 (Pure-Rust Authoritative Server + Turso/SQLite + WASM)
- **Current source / runtime**: Local workstation `/home/m/42` (12-crate Rust workspace, HEAD `6e1fc22`, Turso/SQLite MVCC/WAL):
  - Authoritative server binary (`crates/game-server`): single binary serving HTTP + WebSocket `/ws` + static `web-client/` (`29M`) + procedural `assets/` (`1.8M`) + `/admin/*` on `bind_addr = "0.0.0.0:8080"` (`server.toml`).
  - Database: `/home/m/42/data/xianmeng.sqlite` (and `xianmeng_live.sqlite`, WAL/MVCC mode; `/home/m/42/data` `3.9G`). Online hot backup supported via `./bin/game-server backup`.
  - Legacy remnants (not active): `node04:/root/42` (`133M`, obsolete LÖVE2D prototype) and `node02` disabled `game-server.service`.
- **Target k3as placement**: Namespace `game-xianmeng` on **`node04`** (`504G` free; staged under `/data/xianmeng/{bin,web-client,assets,data,backups,config}`).
- **Router & ports**:
  - Pod listen port: **`18080` or `8082`** (avoids conflict with `node04` local `127.0.0.1:8080` python process!).
  - HTTP/HTTPS/WSS via Router: `xianmeng.k3as.local` & `192.168.31.57/xianmeng/` (`strip-prefix: "true"`, `ws-idle-timeout: 3600s`, `trusted_proxies` configured for `node02` Router IP `192.168.31.57`).
- **Legacy artifacts to retire**: `node02` disabled `game-server.service` (remove unit file in Init 09); `node04:/root/42` archived/deprecated note.

### 2.5 `game-kop` — 海盗王 Online 1.38 (Pure-Rust Server + 3 SQLite DBs + WASM Client)
- **Current host / runtime**: `node02` — `kop-server.service` (`User=kop`, `WorkingDirectory=/var/lib/kop`) + Nginx `/etc/nginx/sites-enabled/kop` (`:8086`):
  - Single binary `/usr/local/bin/kop-server` listening strictly on loopback: `127.0.0.1:18086` (WS `/ws/game`, `/ws/trade`, HTTP `/healthz`, `/api/status`), `127.0.0.1:19733` (Gate TCP), `127.0.0.1:19783` (Group TCP), `127.0.0.1:19713` (Account TCP), `127.0.0.1:19853` (Trade TCP).
  - Static web root via Nginx `:8086`: `/data/hdw/kop/web` (`/`, `/dist/`) + `/var/lib/kop/assets/` (`/assets/`, `1.2G` total `/var/lib/kop`), plus security headers (`nosniff`, `SAMEORIGIN`, `no-referrer`) and dotfile `403` block.
- **Database**: 3 live SQLite DBs under `/var/lib/kop/data/`: `account.db` (`119 KB`), `gamedb.db` (`500 KB`), `trade.db` (`115 KB`, WAL active). Original reference assets at `/data/game/kop` (`1.5G`), build repo at `/data/hdw/kop` (`1.4G`).
- **Target k3as placement**: Namespace `game-kop` on **`node02`** (colocated with `/var/lib/kop` & `/data/hdw/kop/web`).
- **Router & preserved ports**:
  - HTTP/HTTPS/WSS via Router: `kop.k3as.local` & `192.168.31.57/kop/` (`strip-prefix: "true"`, `deny-paths: dotfiles`, `response-headers` security headers, `Range` 206, `ws-idle-timeout: 3600s`; `/ws/game`, `/ws/trade`, `/healthz`, `/api/status` -> `kop-server:18086`, `/` & `/dist/` & `/assets/` -> static server).
  - Preserved native TCP port (optional loopback/NodePort for native desktop client): `:19733`.
- **Legacy artifacts to retire**: `kop-server.service` + `/etc/nginx/sites-enabled/kop` (`:8086`) + orphan headless chrome soak processes (if any remain at cutover).

---

## 3. Global Port & Conflict-Free Matrix

| Port(s) | Host | Current Owner | Target k3as Owner | Conflict Status |
|---------|------|---------------|-------------------|-----------------|
| `:80`, `:443` | `node02` | `k3as-server` (`openrusty` Ingress) | `k3as-server` (unified all 7 domains + IP paths) | **LIVE / CLEAN** |
| `:8180` | `node02`, `node04` | `k3as-server` / `k3as-agent` LLM Router | Same (`openrusty.service` retired in `05-2`) | **LIVE / CLEAN** |
| `:80`, `:8088` | `node04` | Unused `nginx.service` | Retire in Init `09` | No conflict |
| `:8484`, `:7575` | `node04` | Docker `ms-game-server` | `game-maple` `clone3` Pod (`hostNetwork` / direct bind on cutover) | Stop Docker before cutover |
| `:8000`, `:8090`, `:8765` | `node04` | Docker `maplestory-wasm-*` | `game-maple` internal ClusterIP / pod ports -> Router; `:8000` re-bound by the host-direct `maple-web` Pod's `maple-legacy-redirect` container (302 -> Router `/maple/`, static server on `:8001`) | Docker stopped (`07-1`); `:8000` kept as redirect shim until the legacy bookmark is retired |
| `:3306` | `node04` | Host `mysql.service` (`127.0.0.1`) | `game-maple` MySQL (`clone3` or loopback Service) | Cutover controlled in `07-1` |
| `:83`, `:8092`, `:8093`, `:8086` | `node02` | Host `nginx.service` (MU, dhzg, KOP) | Unified `openrusty` Router `:80`/`:443` | Retire per-game -> stop `nginx` in `09-3` |
| `:3308`, `:843`, `:4088`, `:4089`, `:7417`, `:7517`, `:9001`, `:8083`, `:9999` | `node02` | `mu-*.service` (loopback-protected) | `game-mu` `clone3` Pods (loopback/ClusterIP, `:8083` via Router) | Stop `mu-*.service` during cutover `07-3` |
| `:8888`, `:8889` | `node02` | `dhzg-server.service` | `game-dhzg` `clone3` Pod (`:8889` via Router, `:8888` TCP) | Stop `dhzg-server` during cutover `08-1` |
| `:8082` (target) | `node04` | Free (avoids local `127.0.0.1:8080` python) | `game-xianmeng` `clone3` Pod -> Router | **ZERO CONFLICT** |
| `:18086`, `:19713`, `:19733`, `:19783`, `:19853` | `node02` | `kop-server.service` (`127.0.0.1`) | `game-kop` `clone3` Pod (`:18086` via Router) | Stop `kop-server` during cutover `09-1` |

---

## 4. Excluded Items Verification (Confirmed Out-of-Scope & Stopped)

| Item | Original Host | Verified Status (2026-12-12) | Action |
|------|---------------|------------------------------|--------|
| **#5 神武/吊游 (`sw`/`mhxy`)** | `node02` | `ggeserver.service`: `inactive` / `disabled`; `ggeserver-gateway.service`: `inactive` / `disabled` | Excluded per user decision; keep stopped |
| **#7 魔力宝贝 (`mlbb`)** | `node02` | `/etc/nginx/sites-available/mlbb-poc.conf` NOT linked in `sites-enabled/` | Excluded per user decision; keep disabled |

---

## 5. Phased Migration & Legacy Decommissioning Sequence

Every migration batch obeys: **Read-only DB cold/hot snapshot -> Deploy k3as `clone3` workload + Ingress -> Verify HTTP/HTTPS/WSS & gameplay E2E via Router -> Back up legacy unit/config + write `rollback.sh` -> Disable/stop legacy unit**.

1. **Prep (`Init 06`)**: `06-1` Inventory baseline (this doc) -> `06-2` `clone3` game deployment scaffold & zero-hardcoded-Secret contract -> `06-3` Read-only DB backup `CronWorkflow` (SQLite `.backup` / `mysqldump --single-transaction`).
2. **Batch 1 (`Init 07`)**:
   - `07-1` / `07-2`: Migrate `game-maple` (`node04`) -> verify `maple.k3as.local` & `/maple/` (COOP/COEP, WS proxy, assets Range) -> stop 4 Maple Docker containers.
   - `07-3` / `07-4`: Migrate `game-mu` (`node02`) -> verify `mu.k3as.local` & `/mu/` (deny-paths 403, `/ws/game`, `/api/`) -> disable `mu-*.service` & unlink Nginx `mu`.
3. **Batch 2 (`Init 08`)**:
   - `08-1` / `08-2`: Migrate `game-dhzg` (`node02`) -> verify `dhzg.k3as.local` & `/dhzg/` (HTTPS/WSS `:443`, 559 audio `Range` 206) -> disable `dhzg-server.service` & unlink Nginx `dhzg-web.conf`.
   - `08-3` / `08-4`: Package & deploy `game-xianmeng` from `/home/m/42` onto `node04` -> verify `xianmeng.k3as.local` & `/xianmeng/` (WASM + `/ws` + Turso/SQLite persistence).
4. **Batch 3 & Cleanup (`Init 09`)**:
   - `09-1` / `09-2`: Migrate `game-kop` (`node02`) -> verify `kop.k3as.local` & `/kop/` (`/ws/game`, `/ws/trade`, `/assets/` Range, dotfiles 403) -> disable `kop-server.service` & unlink Nginx `kop`.
   - `09-3`: Final legacy cleanup — disable unused `nginx.service` on `node02` & `node04`, remove stale disabled `mu-stream-*`/`maplestory`/`journey-*`/`game-server` units after archiving to `/root/k3as-backups/09-3/`.
