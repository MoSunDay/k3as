# Layer 0 — Foundation

Mirrors `index.md` TODO IDs **T0.1–T0.6**. Edit in lock-step with `index.md`.

This layer establishes the **single-binary contract (Q1)**, the build/bundle
pipeline, shared infrastructure, the supported k3s-compatible CLI surface
(Q59), the planning system itself (T0.5), and the **supported-subset
conformance golden gate (T0.6, Q59)** that every later TODO must keep green.

---

## T0.1 — 单一二进制 multicall crate 骨架

- **目标 / Goal**
  One `init-pro` binary whose behavior is selected by `argv[0]` (multicall),
  mirroring k3s `bin/k3s` dispatch (`link_repos/k3s/cmd/k3s/main.go:166`).

- **核心实现 / Core implementation**
  - Cargo workspace; root crate `init-pro` produces the single binary.
  - Dispatch on `std::env::args().next()` basename → subcommand or alias.
  - Alias set (k3s parity): `kubectl`, `ctr`, `crictl`, `containerd`,
    `server`, `agent`, `etcd`, `kubectl` (also: `init-pro-server`, `init-pro-agent`
    as internal names). Unknown `argv[0]` → print help.
  - `reexec` helper: child processes re-invoke the same binary with a
    forced alias (k3s `stageAndRun`, `link_repos/k3s/cmd/k3s/main.go`).
  - Crate skeleton: `common`, `cli`, `multicall` (dispatch),
    placeholders for later layers.

- **验收手段 / Acceptance**
  - `cargo build` → exactly one binary at `target/release/init-pro`.
  - Script: `for a in init-pro kubectl ctr crictl containerd server agent etcd
    flannel engine init-pro-server init-pro-agent;
    do ln -sf init-pro $a; ./$a --help >/dev/null && echo OK $a; done` — all OK
    (plus `init-pro engine-run --help`: an argv[1] verb, not an alias).
  - Unit test asserting dispatch table is exhaustive over the alias set.

- **状态 / Status** — done
- **证据 / Evidence** — `cargo build --release` -> single `target/release/init-pro`; `scripts/multicall-selftest.sh` all OK; `multicall` unit tests green (alias resolution incl. cross-wire guard, `Action::as_str` round-trip, exhaustive dispatch-table); `init-pro` integration test covers `external_stub` help branch (exit success + banner) and no-help branch (exit `2` + stderr) via real `argv[0]` dispatch.
- **卡点 / Blockers** — none
- **依赖 / Depends on** — —

---

## T0.2 — 构建与 bundling pipeline

- **目标 / Goal**
  Embed foreign subprocess binaries (containerd, runc, CNI multicall) into
  the single `init-pro` binary and stage them to a data dir at runtime —
  k3s `//go:embed` + `extract()` equivalent
  (`link_repos/k3s/pkg/data/data.go`, `cmd/k3s/main.go:259-375`). **Scope
  note (Q6):** etcd is *not* bundled here — in k3s it is an in-process Go
  library (`pkg/executor/embed/etcd/`); init-pro's etcd embed/FFI is T2.1.

- **核心实现 / Core implementation**
  - **Acquire (`build.rs`):** download pinned upstream artifacts with
    recorded SHA-256 into a gitignored `vendor/bin/` (containerd, runc, CNI
    multicall — Apache-2.0 per Q7). Versions pinned in a checked-in
    manifest (e.g. `vendor/versions.toml`); each download verified by
    `sha256sum -c` (k3s `scripts/download:30` parity).
    `INIT_PRO_OFFLINE=1` forbids all network and requires a pre-populated
    `vendor/bin/` (the CI/air-gap fallback, cf. risk R-vendor-network).
  - **Manifest + license gate (Q7):** emit `.sha256sums` and `.links`
    manifests (ported from `pkg/dataverify/dataverify.go`); collect each
    component's upstream `LICENSE`/`NOTICE` into `LICENSES/`, generate a
    SPDX-2.3 SBOM, and run the license allow-list gate
    (Apache-2.0/BSD/MIT/ISC) — any non-cleared artifact fails the build.
    GPL `k3s-root` utilities are **excluded** in v1.
  - **Embed:** per-file zstd compression (Q6; target level 19) → generated
    `assets.rs` via `include_bytes!` (Rust `go:embed` equivalent). One
    content-addressed blob per file, keyed by SHA-256.
  - **Stage (runtime, `stage()`):** mirror k3s `extract()`
    (`cmd/k3s/main.go:259-375`): flock `<data-dir>/data/.lock` → write
    blobs to `<data-dir>/data/<HASH>/`-tmp → `dataverify` (recompute
    `.sha256sums` + `.links`) → atomic rename → symlink
    `data/current -> <HASH>` (+ `data/previous` rollback). Writes
    `<data-dir>/bin/` and `<data-dir>/bin/aux/`; clones CNI-plugin
    symlinks into a stable `<data-dir>/data/cni/` (never overwriting user
    plugins — k3s `main.go:357-364` parity).
  - **PATH (k3s `cmd/k3s/main.go:218-237` parity):** CNI dir first;
    default = host PATH then `bin/aux`; `--prefer-bundled-bin` flips
    `bin/aux` ahead of host PATH. Child processes reexec the same binary
    (T0.1 `reexec`).
  - **Dry-run contract:** `init-pro stage --dry-run` prints one line per
    artifact (path, size, SHA-256, compression) + the SBOM reference;
    performs no writes.

- **验收手段 / Acceptance**
  - `cargo build --release` produces one `init-pro` binary embedding all
    artifacts; build emits `LICENSES/` + SPDX SBOM and the license gate is
    green.
  - `INIT_PRO_OFFLINE=1 cargo build` succeeds against a pre-populated
    `vendor/bin/` with no network.
  - `init-pro stage --dry-run` lists every embedded artifact + SHA-256
    (matches `.sha256sums`).
  - **`scripts/stage-fresh-dir-test.sh`** (specified here, implemented in
    act mode): copy the binary into an empty dir, run `init-pro stage`
    against a fresh `<data-dir>`, then assert the staged `<data-dir>/bin/`
    tree matches `.sha256sums` and `.links` byte-for-byte (recompute +
    compare), `data/current` points at the new `<HASH>`, and child `PATH`
    includes the CNI dir first. Re-running is idempotent (fast path:
    `bin/init-pro` exists -> no rewrite).

- **状态 / Status** — done
- **证据 / Evidence** — `vendor` crate (acquire/manifest/digest/embed/dataverify/sbom), `crates/init-pro/build.rs` (acquire + embed + SBOM driver), `crates/cli/src/stage.rs` (runtime stage()), `vendor/versions.toml` (containerd 1.7.20 / runc 1.1.13 / CNI 1.5.1, all Apache-2.0); `scripts/stage-fresh-dir-test.sh` (8/8 assertions green). MSRV bumped 1.80→1.89 (std File::lock).
- **卡点 / Blockers** — none (Q6 resolves packaging topology; Q7 resolves
    licensing/SBOM/size; deferred items are intentional: etcd FFI = T2.1,
    `k3s-root` GPL host utilities = later point-release, hard size-cap
    value = set when the real v1 bundle is first measured).
- **依赖 / Depends on** — T0.1

---


---

## T0.2b — link_repos 钉定物化 (pin-clone bootstrap)

- **目标 / Goal**
  A zero-cache cold clone of this repo must build: `link_repos/` is
  gitignored by design (read-only path deps), so the pinned repos
  (openrusty, rdb, flannel-rust, opencoder, nfsserve, arust-workflow —
  6 pins since Q66/S54: the any-home + nested-libsql pair was
  decommissioned) must be materialized reproducibly from a
  checked-in manifest.

- **核心实现 / Core implementation**
  - `link_repos.lock` (repo root): TOML pin manifest — name / https url /
    sha (+ optional path / patch / patch_marker / also_link). Entries
    materialize in listed order (no ordering constraint remains: the
    any-home-precedes-libsql rule died with the Q66 decommission).
  - `scripts/bootstrap-link-repos.sh`: missing target -> full clone +
    `git checkout --detach <sha>`; existing git dir -> verify HEAD==sha
    (auto-re-pin when clean, refuse when dirty); symlink target (local
    dev layout `link_repos/<name> -> /root/<name>`) -> verify-only,
    never modify, dirty refusal escaped via `--force`.
  - nfsserve carries the workspace-NFS AUTH_SYS identity patch (Q37);
    its canonical copy is versioned in THIS repo
    (`scripts/patches/nfsserve-auth-identity.patch`), applied idempotently
    via marker file after checkout — the patch advances with its consumer
    commit-by-commit (historically it rode the any-home pin; that pin died
    with Q66).
  - nfsserve is pinned TOP-LEVEL (default path `link_repos/nfsserve`)
    and referenced TOP-LEVEL by the root `Cargo.toml` (Q66). The lock's
    optional `also_link` machinery survives in bootstrap as a generic,
    currently-UNUSED capability for upstream workspaces that reference a
    pin through their own internal relative path (the only consumer, the
    nested any-home layout, died with Q66).
  - Reachability: MoSunDay pins are origin/main tips except rdb — its
    validated line was rewritten out of upstream main, so it is published
    as branch `pin/init-pro` on MoSunDay/rdb. All pins https (public);
    no CI credentials needed.
  - CI (`ci.yml`): both jobs run bootstrap right after checkout; the
    Dockerfile builder stage COPYs lock+script and RUNs bootstrap before
    `COPY crates/` (layer-cache friendly).

- **验收手段 / Acceptance**
  - Cold clone -> `scripts/bootstrap-link-repos.sh` ->
    `cargo build/test/clippy --workspace --locked` green, no manual
    snapshots; idempotent re-run verifies only; `docker build` (EMBED=0)
    + container smoke green.

- **状态 / Status** — done
- **证据 / Evidence** — cold-clone build/test/clippy green at the pinned
  SHAs (see CHANGELOG Sprint 31); docker build + multicall container
  smoke green; `--force` verified against the live symlink dev layout
  (HEAD==pin for all 7, WIP trees untouched).
- **卡点 / Blockers** — none (openrusty live-tree TLS WIP is post-release
  forward adaptation: bump pin + `gateway_config.rs` upstream `tls: None`,
  see Q38/P2-1).
- **依赖 / Depends on** — T0.2


## T0.3 — 公共基础设施 crate (log/config/signal)

- **目标 / Goal**
  A `infra` crate providing logging, structured config, signal
  handling, and shutdown coordination shared by all layers.

- **核心实现 / Core implementation**
  - `tracing` + `tracing-subscriber` with k3s-style log levels/debug flag
    (`--debug` parity, `link_repos/k3s/cmd/k3s/main.go:114`).
  - Config: layered (CLI flag → env → config file → defaults); `--data-dir`
    aware (k3s `-d/--data-dir`, main.go:129).
  - Async runtime: `tokio`; graceful shutdown via `CancellationToken` on
    SIGTERM/SIGINT; reexec-safe.
  - Feature flags per layer (cargo features) so the spike build (M1) can
    exclude heavy layers.

- **验收手段 / Acceptance**
  - Unit tests for config precedence + data-dir resolution.
  - Integration test: send SIGTERM, assert all spawned tasks drain within
    a deadline.

- **状态 / Status** — done
- **证据 / Evidence** — `infra` crate: `config` (5 precedence tests), `signal` (`Shutdown` + `install`), `logging` (`tracing` + `--debug`; 4 idempotency/env tests asserting no-panic across debug true/false + `RUST_LOG` set/unset); `scripts/graceful-shutdown-test.sh` asserts server drains on SIGTERM within a deadline.
- **卡点 / Blockers** — none
- **As-built (长稳清扫 2026-11-26, B12)** — `signal.rs` `SignalAction::
  {Trigger,ForceExit}` + `action_for(count)`: drain 进行中收到第二次
  SIGTERM/SIGINT 不再被吞, 直接 `exit(130)` (长稳 drain 卡死时的运维逃生
  口); 首次信号行为不变。
- **依赖 / Depends on** — T0.1

---

## T0.4 — CLI: multicall + k3s 兼容 flag

- **目标 / Goal**
  A k3s-compatible CLI surface (Q2): `init-pro server`/`agent` accept the
  full k3s flag vocabulary. The Phase-1 subset is wired; the rest is
  accepted with a deduped WARN; only contradictions are fatal (decision
  **Q9**; matrix in `plan/00-foundation-flag-matrix.md`).

- **核心实现 / Core implementation**
  - **Pre-clap config pre-scan (Q8):** port k3s `pkg/configfilearg`
    (`parser.go`, `defaultparser.go`) to a layer that runs before clap
    parse. Resolution: env `INIT_PRO_CONFIG_FILE` -> `--config`/`-c` ->
    default `<data-dir>/config.yaml`; config values injected after the
    command word so CLI wins; slice flags append; `key+` = append-to-slice;
    per-command invalid-flag stripping applied to `server` (agent left
    pass-through, k3s parity); `--help/-h/--version/-v` short-circuit.
    `.d/` dropins and http-config sources **deferred** (documented, not
    Phase-1).
  - **clap-derive flag groups:** `ServerCmd` and `AgentCmd` define the
    full server/agent flag set from the matrix; each flag is tagged
    `accept-wired` (honored), `accept-no-op-warn` (logged once per
    process, deduped), or subject to a `fatal` conflict rule. Env-var
    parity uses `INIT_PRO_*` (matrix "Env-var parity" section).
  - **`--disable` validation (`DisableItems`,
    `pkg/cli/cmds/stage.go:9`):** accept only `coredns, servicelb,
    traefik, local-storage, metrics-server, runtimes`; unknown token ->
    fatal *"unknown disable item `<x>`"*. v1 validates the set and records
    the selection (manifest controllers = T6.x).
  - **Conflict rules (ported verbatim from
    `pkg/cli/server/server.go:245-265`):** `--cluster-reset-restore-path`
    requires `--cluster-reset`; `--disable-apiserver` conflicts
    `--datastore-endpoint`; `--disable-etcd` conflicts
    `--datastore-endpoint`; `--disable-etcd` requires `--server`; agent
    requires `--token` (without cert) and `--server`. See matrix Table B.
  - **Multicall (T0.1):** external aliases (`kubectl`/`ctr`/`crictl`/
    `containerd`) bypass the flag groups and reexec the bundled binary.

- **验收手段 / Acceptance**
  - **`scripts/cli-flag-parity-test.sh`** (specified here, implemented in
    act mode): asserts (1) every flag in the matrix is accepted without
    "unknown flag" error given a type-correct value; (2) each accept-wired
    flag is honored (e.g. `--data-dir` changes the resolved dir,
    `--disable coredns` is recorded); (3) each fatal rule exits non-zero
    with the k3s-parity message; (4) accept-no-op-warn flags emit the
    deduped WARN and exit zero; (5) unknown `K3S_*` env vars are ignored.
  - Snapshot baseline: `init-pro server --help` and `init-pro agent --help`
    output diffed against a frozen file (cosmetic deltas whitelisted); the
    matrix is the authoritative behavior spec.

- **状态 / Status** — done
- **证据 / Evidence** — `cli` clap-derive `ServerCmd`/`AgentCmd`
    (A2) wire the Phase-1 flag subset; `strip_noop()` + deduped `warn_noops()`
    (A3) accept the rest with WARN; `validate_server`/`validate_agent`
    (A4) enforce 7 fatal conflict rules; `scripts/cli-flag-parity-test.sh`
    (A5) exercises all five matrix assertions + frozen `tests/snapshots/`
    `server`/`agent --help` gate the wired-flag surface. 17 accept-wired
    flags, ~108 accept-no-op-warn, 7 fatal rules — all green.
- **卡点 / Blockers** — none (Q8 resolves config pre-scan scope; Q9 +
    `plan/00-foundation-flag-matrix.md` resolve the flag posture; `.d/`
    dropins & http-config are an intentional documented deferral).
- **依赖 / Depends on** — T0.1, T0.3

---

## T0.5 — 规划体系与文档中枢

- **目标 / Goal**
  The planning artifact set (`plans/init-pro/**`) that governs the
  rewrite — this very file set.

- **核心实现 / Core implementation**
  - `README.md` (goal/decisions/milestones), `index.md` (SSOT, 33 TODOs,
    status table, DAG), `decisions.md` (Q1–Q5 ADRs),
    `template/TODO.md` (7-field schema), `plan/00..07-*.md` (per-layer).
  - Convention: status changes MUST update `index.md` + the TODO's
    `证据`; TODO IDs identical across files.

- **验收手段 / Acceptance**
  - Lint script: every TODO ID in `index.md` appears exactly once in some
    `plan/*.md` and vice-versa; every TODO has all 7 fields.
  - DAG in `index.md` is acyclic (checked by script).

- **状态 / Status** — done
- **证据 / Evidence** — `plans/init-pro/**`
- **卡点 / Blockers** — none
- **依赖 / Depends on** — —

---

## T0.6 — 协议兼容性测试基线 (supported-subset golden conformance)

- **目标 / Goal**
  An immutable **golden set** of conformance + e2e cases for the supported
  k3s/k8s subset (Q59) that becomes the merge gate for every later TODO.
  This gate does not claim 100%/full upstream Kubernetes conformance.

- **核心实现 / Core implementation**
  - Vendor a curated subset of upstream `kubernetes/e2e` + k3s acceptance
    tests covering only declared-supported behavior as fixtures/scenarios
    (not the whole suite).
  - Driver harness boots `init-pro server` (+agent), runs real `kubectl`/
    `helm`/`kube-rs` clients, asserts wire-level results.
  - Categories: API round-trip, watch, etcd storage, scheduling, CRI,
    networking, Ingress/Router. Each later TODO tags the golden cases it
    must keep green.
  - Runs in CI on every change; flaky cases are quarantined, not deleted.

- **验收手段 / Acceptance**
  - Empty-cluster golden suite passes against a stub `init-pro` today (the
    harness itself is the deliverable); suite grows as layers land.
  - CI job `golden` is a required check.

- **Forward Phase 3 golden addendum (Q59-Q62; not as-built):** at implementation,
  append versioned `phase3-v1` cases; never renumber or rewrite historical IDs.
  Add: strict host-direct triple positives and missing/wrong/nonliteral-`/` negatives;
  no containerd fallback; omitted/defaulted and valid Always/IfNotPresent/Never
  policies all yielding zero workload/pause image actions on create/restart/reconcile,
  plus invalid explicit policy rejection; compatible GPU publication/accounting/
  exclusivity/restart/release positives and incompatible-backend, insufficient-resource,
  invalid-resource and stale-nonzero-publication negatives; Recreate runtime/GPU
  completion ordering plus stalled teardown/release; invalid Deployment strategy
  rejection; inference NodePort reachability and empty endpoints. Use real kubectl/
  kube-rs for API/client assertions and privileged/runtime traces where needed.
  Existing G70/G71/ST1-ST6 remain generic data-plane evidence; T7.6 must separately
  prove inference Pod Service/Endpoints lifecycle rather than duplicate proxy tests.

- **状态 / Status** — done
- **证据 / Evidence** — `golden/` (4 byte-stable discovery fixtures: GET `/api`, `/apis`, `/api/v1`, `/apis/init-pro.io/v1`) + `golden/README.md` (documents the 6 cases and the `@@PORT@@` normalization of the only volatile field, `APIVersions.serverAddress`); `scripts/golden-conformance.sh` boots a real `init-pro server` on a free loopback port and diffs live responses against the fixtures — **6/6 green** (G01–G04 byte-exact body matches, G05/G06 assert 404 for unknown group/version and not-yet-existing collection endpoints). The empty-cluster baseline is delivered: *the harness itself is the deliverable*; cases are appended as CRUD/watch/storage/scheduling layers land. `.github/workflows/ci.yml` runs it on every change as a required `golden` check (DoD #3).
  As of Sprint 29 the set is **73 checks across 12 suite files** (G01-G82; post-review
  hardening 72 → 73: G46 ControllerRevision direct CRUD; agent-backed
  cases SKIP without the vendor bundle/cc per Q25): storage G06-G15, controllers G16-G21,
  scheduler G22-G23, node layer G24-G26 + logs/exec G30, argoproj G27-G29, networking
  discovery G31, plus the Sprint-29 resource-surface round — G32-G46 full-kind CRUD/CAS/
  watch/SSA sweep (incl. the first cluster-scoped wire path, ingressclasses), G50-G55
  negative/locked-semantics surface, G60-G66 real-workload behavior (STS/DS/CronWorkflow
  on real containerd), G70-G72 served-router-plane pinning, G80-G82 live namespace-cascade
  proof.
- **卡点 / Blockers** — Licensing/attribution of upstream e2e fixtures;
    pick the smallest meaningful subset first. **S37c 实机跟进 (候选工单)**:
    F11 — golden 与 live 簇同宿主机双向污染 (live `cni0`/`:10250` 令
    沙箱全败; golden teardown 留下的 `cni0` 10.42.0.1 反令 live Pod
    Pending)。teardown 应增补 `cni0`/`flannel.1` 归属感知清理; 操作规约
    已记 F11 (跑前停 agent + 删 bridge, 跑后复删再启动)。
    2026-11-16 复核: 停后未沉降首跑 69/4 假阴性, 沉降 1–2 min 后同树同二进制 73/0 — 规约补「停后等沉降」一条 (F11)。
- **As-built (长稳清扫 2026-11-26, P-E)** — golden 清单进入机器登记册: 15 个
  shard / 100 个 case id (G01–G113) (当时口径; 计数订正见下方 review-closeout 条) 以
  `runner = "golden"` 逐条登记在
  `e2e/cases.d/*.toml`; `scripts/e2e-coverage.sh` (all-gates 门禁 9) 校验
  登记册 ↔ `all-gates.sh` BATTERY ↔ index.md done-TODO 覆盖 ↔ 门禁日志里
  实际出现的 case id (`--logs`); `golden/README.md` 清单行按事实重写。
- **As-built (review-closeout 2026-12-01b; 仅计数口径订正 + 证据, golden 清单 /
  harness 不变, 无状态变化)** — 上条「100 个 case id (G01–G113)」为当时口径, 以
  `e2e/cases.d/*.toml` 为 SSOT 复核: golden G id = **84** 个 shard case id (15 个
  shard; 编号有空洞, 退役 id 不复用) + 5 个 harness gate (G01–G05, 登记在
  `golden-conformance` 门禁套件) = **89 个 distinct G id**; 完整跑一遍打印 **97 条 OK
  断言行 / 0 FAIL** (g24 registry pull best-effort SKIP 时; 实跑通过时 **98**, 同一 G24 id 而非新
  case, id 数仍 89; 2026-12-01c review-fix r2 订正口径; 多腿 case 如 G25/G26/G30 每腿一条 verdict,
  断言行 ≠ id 数)。
  登记册全体 = **46 suites / 319 cases** (11 个 cases.d 文件; battery 22 ==
  runner=battery); registry-wide **96 个 G 前缀 id** 仅在计入 `agent-exec-e2e` 的 7 个
  单位数 `G1`–`G7` 时成立 (独立命名空间, 非 golden case, 不得混算)。G60–G63 登记在
  `golden:workloads`, G64–G66 登记在 `golden:cronworkflows` (workloads.sh 的 400 行
  溢出 shard, 与之共用同一 server+agent 对、随其 SKIP, 该 SKIP 行点名 G60–G66)。
  证据 (本卡对本轮 all-gates 的唯一一次引用): review-closeout all-gates r1
  (`/tmp/all-gates-review-closeout-r1.log`, 2026-12-01 06:55:35 → 07:19:58 +08, rc=0,
  `RESULT: PASS`, gates=11 rows=33 fails=0 skips=0): 门禁 7 golden-conformance
  **97 passed / 0 failed** (唯一 best-effort `SKIP g24 sandbox smoke`), 门禁 9
  e2e-coverage PASS (`46 suites from 11 files`; 46 suites / 319 cases / layers L0-L9,
  done TODOs covered=35 weak=2 exempt=6, checks failed=0; 35 套件日志核对, 0 skipped
  suite —— 第 9 道 `--logs` 只核对 battery / golden 行: 15 个 golden shard 对同一份门禁 7 日志并集
  核对 + 22 battery 各对自己的 `e2e-<script>.sh.log` − 2, gate / ci / manual / tool 行 (含 G01–G05)
  不核对, `cases = []` 不计入 (2026-12-01c review-fix r2 订正口径)); workspace **2198/0/0**,
  clippy -D warnings PASS, battery 22/22, parity 32/0;
  源码指纹前后 `c2087720…e7fa7` 一致 (仅描述测试窗口内被测代码); 宿主监控 49 窗口
  `external_heavy_io=none`。**定性**: 正确性 + 该窗口清洁证据; 11-30 的 1984 测试
  all-gates 与 2026-12-01 清洁 r4 10800 s soak PASS 均为本轮修改前代码面的历史证据;
  该 r1 代码面 (同一二进制; 自 2026-12-01c review-fix r2 起为旧代码面历史, r2 all-gates PENDING)
  的清洁 10800 s soak 见下条 **PASS 7/7**; 代码未提交。全文: index.md 2026-12-01b 条目 /
  phase-4-closure §19。
- **As-built (2026-12-01, review-closeout r1 代码面清洁 10800 s 常速 soak PASS 7/7; 自
  2026-12-01c review-fix r2 起为**旧代码面历史证据** —— r2 代码面的清洁 soak PENDING, 本条不
  宣称任何 r2 PASS; 全文只在本条, 其他卡仅指针 + 关键结果; 仅证据, 无代码/脚本改动, 无状态
  变化)** — 被测 = 上条 all-gates r1 的同一未提交工作树 (T0.6 口径: 关闭**该 r1 代码面**的清洁
  SK3/RSS 验收阻塞, 不翻 TODO 状态; r2 实现与证据状态见 index.md 2026-12-01c 条目)。配置:
  `scripts/soak-e2e.sh` (`script=da0da2a` = HEAD 未改, 脚本 sha256 `41e14bdd…76f9`),
  `SOAK_SECONDS=10800 SOAK_ITER_SLEEP=1 SOAK_WATCH=1` (pacing 1 s), 默认
  allocator (`allocator=default`, `MALLOC_ARENA_MAX=unset`), `SOAK_RSS_BOUND_MB=160`, 30 s
  采样, 完整 net/mount/PID ns + 双信号复位 (`unshare --net --mount --pid --fork
  --mount-proc`, lo + dummy0), 非宿主网络; 日志
  `/tmp/soak-review-closeout-clean-10800-r1.log` (rc 文件 `…r1.rc` = 0), 2026-12-01
  07:56:46 → 10:56:46 (+08:00), rc=0, **`PASS soak-e2e (7 checks, 10800s)`**。
  **溯源 (二进制)**: 独立二进制 `/tmp/init-pro-soak-review-closeout-clean-10800-r1` sha256
  `ec9cd211e7b1c18b903cf3890e71c40f12dc07ba5362ea6808b355875efacfac` ==
  `target/debug/init-pro`, 跑前/跑后两对均相等; 该 sha 正是上条 all-gates r1 门禁 2
  `cargo build` 的**跑后**二进制 (`…r1.binary-after.sha256`; 跑前 `3f2aea2f…` 为更早构建)
  —— soak 跑的就是 all-gates r1 测过的同一二进制。**溯源 (源码指纹, 两个指纹不得混用)**:
  soak 冻结指纹 `1351559784cfbb9ba42b2d63d75f645c704d41b6565e9ef19ac4f7decef0d9ae`
  跑前 = 跑后; 它与 all-gates r1 的 `c2087720…e7fa7` 不同 —— 两者同为全树内容指纹
  (`git ls-files` 含 plans/CHANGELOG docs), 差异只来自 all-gates 结束 (07:20:13) 与 soak
  启动 (07:56:39) 之间的 **docs 锁步登记** (post-docs-lockstep; 两次 git-status 对比,
  新增修改仅 `features/kubelet.md` / `plan/00-foundation.md` / `plan/04-node.md` 等 docs,
  非 Rust 代码改动)。`c2087720…` 只描述 all-gates 测试窗口, `13515597…` 只描述 soak 窗口
  冻结的树; 本条登记本身 (纯 docs) 又会使树离开 `13515597…`, 不影响上述证据。
  **观测 (7/7)**: SK1 boot rdb:// + registry /v2/ + servicepipelines CRD; **SK2 8516 轮
  (界 5400) ERRS=0, 568 次 bump → 10 个 Build children, 无同 tag 多 child, last = observed =
  b8506** (与 r4 的 574 → 10 同一 newest-N 有界形态); **SK3 RSS 49M 首 / 136M 峰 / 115M 末
  (359 样本, 界 首+160 = 209M, 峰值在界内)**; SK4 fds 26 → 28 (界 +32); SK5 threads
  52 → 52 (界 +16); SK6 SIGTERM → exit 0 in 0 s (界 20 s); SK7 重启后 soak-keeper 保留 +
  registry newest-10 标签 (`b8371 … b8506`) + keep-tag `b1`, `observedTag=b8506` == last bump。
  **清洁性**: 独立宿主监控 359 窗口全部 `external_heavy_io=none` (0 seen), 无污染/ABORT;
  server 日志 2 次优雅 drain (SK6 + SK7 重启), 0 ERROR / 0 WARN; 跑后宿主 cni0 / 默认路由
  不变, iptables 仅 iptables-save 时间戳差异, 无残留进程/挂载。**定性**: 关闭**该 r1 代码面** (自
  2026-12-01c review-fix r2 起为旧代码面历史; r2 清洁 soak PENDING) 的清洁 10800 s SK3/RSS
  验收阻塞 —— 仅为验收证据, **不是** heap 根因修复或对未来代码面的
  保证 (慢增长机制仍未做 heap profile: 峰 136M vs 首 49M); **不构成**真硬件 / 多节点 /
  canary 翻回动态证据 (单节点 dummy0, soak 不翻 tag 回旧值)。历史 `/tmp/soak10800.log` 6/7、
  11-28 r1/r2 中止、r3 污染 FAIL, 以及 11-30→12-01 r4 (旧代码面: 指纹 `1d07225b…`, 二进制
  `48cbc523…`; 其 PASS 只对该旧代码面成立) 记录原样保留。指针: 01 卡 T1.2 / 03 卡 T3.1 /
  04 卡 T4.2 / 07 卡 T7.7 / 08 卡 T8.3+T8.5 的 review-closeout 2026-12-01b 条。

- **依赖 / Depends on** — T0.1
