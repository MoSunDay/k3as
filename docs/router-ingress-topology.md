# k3as Unified OpenRusty Router Ingress Topology (SSOT — TODO 05-4)

This document defines the unified `init-pro` built-in **openrusty** Router entry plane replacing the scattered legacy Nginx/Docker/standalone-openrusty ports on `node02` (`:83`, `:8092`, `:8093`) and `node04` (`:80`, `:8000`, `:8088`, `:8090`, `:8180`, `:8765`).

## 1. Router Listeners

| Node | Service | Listen Address | Plane | Notes |
|------|---------|---------------|-------|-------|
| `node02` (`192.168.31.57`) | `k3as-server.service` | `0.0.0.0:80` | Ingress HTTP/WS | `--ingress-listen 0.0.0.0:80` |
| `node02` (`192.168.31.57`) | `k3as-server.service` | `0.0.0.0:443` | Ingress HTTPS/WSS | `--ingress-tls-listen 0.0.0.0:443` (ALPN `http/1.1` for WSS) |
| `node02` (`192.168.31.57`) | `k3as-server.service` | `0.0.0.0:8180` | Built-in LLM Router | `--llm-router-listen 0.0.0.0:8180` (storage LIST+WATCH + `vllm-kv-scheduler.wasm`) |
| `node04` (`192.168.31.159`) | `k3as-agent.service` | `0.0.0.0:8180` | Edge LLM Router | `--llm-router-listen 0.0.0.0:8180` (HTTP LIST+WATCH, replaces retired `openrusty.service`) |

- **Router TLS CA**: persisted at `node02:/root/k3as-d/server/server/router-tls/ca.crt` (leaf cert covers `192.168.31.57`, `192.168.31.159`, `k3as.local`, and all `*.k3as.local` domains below; custom certs supported by placing `tls.crt` + `tls.key` without `tls.sans`).

## 2. Dual-Entry Routing Matrix (Domain + LAN IP Path Alias)

All routes share the same live `openrusty` Ingress gateway (`0.0.0.0:80` & `0.0.0.0:443`) with hot-reloading and multi-namespace Service isolation:

| Workload | Namespace / Service | Domain Entry (`:80` / `:443`) | LAN IP Path Entry (`192.168.31.57`) | Key Router Policies (`05-3`) | Legacy Port (Transition) | Status |
|----------|---------------------|-------------------------------|-------------------------------------|------------------------------|--------------------------|--------|
| **ORLM LLM Gateway** | `llm-system/llm-router:8180` | `http(s)://llm.k3as.local/` | `http(s)://192.168.31.57/llm/` | `strip-prefix: "true"`, `timeout-ms: "3600000"`, `vllm-kv-scheduler` (`cache_salt`) | `node04:8180` (active via `k3as-agent`), `node02:8180` | **LIVE** (`05-2`, `05-4`) |
| **Code Grapher** | `default/code-grapher:80` | `http(s)://cg.k3as.local/` | `http(s)://192.168.31.57/` & `/cg/` | `strip-prefix: "true"` on `/cg` | `node02:30080` | **LIVE** |
| **Echo Smoke** | `default/echo:80` | `http(s)://echo.k3as.local/` | `http(s)://192.168.31.57/echo/` | `strip-prefix: "true"` on `/echo` | `node02:30000` | **LIVE** |
| **MapleStory Web** | `game-maple/maple-web:8000` (targetPort 8001; legacy `node04:8000` = redirect shim), `maple-ws-proxy:8080`, `maple-assets:8765` | `http(s)://maple.k3as.local/` (+`/ws`, `/assets-ws`) | `https://192.168.31.57/maple/` (+`/ws`, `/assets-ws`; **HTTPS required**: SAB/pthreads need a secure context, plain `http://` loads but cannot run the client) | `strip-prefix`, `COOP: same-origin`, `COEP: require-corp`, `Range` 206, `deny-paths: dotfiles`, WS `3600s` | 4 Docker containers retired (`07-1`/`07-2`) | **LIVE** (`07-1`, `07-2`) |
| **MU Online Web** | `game-mu/mu-web:8083`, `mu-static:18084` | `http(s)://mu.k3as.local/` (+`/api`, `/ws/game`) | `http(s)://192.168.31.57/mu/` (+`/api`, `/ws/game`) | `strip-prefix: /mu`, `*.php -> 404`, `deny-paths(403): /admin0708,/qj/web.config,*.bak,*.sql,dotfiles`, WS `/ws/game` `3600s` | `node02:83` Nginx & `mu-*` systemd retired (`07-3`/`07-4`) | **LIVE** (`07-3`, `07-4`) |
| **大话战国 (dhzg)** | `game-dhzg/dhzg-web:18092`, `dhzg-server:8089` | `http(s)://dhzg.k3as.local/` (+`/ws`, `/healthz`) | `http(s)://192.168.31.57/dhzg/` (+`/ws`, `/healthz`) | `strip-prefix: /dhzg`, `timeout-ms: 300000`, `deny-paths: dotfiles`, HTTPS/WSS `:443`, `Range` 206 (559 MP3 + 314MB PCK), WS `/ws` `3600s` | `node02:8092/:8093` Nginx & `dhzg-server.service` retired (`08-1`/`08-2`); TCP `:8888` headless direct | **LIVE** (`08-1`, `08-2`) |
| **仙盟 (XianMeng)** | `game-xianmeng/xianmeng-server:8082`, `xianforge-studio:18085` | `http(s)://xianmeng.k3as.local/` (+`/ws`, `/admin/*`), `http://studio.xianmeng.k3as.local/` | `http(s)://192.168.31.57/xianmeng/` & `/xianmeng-studio/` | `strip-prefix: /xianmeng`, `deny-paths: dotfiles`, `X-Admin-Token` Secret auth on `/admin/*`, WS `/ws` `3600s` | `node04:/root/42` & `node02` `game-server.service` retired (`08-3`/`08-4`) | **LIVE** (`08-3`, `08-4`) |
| **海盗王 (KOP)** | `game-kop/kop-web:18088`, `kop-server:18087` | `http(s)://kop.k3as.local/` (+`/ws/game`, `/ws/trade`, `/healthz`, `/api/status`) | `http(s)://192.168.31.57/kop/` (+`/ws/game`, `/ws/trade`) | `strip-prefix: /kop`, `deny-paths(403)`: 12+敏感后缀/dotfiles, 安全响应头, `Range` 206 (`garner.map`/`02.mp3`), WS `3600s` + Origin 白名单 | `node02:8086` Nginx & `kop-server.service` retired (`09-1`); TCP `:19733` headless direct | **LIVE** (`09-1`) |

## 3. LAN Client Access Options

1. **Zero-config LAN IP paths** (no client `/etc/hosts` edit required):
   - `http://192.168.31.57/llm/v1/models` (or direct `http://192.168.31.159:8180/v1/models`)
   - `http://192.168.31.57/` or `http://192.168.31.57/cg/`
   - `http(s)://192.168.31.57/<game>/` (once each game migrates in Initiatives `07`–`09`)
2. **Domain access** (optional `/etc/hosts` or LAN DNS wildcard):
   ```text
   192.168.31.57 llm.k3as.local cg.k3as.local echo.k3as.local maple.k3as.local mu.k3as.local dhzg.k3as.local xianmeng.k3as.local kop.k3as.local
   ```
3. **Transition period dual-run**:
   - Hardcoded legacy client ports (`node02:83/:8092/:8093`, `node04:80/:8000/...`) remain untouched until each game's dedicated cutover TODO in Initiatives `07`–`09`, where parallel NodePort / redirect transition is verified before retiring legacy Nginx/Docker units.
   - `node04:8000` (Maple) completed its redirect transition on 2026-12-15: the host-direct `maple-web` Pod runs `maple-legacy-redirect` on `:8000` (302 -> `https://192.168.31.57/maple/...`) and the static server on `:8001`; a static server on `:8000` could never satisfy the client's same-origin `/ws` + `/assets-ws` (runbook §7.5). `node04:80` is the host's unused distro-default `nginx.service` (502), not a game entry. `*.k3as.local` names need a client `/etc/hosts` entry (no LAN DNS wildcard exists).
4. **Strip-prefix contract for LAN aliases** (load-bearing for MU gameplay):
   - The Router stamps `X-Forwarded-Prefix: /<game>` (and rewrites `Host`/URI) whenever a `strip-prefix` annotation fires (`crates/router/src/gate.rs`).
   - Frontends served under an alias MUST use relative asset bases (MU: Vite `base: "./"` + runtime `window.__APP_BASE__`); otherwise the LAN host answers absolute asset URLs from the `code-grapher` catch-all and the SPA ships a blank page.
   - Backends that mint absolute resource URLs MUST mirror `X-Forwarded-Prefix`: MU's dynamic `server.xml` prepends it to `<res>`/`<cfgpath>` (`mu_domain::server::render_server_xml`, hostile values collapse to `/`). Socket endpoints stay `127.0.0.1:<port>` because Ruffle `socketProxy` rewrites them to the same-origin `/ws/game` bridge.
   - Regression gate: `scripts/verify-maple-mu-router-e2e.py` section 3 asserts the SWF resource root (`/mu/qj/configs/90011.swf` 200 `application/x-shockwave-flash`), the root-`/qj` tripwire, the `server.xml` prefix (authenticated), and live `/mu/ws/game` protocol frames.

## 4. Verification

Run the single-command HTTP + HTTPS + WSS topology probe against live `node02`:

```bash
python3 scripts/verify-router-topology.py \
  --router-ip 192.168.31.57 \
  --apiserver http://192.168.31.57:6443 \
  --ca-cert /tmp/k3as-router-ca.crt
```


## 5. Unified 3-Node LLM Gateway & OpenRusty WASM Plugins

Both `node02:8180` (`k3as-server`) and `node04:8180` (`k3as-agent`), plus `https://llm.k3as.local` and `http(s)://192.168.31.57/llm/`, run the embedded OpenRusty LLM gateway (`max_body_bytes = 128 MiB`) with:

- **Dynamic + External 3-Node Peer Merge (`crates/router/src/llm_external.rs`)**:
  - **`node03` (`192.168.31.224`)**: Dynamic `init-pro.io/v1 Llm` CRs (`Qwen3.8-27B-FP8` on `:9003`, `Qwen4-35B-A3B-FP8` on `:9001`, native 4K/1080p multimodal ORLM).
  - **`node04` (`192.168.31.159`)**: External peers from `/etc/k3as/llm-external-peers.json` — `llama-server` (`:8081`, `Qwen3.8-27B-TURBO-Fable` with `mmproj-BF16.gguf` multimodal) and `ollama-embed` (`:11434`, `qwen3:32b`, `qwen3:32b-ctx6k`, `bge-m3:latest`).
  - **`node02` (`192.168.31.57`)**: External peers — vLLM (`:8000`, `Qwen/Qwen3-ASR-1.7B` via `/v1/audio/transcriptions`) and Ollama (`:11434`, `qwen2.5vl:7b`, `qwen3:8b`).
- **4 Embedded WASM Plugins (`crates/router/assets/*.wasm`)**:
  1. `llm-auth` (config `/etc/k3as/llm-auth.conf`, `0600`, SHA-256 digests only, `mode = optional|enforce|off`)
  2. `vllm-kv-scheduler` (multimodal-safe `cache_salt` affinity, `X-OpenRusty-Salt-Status`, `X-OpenRusty-KV-Peer`)
  3. `llm-token-meter` (`/openrusty/llm/usage` JSON + `openrusty_llm_tokens_total`)
  4. `llm-monitor` (`/openrusty/llm/monitor` JSON + `openrusty_llm_{requests,salt_routing,auth,ttft,e2e}*` on `/openrusty/metrics`)
