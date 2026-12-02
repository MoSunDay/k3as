# e2e/ — manifest-driven end-to-end suites

## Case registry (`cases.toml` + `cases.d/*.toml`, batch E of the 长稳清扫)

`cases.toml` is the SSOT for the e2e battery layout; the suites live one file
per layer in `cases.d/` (`l0-foundation` ... `l8-delivery`, plus
`xc-longrun`). Current inventory: **46 suites / 321 case ids over layers
L0-L9** -- 22 `battery` rows, 15 `golden` shards (84 case ids), 4 `gate`, 1
`ci`, 1 `manual`, 3 `tool`. (A grep for `G`-prefixed ids over the registry
finds 96: the 84 golden shard ids + the 5 golden harness ids G01-G05 + the
seven single-digit `G1`-`G7` ids of the `agent-exec-e2e` battery suite --
those seven are NOT golden cases; the golden inventory is 89.)
`scripts/e2e-coverage.sh` (all-gates gate 9)
keeps it honest in three directions:

1. **registry <-> runner parity** — every `BATTERY` entry of
   `scripts/all-gates.sh` is a `runner = "battery"` suite and vice versa; every
   `scripts/*-e2e.sh` and `scripts/golden/suites/*.sh` on disk is registered.
2. **registry <-> SSOT coverage** — every `done` TODO in
   `plans/init-pro/index.md` maps to a covering suite (battery/golden/gate) or
   carries a `[coverage_exemptions]` entry with a reason; `ci`/`manual`/
   `unwired` runners only count as *weak* coverage (reported, never fatal).
3. **registry <-> evidence** (`--logs <all-gates log dir>`) — every declared
   case id of a **`battery` or `golden`** row must appear as an OK/SKIP token
   in that suite's gate log, so a renamed or removed case cannot linger in
   the registry. Scope (exactly what the script does): each battery suite is
   checked against its OWN `e2e-<script>.sh.log`; the 15 golden shards are
   **union-checked against the ONE gate-7 `*golden-conformance.log`** (each
   shard's ids are grepped in that same file). The `gate` / `ci` / `manual` /
   `tool` rows are **never log-checked** — including the `golden-conformance`
   gate row, so G01-G05 are not covered by this evidence check — and
   `cases = []` suites are not counted as verified (hence the full-run
   `35 suite logs verified` = 15 golden + 22 battery - 2 empty `cases = []`
   battery suites). Suites whose log leads with SKIP are counted as skipped
   (Q25); suites that FAILED in the
   battery are judged by their own row (`E2E_FAILED_SCRIPTS`), never twice.
   A SKIP token satisfies this check: gate 9 proves registry <-> log parity,
   **not** that the cases executed -- read the logs (next section).

`scripts/e2e-coverage.sh --list` prints the registry grouped by layer (46
rows). The manifest is a deliberately simple line-oriented TOML subset
(strings, arrays, `[[suite]]`) because the dev hosts' python3 is 3.10 (no
`tomllib`); keep new records in that shape.

## Running the whole battery: `scripts/all-gates.sh`

The Sprint DoD runner executes gates 1-11 in order: fmt, build, test, clippy,
unsafe-audit, engine-singlethread, golden (gate 7), the 22-row domain e2e
battery (gate 8), `e2e-coverage.sh --logs` (gate 9), cli-flag-parity, and the
manual SSOT lock-step row. It exits non-zero when any gate FAILs (also on CNI
device residue, S40c); SKIP rows never fail the run.

```sh
scripts/all-gates.sh                 # full run: the only evidence-grade invocation
KEEP_LOGS=1 scripts/all-gates.sh     # same, but keep the gate log dir even on PASS
scripts/all-gates.sh --no-e2e        # gate 8 -> one SKIP row; gate 9 structural only
scripts/all-gates.sh --list          # print the gate list; runs nothing
```

- **`--no-e2e`** skips gate 8 entirely and runs gate 9 without `--logs`
  (BATTERY parity, on-disk parity and SSOT coverage only, no case-id
  evidence). It is a dev-loop shortcut for the code gates; its
  `RESULT: PASS` says nothing about the e2e battery.
- **`KEEP_LOGS=1`**: every gate's output is teed to
  `/tmp/init-pro-all-gates.XXXXXX/<gate>.log` (battery rows:
  `e2e-<script>.sh.log`). The dir is kept automatically only when a gate
  FAILs and is removed on a clean PASS -- so set `KEEP_LOGS=1` for any run
  that will be cited as evidence. Two battery scripts inherit the same
  switch for their own scratch dirs: `agent-exec-e2e.sh` keeps its temp dir
  (`KEEP_TMP` defaults to `KEEP_LOGS`; prints `logs kept at ...`) and
  `builtin-image-e2e.sh` / `builtin-hostroot-e2e.sh` (shared
  `lib/builtin-image-lib.sh`) keep their data dir (`logs kept at:`).
  `delivery-e2e.sh` and `sandbox-e2e.sh` keep artifacts only with their own
  `KEEP_TMP=1`.
- **Review the logs, not just the summary (Q25).** `SKIP` is
  pass-with-skip: that suite (or that case) did NOT run -- no vendor bundle,
  no `cc`, no root, a foreign host `cni0`, a missing remote node, ... A
  green run whose battery rows are mostly SKIP proves nothing about the
  skipped suites; re-run them on a host (or namespace) that meets their
  preconditions before claiming them as verified. Minimum review of a kept
  log dir:

  ```sh
  grep -n '^SKIP' /tmp/init-pro-all-gates.*/e2e-*.log          # what did NOT execute
  grep -h '^OK ' /tmp/init-pro-all-gates.*/e2e-*.log | wc -l   # case ids actually asserted
  grep -n '^FAIL' /tmp/init-pro-all-gates.*/*.log              # must stay empty
  ```
- **Waived SKIP ledger (Q68, user-adjudicated 2026-12-02, trial gate).**
  Four environment-blocked evidence faces are WAIVED for the
  `v0.3.0-trial` release and do NOT block it: `registry-e2e R7` (real-CRI
  pull leg, needs `INIT_PRO_E2E_CONTAINERD=1` + a live runtime endpoint),
  `flannel-e2e F7/F8` (two-node real-machine host-gw,
  `FLANNEL_E2E_REMOTE_NODE`-gated), the full `netpol-e2e` NP battery
  (this host is occupied by the in-service node04 tenant agent -- Q64
  one-host-one-agent), and `acceptance-2node` (16 cases, no second node).
  The waiver covers the RERUN TIMING only, not the gap: the real evidence
  obligations move to the known-gaps ledger (general-production Gate 2).
  The suites stay registered, self-SKIP per Q25, and standard battery
  runs are unchanged. See `docs/trial-deploy-baseline.md` SS6 and
  decisions.md Q68.
- **Registered post-review run (2026-11-29, v6)**: `KEEP_LOGS=1`, lo+dummy0
  isolated netns, log `/tmp/all-gates-post-review-final-v6.log`, gate dir
  `/tmp/init-pro-all-gates.wIEcQ4/` (07:49:48 -> 08:12:29, rc=0):
  `RESULT: PASS`, gates=11 rows=33 fails=0 skips=0, tests 1872/0, golden
  97 OK lines / 0 FAIL, sandbox 38/0, coverage 46 suites / 319 cases (35
  covered / 2 weak-only / 6 exempt / 0 uncovered), source fingerprint
  `eeb5636e…` identical before/after. Case-level SKIPs unchanged: g24
  best-effort smoke, battery R7 (`INIT_PRO_E2E_CONTAINERD` unset), F7/F8.
  One host monitor window (08:09:50) saw an external `cargo check` — green
  gates, but not a whole-run clean long-run proof. **R7** was covered by a
  separate run (`/tmp/registry-e2e-r7-final.log`, 8 passed / 0 failed / 0
  skipped, `crictl pull 127.0.0.1:59555/e2e/demo:v3` over the system
  containerd socket) — cite that log for R7, not the battery row, which
  still reads SKIP. (all-gates v4, 2026-11-28, predates the review fixes;
  v6 itself predates the R1/G61 round — the next bullet is the R1/G61
  history, the one after it the 2026-11-30 review-fixes history, and the
  last bullet the 2026-12-01 closeout r1 run -- itself OLD-CODE-FACE history
  since review-fix r2 (2026-12-01c) changed the tree: the r2 all-gates run
  is PENDING (no r2 PASS is claimed here). The
  clean 10800 s soak PASSes so far: r4 (2026-12-01 02:53) for the
  2026-11-30 code face, and review-closeout r1 (2026-12-01 10:56) for the
  closeout-r1 code face -- both old-code-face; the r2 binary needs its own
  soak (PENDING) -- see the soak section.)
- **Registered R1/G61 run (2026-11-29; both review-blocker fixes executed
  — HISTORY, superseded first by the 2026-11-30 run and then by the
  2026-12-01 closeout-r1 run below (itself old-code-face history since
  review-fix r2); this tree predates the G61 strict-read
  hardening)**:
  `KEEP_LOGS=1`, lo+dummy0 isolated netns, log
  `/tmp/all-gates-r1-g61-final-20261129.log` (rc file 0), gate dir
  `/tmp/init-pro-all-gates.tIwMiG/` (19:18:53 -> 19:42:58): `RESULT: PASS`,
  gates=11 rows=33 fails=0 skips=0, tests 1878/0 (controllers 227/0 incl.
  all 17 retention tests; +6 over v6 = the 4 new `plan_tests` + 2 new
  `flip_tests`), golden 97 OK lines / 0 FAIL with G61 OK under the
  first-observation `WL61_NEVER_READY` latch (its OK line carried the
  pre-strict-read wording `ordinal 1 withheld while ordinal 0 never went
  Ready` — no READ-FAIL accounting, no final pre-delete read gate yet; see
  `golden/README.md`), sandbox 38/0, delivery DL1-DL11, domain battery
  22/22, coverage 46 suites / 319 cases (35 covered / 2 weak-only / 6
  exempt / 0 uncovered), flag parity 32/32; source fingerprint
  `6aa838f7…` identical before/after (the tested tree in the gate window —
  NOT a whole-worktree fingerprint after the later doc edits). **Case-level
  SKIPs** (summary skips=0 is row-level only): g24 best-effort smoke,
  battery R7 (`INIT_PRO_E2E_CONTAINERD` unset -> registry 7/0 + 1 SKIP),
  F7/F8 (no remote node -> flannel 10/0). **No current-tree R7**: the v6
  standalone 8/0/0 above is pre-R1/G61 history only. **Not clean**:
  external `/root/opencoder` cargo/rustc in 37 of 49 host monitor windows —
  correctness evidence, not clean/perf evidence. The soak row is the 45 s
  gate smoke (7 checks PASS, 32 iterations ERRS=0, RSS 58/62/62M), not
  10800 s evidence (see the soak section: no clean 10800 s had been
  obtained by then). An earlier attempt the same day
  (`/tmp/all-gates-r1-g61-20261129.log`, gate
  dir `/tmp/init-pro-all-gates.L7aZnI/`, 18:23:33 -> 19:00:45, rc=1) was
  green on tests/golden/battery but FAILED only clippy (one unused `sp` in
  a controllers lib test) — a FAIL diagnostic, not a PASS.
- **Registered all-gates run (2026-11-30, review-fixes round; HISTORY since
  the 2026-12-01 closeout-r1 run below superseded it as the latest all-gates
  evidence — and that run is itself old-code-face history since review-fix
  r2; this run's only surviving currency is the clean r4 soak of the SAME
  code face, see the soak section)**: `KEEP_LOGS=1`,
  lo+dummy0 isolated netns, log
  `/tmp/all-gates-review-fixes-final-20261130.log`, gate dir
  `/tmp/init-pro-all-gates.SYUHyp/` (22:52:55 -> 23:16:20, rc=0):
  `RESULT: PASS`, gates=11 rows=33 fails=0 skips=0, tests 1984/0 (+106
  over the R1/G61 run), clippy zero warnings, golden 97 OK lines / 0 FAIL
  with `OK G61` under the strict-read latch (latch held across the whole
  20 s never-ready window, no breach, no READ-FAIL, final pre-delete read
  OK — semantics in `golden/README.md`), sandbox 38/0, agent-exec 9/0,
  netpol 13/0, inference-fake 11/0 (fake scope only), delivery DL1-DL11,
  domain battery 22/22, coverage 46 suites / 319 cases (35 covered / 2
  weak-only / 6 exempt / 0 uncovered), flag parity 32/32; source
  fingerprint `57a3462e…` identical before/after — it identifies the
  tested CODE window only: the tree is UNCOMMITTED (67 modified + 45
  untracked paths at run start), so no commit can be cited for it.
  **Case-level SKIPs** (summary skips=0 is row-level only): g24
  best-effort smoke (registry unreachable), battery R7
  (`INIT_PRO_E2E_CONTAINERD` unset -> registry 7 passed / 0 failed / 1
  SKIP; no current-tree R7), F7/F8 (no remote node -> flannel 10/0).
  **Not clean**: the separate host monitor logged external sqlite entries
  in every one of its 47 windows (4 each, 6 in one) and an external
  `cargo`/`rustc` build (`/tmp/oc-acc-wt`) in one window (22:58:26) —
  correctness evidence only, NO clean/performance claim. The soak row is
  the 45 s gate smoke (`PASS soak-e2e (7 checks, 46s)`: 37 iterations
  ERRS=0, 3 -> 4 Build children, last tag b31, RSS 67/71/71M, fds 26 ->
  26, threads 51 -> 51) — NOT 10800 s evidence; the smoke does not close
  the 3 h soak. **Still OPEN after this run**: no real-stack evidence for
  R7 (containerd pull leg), F7/F8 (two-node host-gw), acceptance-2node
  (weak-only T4.5), GPU (T7.2 real hardware), INF6 (real llama.cpp serving
  — inference-fake is fake scope) or the canary flip-back path (unit-level
  `flip_tests` only); the GC intent registry keeps its documented
  crash-safety limits (no crash safety for the process-local registry); the
  code stays UNCOMMITTED. The clean 10800 s soak is no longer in this
  list -- NOT because of this run (it booted only the 45 s smoke, on a
  non-clean host): a separate CLEAN standalone run closed that acceptance
  blocker the same night (r4, 2026-12-01 02:53) -- for THIS code face
  only (see the soak section; the closeout-r1 code face below was closed by
  its own run, review-closeout soak r1 -- old-code-face history since
  review-fix r2, whose own soak is PENDING).
- **Registered all-gates run (2026-12-01, review-closeout r1; the latest
  all-gates evidence obtained so far -- HISTORY / old-code-face evidence
  since review-fix r2 (2026-12-01c) changed the tree: the r2 all-gates run
  and a new clean 10800 s soak on the r2 binary are PENDING, and nothing
  below is current-binary evidence; this run's own clean 10800 s closeout
  soak PASSED separately the same morning (10:56) on the byte-identical
  binary; see the soak section)**: `KEEP_LOGS=1`,
  lo+dummy0 isolated netns, log
  `/tmp/all-gates-review-closeout-r1.log` (`.rc` = 0), gate dir
  `/tmp/init-pro-all-gates.uBfFFd/` (06:55:35 -> 07:19:58, rc=0):
  `RESULT: PASS`, gates=11 rows=33 fails=0 skips=0, tests 2198/0 (+214
  over the 2026-11-30 run), clippy zero warnings, golden 97 OK lines / 0
  FAIL with the strict-read `OK G61` line (latch held across the whole
  20 s never-ready window, no breach, no READ-FAIL, final pre-delete read
  OK — semantics in `golden/README.md`), sandbox 38/0, agent-exec 9/0,
  netpol 13/0, inference-fake 11/0 (fake scope only), delivery DL1-DL11,
  domain battery 22/22, coverage 46 suites / 319 cases (35 covered / 2
  weak-only / 6 exempt / 0 uncovered), flag parity 32/32; source
  fingerprint `c20877203d0357b751f3d80f510281494c400e4011fa8e7b7086437f4dfe7fa7`
  identical before/after (`c20877203d…`; gate 2 rebuilt the binary, sha256
  `ec9cd211…` after the run) — the fingerprint identifies the tested CODE
  window only: the tree is UNCOMMITTED (82 modified + 108 untracked paths
  at run start, `.git-status.txt`), so no commit can be cited for it.
  **Host clean during the window**: the separate env monitor logged 49
  windows (06:55:35 -> 07:19:43) with `external_heavy_io=none` in every
  one — its only process entries are the run's OWN gate 2/3
  `cargo`/`rustc` (cwd `/root/k3as`, 06:56-06:57), no external
  cargo/rustc/sqlite entry; host `cni0` (10.244.0.1/24) and the route
  table are byte-identical before/after, and the iptables-save snapshots
  differ only in their `Generated/Completed ... on` timestamp comment
  lines. Still correctness evidence, not a timing/performance claim.
  **Case-level SKIPs** (summary skips=0 is row-level only): g24
  best-effort smoke (registry unreachable), battery R7
  (`INIT_PRO_E2E_CONTAINERD` unset -> registry 7 passed / 0 failed / 1
  SKIP; no current-tree R7), F7/F8 (no remote node -> flannel 10/0).
  The soak row is the 45 s gate smoke (`PASS soak-e2e (7 checks, 46s)`:
  37 iterations ERRS=0, 3 -> 4 Build children, last tag b31, RSS 59/63/63M,
  fds 26 -> 26, threads 49 -> 49, exit in 1 s) — NOT 10800 s evidence
  (that comes from the standalone closeout soak registered in the soak
  section). **Soak status of this (r1) code face: PASS** -- the clean r4 PASS
  7/7 (fingerprint `1d07225b…`) belongs to the 2026-11-30 code face and
  does not transfer to this tree; this r1 code face's own 10800 s
  evidence is the registered review-closeout soak r1 (`PASS soak-e2e (7
  checks, 10800s)`, 07:56:46 -> 10:56:46, log
  `/tmp/soak-review-closeout-clean-10800-r1.log`, `.rc` = 0) run on the
  SAME binary this run's gate 2 built (`ec9cd211…`, identical before AND
  after the soak). Neither all-gates nor soak evidence transfers to the
  review-fix r2 (2026-12-01c) tree: its all-gates run and its clean 10800 s
  soak are PENDING. Fingerprint note: the soak's source fingerprint
  `1351559784…` (identical before/after the soak) differs from this
  run's `c20877203d…` only by the lock-step doc edits made between the
  two runs (85 modified + 108 untracked paths at soak launch vs 82 + 108
  at this run's start; the fingerprint hashes docs too) -- the identical
  binary sha256 is the same-code proof. **Still OPEN
  after this run**: no real-stack evidence for R7 (containerd pull leg),
  F7/F8 (two-node host-gw), acceptance-2node (weak-only T4.5), GPU (T7.2
  real hardware), INF6 (real llama.cpp serving — inference-fake is fake
  scope) or the canary flip-back path (unit-level `flip_tests` only); the
  GC intent registry keeps its documented crash-safety limits (no crash
  safety for the process-local registry); the code stays UNCOMMITTED.

## Host coexistence: prefer a fresh namespace over the live host

Many suites boot a real agent + containerd + CNI, i.e. they create
`cni0` / `flannel.1`, iptables chains in the host-global `INIT-PRO-NPOL-*`
namespace (Q64), and `10.43.x.y/32` VIP aliases on `lo`. The scripts are
defensive -- devices recorded as pre-existing are never deleted,
`all-gates.sh` FAILs on self-created device residue (S40c), and a foreign
`cni0` turns the affected suites into SKIP rows -- but the platform posture
is one agent per host: a second agent on the same host overwrites the shared
chains. Guidance for a host that already carries a cluster / an in-service
agent:

- **Do not run the suites directly on that host.** Best case they SKIP
  (foreign `cni0`); worst case one side's teardown strips the other's devices
  or chains.
- **When a usable fresh network + mount + pid namespace is available, run the
  suites inside it, serially** -- as root, e.g.
  `unshare --net --mount --pid --fork --mount-proc`, then `ip link set lo up`
  first: nearly every suite's apiserver binds `127.0.0.1` and the Router
  aliases VIPs on `lo`, both of which need a live loopback. The namespace
  also needs a default interface, or flanneld crash-loops (`Failed to find
  any valid interface to use: failed to get default interface` -> node
  `NetworkUnavailable=True (FlannelExited)` -> RunPodSandbox fails -> the
  G25/G26 rows FAIL). The registered recipe therefore continues:
  `ip link add dummy0 type dummy && ip addr add 10.99.0.1/24 dev dummy0 &&
  ip link set dummy0 up && ip route add default via 10.99.0.1` -- a
  `lo`-only netns is NOT sufficient for the agent suites. A fresh netns
  has no `cni0`, so the foreign-cni0 SKIP cannot fire (the remaining
  preconditions are the suite's own: vendor bundle, `cc`, `/dev/net/tun`,
  ...), and the CNI devices, VIP aliases and iptables state stay inside the
  namespace; the mount/pid namespaces keep the mount and shim `pgrep`
  sweeps on the run's own view. One suite at a time: ports are picked per
  run, but the CNI devices and chains are shared by everything in the
  namespace.
- **The scripts do not wrap themselves.** Nothing under `scripts/` calls
  `unshare` or creates a namespace for you -- the isolation is the caller's
  responsibility, and a bare `scripts/<suite>.sh` runs on the host's own
  namespaces.

## soak-e2e (`scripts/soak-e2e.sh`, batch F): the battery row is a smoke test

A server-only stability soak on the durable datastore (`rdb://`) that drives
registry + pipeline churn, samples the server process (RSS / fds / threads)
and then proves timely SIGTERM and restart durability: SK1 boot, SK2 churn
(>= SOAK_SECONDS/2 iterations, 0 errors), SK3 peak RSS <= first sample +
`SOAK_RSS_BOUND_MB` (160 default), SK4 fds (+32, < 1024), SK5 threads
(+16), SK6 SIGTERM within 20 s, SK7 restart survival. Profiles:

- **battery (gate 8.22)**: `SOAK_SECONDS=45`, pacing 1 s. It only proves the
  harness runs end to end on this build (v4: 37 iterations, RSS 58 -> 65M,
  fds 26 -> 26, threads 54 -> 54, exit in 0 s; 2026-11-30 run: `PASS
  soak-e2e (7 checks, 46s)`, 37 iterations ERRS=0, RSS 67 -> 71 -> 71M,
  fds 26 -> 26, threads 51 -> 51, exit in 0 s; 2026-12-01 closeout-r1 run:
  `PASS soak-e2e (7 checks, 46s)`, 37 iterations ERRS=0, RSS 59 -> 63 ->
  63M, fds 26 -> 26, threads 49 -> 49, exit in 1 s). A PASS here is **not**
  long-run evidence.
- **standalone**: default `SOAK_SECONDS=600`, sample interval SOAK_SECONDS/4.
  `SOAK_ITER_SLEEP=0.02` is the high-rate hammer diagnostic profile -- not a
  gate profile. At the historical `SOAK_WATCH=0` rate (~13 iterations/s) its
  peak naturally exceeded the default SK3 budget (346M, or 194M with
  `MALLOC_ARENA_MAX=2`), so read the `note: sample` lines, not SK3 alone;
  `SOAK_WATCH=1` adds a 2 s watch drain every 10 iterations (~0.2
  s/iteration), which lowers the rate to ~3 iterations/s and the peak with it.
- **Historical SK3/RSS defect -- acceptance CLOSED 2026-12-01 for BOTH
  the 2026-11-30 code face (clean r4 below) and the 2026-12-01 closeout-r1
  code face (clean review-closeout soak r1 below) -- both OLD-CODE-FACE
  since review-fix r2 (2026-12-01c): the r2 binary's own clean soak is
  PENDING; root cause NOT claimed**: the clean 10800 s normal-speed run
  used to FAIL SK3 (the RSS valley rises across flush cycles; needs a
  heap profile -- see `CHANGELOG.md`). The clean r4 run (PASS 7/7, RSS
  50M first / 136M peak / 102M last under the 210M bound) closes that
  *acceptance blocker* for the 2026-11-30 code face (binary
  `48cbc523…`, source fingerprint `1d07225b…`); the clean review-closeout
  soak r1 (PASS 7/7, RSS 49M first / 136M peak / 115M last under the 209M
  bound) closes it for the closeout-r1 code face (binary `ec9cd211…`, source
  fingerprint `1351559784…`). Neither is a claim of heap
  root-cause repair: no heap profile was ever taken, the flush-cycle
  sawtooth is still visible in both series, and any other binary / tree
  needs its own 10800 s run before it can cite this closure (a tree whose
  docs change but whose binary stays byte-identical, like the soak tree
  vs the all-gates tree, is the SAME code). A passing
  run of any shorter duration does not close it either.
  Register a soak result only from its kept log, quoting `SOAK_SECONDS`,
  the pacing, the `script=<sha>` header line and the sample series.
- **Registered final-code run (2026-11-28 20:05)**: `SOAK_SECONDS=1200
  SOAK_ITER_SLEEP=0.02 SOAK_WATCH=1`, outer `timeout 25m`, inside the same
  `env --default-signal` + `unshare --net --mount --pid --fork --mount-proc`
  isolation as all-gates v4; log `/tmp/soak-final-code-1200.log` (header
  `script=da0da2a` = HEAD, the soak script unmodified). **`PASS soak-e2e (7
  checks, 1203s)`, SK1-SK7 all OK**: SK2 3761 iterations ERRS=0, 251 bumps
  -> 10 Build children (no tag with 2+ children, last tag = observed tag =
  b3751); SK3 RSS 67M first / 140M peak / 140M last (bound first +160M; 40
  samples at 30 s, monotonic, no flush valley visible at that sampling);
  SK4 fds 26 -> 26; SK5 threads 52 -> 52; SK6 SIGTERM -> exit 0 in 0 s; SK7
  soak-keeper kept, registry newest-10 tags + keep b1, observedTag=b3751.
  Afterwards the supervisor and server PIDs were gone, with no test-owned
  init-pro / agent-runner / fake-openai / soak processes or mount residue;
  only the host's pre-existing node04 agent remained (`cni0` still
  10.244.0.1/24). **What this is**: a high-rate *diagnostic*-profile PASS on
  the final working tree (~3.1 iterations/s because of the watch drain --
  not comparable with the `SOAK_WATCH=0` hammer runs). **What this is not**:
  10800 s normal-speed evidence; it does NOT close the RSS defect above --
  at that point the 10800 s re-run and a heap profile were both still
  required (the clean re-run has since been obtained -- r4, two bullets
  down; the heap profile remains untaken). (That run and all-gates v4
  describe the code surface BEFORE the 2026-11-29 review
  fixes; see the next bullet for the post-review attempt.)
- **Registered 10800 s attempt r3 (2026-11-29; CONTAMINATED, FAIL — a
  diagnostic, NOT an acceptance)**: post-review binary (sha256
  `b06e29e9…`, source fingerprint `eeb5636e…` identical before/after),
  `SOAK_SECONDS=10800 SOAK_ITER_SLEEP=1 SOAK_WATCH=1`, default allocator,
  RSS bound 160, header `script=da0da2a`, lo+dummy0 isolated netns; log
  `/tmp/soak-post-review-10800-r3.log`, 10:05:43 -> 13:06:45, `FAIL
  soak-e2e (7 checks, 10861s)`, rc=1. Contamination: an external host `cargo`/`rustc`
  build: first/last observed 10:06:43 -> 13:06:38 (clean windows in between) —
  139 of the 327 host monitor windows (SQLite 0), end load 84.50/117.74/167.02;
  r1 (420 s) and r2 (3030 s) were ABORTED (rc=143) on sight of the same compilers.
  Verdicts: SK1 PASS; **SK2 FAIL** 6369 iterations (bound 5400), ERRS=208
  (`delete soak-cm-5985 -> 000`, `create -> 000`, cascading `patch ->
  404`), 425 bumps -> 10 Build children, no tag with 2+ children,
  last=observed=b6361 — the API errors are NOT attributed under
  contamination; SK3 PASS 49M first / 113M peak / 88M last over 360 samples
  with two sawtooth drops (96 -> 80M @2529 s, 113 -> 54M @5342 s) — this
  does NOT close the RSS defect (the clean 2026-11-28 10800 s run stays
  6/7, SK3 FAIL 53/217/200M); SK4 26 -> 27; SK5 53 -> 53; **SK6 FAIL**
  `exit=-1 after 21s` (bound 20 s; the first instance got SIGTERM at 13:06:04
  and no drain-complete line for it is in server.log); SK7 PASS (new instance
  first log line 13:06:38, apiserver listening/ready 13:06:43, keeper kept,
  keep b1, observedTag=b6361). With r3 the clean 10800 s acceptance was
  still blocked / not obtained -- HISTORY only; the next bullet closes it
  for the 2026-11-30 code face and the one after that for the closeout-r1
  code face (review-closeout soak r1; old-code-face history since
  review-fix r2, whose soak is PENDING).
  (The 2026-11-29 R1/G61, the 2026-11-30 review-fixes and the
  2026-12-01 closeout-r1 all-gates runs above booted only the 45 s gate
  smoke and add nothing to this section: none is 10800 s evidence and none
  closes the RSS defect.)
- **Registered CLEAN 10800 s acceptance run r4 (2026-11-30 23:53 ->
  2026-12-01 02:53; PASS 7/7 -- HISTORY: the first clean 10800 s soak to
  PASS, superseded as the latest by the review-closeout r1 run in the next
  bullet; valid for the 2026-11-30 review-fixes code face ONLY; it is NOT
  evidence for the closeout-r1 code face, which has its own PASS below --
  itself old-code-face history since review-fix r2, soak PENDING)**:
  `SOAK_SECONDS=10800 SOAK_ITER_SLEEP=1 SOAK_WATCH=1` (normal-speed
  pacing, 2 s watch drain, default allocator -- no `MALLOC_ARENA_MAX`),
  sample interval 30 s, `SOAK_RSS_BOUND_MB=160` (the default -> SK3 bound
  210M), header `script=da0da2a` (soak script unmodified = HEAD), inside
  the full `env --default-signal` + `unshare --net --mount --pid --fork
  --mount-proc` isolation (dual signal reset; lo + dummy0 netns, default
  via 10.99.0.1); log `/tmp/soak-review-fixes-clean-10800-r4.log` with
  `.rc` (=0), `.server.log`, `.env-monitor.log` and
  `.source-fingerprint.log` alongside (plus `.git-status.txt`, the
  `.cni0-*` / `.route-*` / `.iptables-*` before/after snapshots).
  **`SOAK start 2026-11-30T23:53:40+08:00` -> `SOAK end rc=0
  2026-12-01T02:53:55+08:00`, `PASS soak-e2e (7 checks, 10801s)`**,
  SK1-SK7 all OK:
  - *Binary*: a fresh independent copy
    `/tmp/init-pro-soak-review-fixes-clean-10800-r4`, sha256
    `48cbc523…7e968` -- identical to `target/debug/init-pro` before AND
    after the run.
  - *Source fingerprint* `1d07225b…3bb8` identical before/after -- it
    identifies the tested CODE window only: the tree is UNCOMMITTED (68
    modified + 45 untracked paths at launch, `.git-status.txt`), so no
    commit can be cited for it.
  - *SK2* 8606 iterations (bound 5400, ~0.80 it/s) ERRS=0, 574 bumps -> 10
    Build children, no tag with 2+ children, last tag = observed tag =
    b8596 -- the r3 SK2 API errors did not recur.
  - *SK3* RSS 50M first / 136M peak / 102M last over 359 samples (bound
    210M). The series: a monotonic ramp 50 -> 130M over the first 5130 s,
    a sawtooth drop 130 -> 69M @5160 s (sample 172), a second ramp to the
    136M peak @10230 s (sample 341), a second drop 136 -> 103M @10260 s
    (sample 342), then 100-102M flat to the end; both drops coincide with
    the SK4 fd steps. The flush-cycle sawtooth is still there and the
    second post-drop minimum sits 31M above the first (100M vs 69M; 103M
    is only the immediate second-drop sample, not the valley) -- the peak
    merely stayed 74M under the bound on this run. That makes it the
    acceptance PASS, not a heap root-cause fix (no heap profile was taken).
  - *SK4* fds 26 -> 28 (26 -> 27 @ sample 172, 27 -> 28 @ sample 342; bound
    +32, <1024). *SK5* threads 50 -> 50, flat across all 359 samples.
  - *SK6* SIGTERM -> exit 0 in 1 s (bound 20 s); `.server.log` carries the
    FIRST instance's `received SIGTERM — shutting down` and `draining
    complete` in the same second (18:53:41Z; 18:53:42Z is the restarted
    second instance's ready / final SIGTERM) -- the r3 SK6 FAIL did not
    recur; the whole `.server.log` has 0 ERROR / 0 WARN lines.
  - *SK7* soak-keeper kept (`keeper-v1`), registry newest-10 tags
    `[b1 b8461 … b8596]` with keep b1, observedTag=b8596 == last bump b8596.
  - *Clean window*: 360 host monitor windows (30 s cadence, 23:53:40 ->
    02:53:25) with NO external `cargo` / `rustc` / `sqlite` / `libsql` /
    `fio` / `dd` / `rsync` entry in any of them, no ABORT / contamination
    marker; PSI `some`/`full` avg300 <= 0.04 and load avg1 2.59-6.32 on
    the 16-core host (end 3.07/3.47/3.41) -- no sustained CPU/IO pressure.
    This is the first clean 10800 s soak to PASS (the 2026-11-28 clean
    full-length run was 6/7, SK3 FAIL).
  - *Host untouched*: `cni0` (10.244.0.1/24), the default route
    (192.168.31.1 dev enp4s0) and the iptables-save rules are identical
    before/after; no residual soak process or mount afterwards; the host's
    pre-existing node04 agent (`/root/k3as-d`) kept running untouched.
  **What this closes**: ONLY the historical 10800 s SK3/RSS acceptance
  blocker, for the tested code face named above (fingerprint `1d07225b…`).
  It does NOT cover the later 2026-12-01 closeout-r1 code face (that
  run's all-gates tree -- itself old-code-face history since review-fix
  r2) -- that tree is covered by its OWN run, the
  review-closeout soak r1 in the next bullet (same code: byte-identical
  binary `ec9cd211…`).
  **What it does not close**: the heap root cause (never profiled, not
  claimed repaired); the
  real-stack gaps that stay OPEN -- R7 (containerd pull leg), F7/F8
  (two-node host-gw), acceptance-2node (weak-only T4.5), GPU (T7.2 real
  hardware), INF6 (real llama.cpp serving) and the canary flip-back path
  (unit-level `flip_tests` only); the GC intent-registry crash-safety
  limits; and the UNCOMMITTED state of the code.
- **Registered CLEAN 10800 s acceptance run review-closeout r1
  (2026-12-01 07:56 -> 10:56; PASS 7/7 -- HISTORY / old-code-face
  evidence since review-fix r2 (2026-12-01c): the latest clean 10800 s
  soak obtained so far, the r2 binary's own soak is PENDING; valid for
  the 2026-12-01 closeout-r1 code face = that run's all-gates tree, SAME
  binary; it does not transfer to any other binary)**:
  `SOAK_SECONDS=10800 SOAK_ITER_SLEEP=1 SOAK_WATCH=1`
  (normal-speed pacing, 2 s watch drain, default allocator --
  `MALLOC_ARENA_MAX` unset), sample interval 30 s, `SOAK_RSS_BOUND_MB=160`
  (the default -> SK3 bound 209M = 49M first + 160M), header
  `script=da0da2a` (soak script unmodified = HEAD; script sha256
  `41e14bdd…`), outer `timeout --signal=TERM --kill-after=30s 11500s`,
  inside the full `env --default-signal` + `unshare --net --mount --pid
  --fork --mount-proc --propagation private` isolation (dual signal
  reset; lo + dummy0 netns, default via 10.99.0.1); log
  `/tmp/soak-review-closeout-clean-10800-r1.log` with `.rc` (=0),
  `.server.log`, `.env-monitor.log` and `.source-fingerprint.log`
  alongside (plus `.git-status.txt`, the `.cni0-*` / `.route-*` /
  `.iptables-*` / `.procs-*` before/after snapshots).
  **`SOAK start 2026-12-01T07:56:46+08:00` -> `SOAK end rc=0
  2026-12-01T10:56:46+08:00`, `PASS soak-e2e (7 checks, 10800s)`**,
  SK1-SK7 all OK:
  - *Binary*: a fresh independent copy
    `/tmp/init-pro-soak-review-closeout-clean-10800-r1`, sha256
    `ec9cd211e7b1c18b903cf3890e71c40f12dc07ba5362ea6808b355875efacfac`
    (`ec9cd211…`) -- identical to `target/debug/init-pro` before AND
    after the run, and byte-identical to the binary the review-closeout
    r1 all-gates run's gate 2 built (`ec9cd211…` after that run): the
    two runs tested the SAME code.
  - *Source fingerprint*
    `1351559784cfbb9ba42b2d63d75f645c704d41b6565e9ef19ac4f7decef0d9ae`
    (`1351559784…`) identical before/after -- the POST-DOCS-LOCKSTEP
    fingerprint: it differs from the all-gates run's `c20877203d…` only
    because lock-step doc edits landed between the two runs (07:20 ->
    07:56; 85 modified + 108 untracked paths at launch vs 82 + 108 at the
    all-gates start, the three newly-modified paths being
    `features/kubelet.md`, `plans/init-pro/plan/00-foundation.md`,
    `plans/init-pro/plan/04-node.md`) and the fingerprint hashes docs
    too. Cite `c20877203d…` for the all-gates window and
    `1351559784…` for the soak window -- never interchange them. The
    tree is UNCOMMITTED, so no commit can be cited for either.
  - *SK2* 8516 iterations (bound 5400, ~0.79 it/s) ERRS=0, 568 bumps -> 10
    Build children, no tag with 2+ children, last tag = observed tag =
    b8506.
  - *SK3* RSS 49M first / 136M peak / 115M last over 359 samples (bound
    209M). The series: a monotonic ramp 49 -> 133M over the first 5100 s,
    a sawtooth drop 133 -> 72M @5130 s (sample 171), a second ramp to the
    136M peak @10200-10230 s (samples 340-341), a second drop 136 ->
    115M @10260 s (sample 342), then 113-115M flat to the end; both drops
    coincide with the SK4 fd steps. The flush-cycle sawtooth is still
    there and the second post-drop minimum sits 41M above the first (113M
    vs 72M) -- the peak merely stayed 73M under the bound on this run.
    That makes it the acceptance PASS for this code face, not a heap
    root-cause fix (no heap profile was taken).
  - *SK4* fds 26 -> 28 (26 -> 27 @ sample 171, 27 -> 28 @ sample 342; bound
    +32, <1024). *SK5* threads 52 -> 52, flat across all 359 samples.
  - *SK6* SIGTERM -> exit 0 in 0 s (bound 20 s); `.server.log` carries
    BOTH instances' `received SIGTERM — shutting down` + `draining
    complete` (first instance 02:56:46Z, the restarted second instance
    the same second -- 10:56:46+08); the whole `.server.log` has 0 ERROR /
    0 WARN lines.
  - *SK7* soak-keeper kept (`keeper-v1`), registry newest-10 tags
    `[b1 b8371 … b8506]` with keep b1, observedTag=b8506 == last bump
    b8506.
  - *Clean window*: 359 host monitor windows (30 s cadence, 07:56:46 ->
    10:56:46) with `external_heavy_io=none` in every one (0 seen), no
    ABORT / contamination marker; PSI `some`/`full` avg300 <= 0.09 and
    load avg1 2.31-4.73 (end 2.84/3.15/3.20) -- no sustained CPU/IO
    pressure.
  - *Host untouched*: `cni0` (10.244.0.1/24) and the route table are
    identical before/after; the iptables-save snapshots differ only in
    their `Generated/Completed ... on` timestamp comment lines; no
    residual soak `init-pro` process afterwards; the host's pre-existing
    node04 agent (`/root/k3as-d`) kept running untouched.
  **What this closes**: ONLY the closeout-r1-code-face 10800 s SK3/RSS
  acceptance (binary `ec9cd211…`, source fingerprint `1351559784…`) --
  the same code the review-closeout r1 all-gates run tested (`c20877203d…`
  window); NOT the review-fix r2 tree (its soak is PENDING). **What it
  does not close**: the heap root cause (never
  profiled, not claimed repaired); the real-stack gaps that stay OPEN --
  no real R7 (containerd pull leg), F7/F8 (two-node host-gw),
  acceptance-2node (weak-only T4.5), GPU (T7.2 real hardware), INF6 (real
  llama.cpp serving) or canary flip-back evidence; the GC intent-registry
  crash-safety limits; and the UNCOMMITTED state of the code.

## service-traffic e2e (`scripts/service-traffic-e2e.sh`, Sprint 18 / S6; ST7-ST10b since Sprint 51)

Boots a real single-node cluster (server + agent over the bundled
containerd), builds the offline pause + echo images (`scripts/build-*.sh`),
imports them through the staged `ctr`, then POSTs `e2e/manifests/*.json`
verbatim and asserts Service traffic end-to-end. 11 cases, `ST1`-`ST10` plus
`ST10b`:

- **ST1** both echo replicas reach Running + Ready (phase + Ready condition).
- **ST2** the NodePort Service gets an auto-allocated `nodePort` in
  30000-32767 (S3; no explicit nodePort in the manifest).
- **ST3** Endpoints parity: subsets carry exactly the two podIPs (S1/S2)
  and port 8080 with name `web`.
- **ST4** 10 GETs through the nodePort all return 200 with `METHOD GET` +
  `PATH /probe`; at least 2 distinct `LOCAL` values (round-robin across
  replicas); a POST echoes `BODY sprint18`.
- **ST5** scaling the Deployment to zero converges the nodePort to 503
  (empty Endpoints -> router 503).
- **ST6** deleting the Service retires the listener (connection refused).
- **ST7** ClusterIP allocation plane (Q44, CNI-free): the apiserver allocates
  `spec.clusterIP` lowest-free inside `--service-cidr` (two Services get
  distinct in-CIDR IPs); an explicit out-of-CIDR IP and a duplicate are
  rejected 422; headless `None` is stored verbatim.
- **ST8** Router VIP plane (Q44): `http://<clusterIP>:18081/probe` reaches
  the echo pod through the server-side Router, with the VIP aliased as a
  `/32` on `lo`.
- **ST9** headless `hl` keeps `clusterIP: None` -- no VIP, no `lo` alias,
  no listener; once `cip-a`/`cip-b` are deleted only ST8's VIP alias is left
  on `lo` (no strays).
- **ST10** a `TrafficSplit` (`ts-entry` -> `ts-b1`, Q57) folds into the
  entry Service's VIP plane: `ts-b1`'s pod answers through the entry VIP.
- **ST10b** scale-to-zero converges the VIP plane to 503 (empty folded
  Endpoints -- ST5 parity on the ClusterIP plane).

### Conventions
- **JSON-only manifests** (decision Q10): the wire format is JSON, so the
  manifests are canonical k8s JSON POSTed verbatim with curl — no YAML, no
  kubectl dependency.
- **`LOCAL` discriminates replicas; `ECHO` is the pod name**: since Sprint 20
  S4 the kubelet plumbs `PodSandboxConfig.hostname` = pod name, so the echo
  image's `ECHO` line returns the pod name (golden G26d asserts it). ST4
  keeps `LOCAL` -- the accepted socket's local address (the podIP) -- as its
  round-robin discriminator (the S6 contract is unchanged); the old
  "hostname not plumbed" note is obsolete.
- **Two Router service planes (Q28 + Q44)**: the built-in Router serves the
  NodePort plane (kube-proxy-equivalent listeners, one per allocated
  nodePort; Q28/Q41) *and* the ClusterIP plane -- allocation in the apiserver
  from `--service-cidr` (default `10.43.0.0/16`), one listener per Service
  port plus a `/32` lo alias per VIP, TCP only, single-node VIP scope.
  Headless Services get no VIP; `TrafficSplit` weights fold into both planes
  (Q57).

### SKIP conditions
The suite prints `SKIP service-traffic e2e (...)` and exits 0 -- a
pass-with-skip row (Q25), NOT an executed run -- when any of these holds:

- no vendored containerd bundle (`vendor/bin`, or `INIT_PRO_VENDOR_BIN`) --
  the build-configuration state CI hits with `INIT_PRO_VENDOR=0`;
- no `cc` for the offline image builders (golden G24/G25 parity);
- the host `cni0` already carries a non-10.42 address (a foreign / live
  cluster's CNI; RunPodSandbox would fail CNI setup behind it -- same policy
  as golden G25/G26/G30).

Root is not a self-SKIP of this script: `scripts/all-gates.sh` pre-gates the
row (`SKIP (needs root)`), and a standalone run must be root. Whenever this
row is SKIP, read the gate log before counting the suite as verified.

### Run it
```sh
cargo build --workspace --locked   # prebuilt binary required
scripts/service-traffic-e2e.sh     # root; bounded waits; loopback-only traffic
```

Complements -- does not replace -- `scripts/golden-conformance.sh` (T0.6
supported-subset gate, Q59: 89 distinct G ids = the G01-G05 harness checks
+ 84 case ids in the 15 `scripts/golden/suites/*.sh` shards, 97 OK
assertion lines in a full run when the best-effort g24 registry pull
SKIPs / 98 when it passes (same G24 id); the id list lives in this registry -- whose
96 G-prefixed ids are these 89 plus the seven single-digit `G1`-`G7`
agent-exec battery ids, which are NOT golden cases -- a representative
subset in `golden/README.md`), which stays the immutable baseline.
