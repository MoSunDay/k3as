//! Probe engine (TODO **T4.2** Sprint 20 S1 + TODO **T4.8** Sprint 39):
//! startup/readiness/liveness probes with upstream threshold semantics.
//! [`Tracker`] is a pure state machine (consecutive counters);
//! [`PodProbeState`] feeds the restart planner (`liveness_failed`) and
//! status writer (`is_ready`). Everything here is pure state and parsing;
//! execution lives in [`run`] (the handler runners) and [`dispatch`] (the
//! bounded, concurrent dispatcher the runner's probe pass drives).
//!
//! T4.8 completes the handler set: `httpGet` (Sprint 20) plus
//! `tcpSocket` (connect-then-close, numeric port) and `exec` (argv
//! verbatim, rc==0 == healthy) — upstream `pkg/kubelet/prober` parity.
//! Startup failure does NOT restart — it only gates readiness/liveness.
//!
//! Readiness is SPEC-declared (G61 readiness fix): [`ProbeDecl`] tells
//! `is_ready` which gating probes `spec.containers[]` declares, because
//! tracker presence is not proof of declaration — the runner allocates
//! trackers only for READY sandboxes WITH an IP and a RUNNING container
//! match, so a declared readiness/startup probe with no Success tracker
//! (never tracked, or pending/Unknown) reads NotReady; probe-less and
//! liveness-only containers keep the plain RUNNING semantics.
//!
//! Probe declarations are TRI-STATE (G62 readiness fix): a probe that is
//! declared but malformed or unsupported is neither "undeclared" nor a
//! usable spec — it parses to [`ProbeHandler::Invalid`] with the reason,
//! never runs, and keeps its container NotReady (the runner reports a
//! Warning event). A NAMED `httpGet`/`tcpSocket` port is invalid instead
//! of silently falling back to 80, and so is every other declaration the
//! prober cannot execute faithfully (HTTPS scheme, a non-empty `host` on
//! either socket handler, custom `httpHeaders`, several handlers at once,
//! malformed knobs). `terminationGracePeriodSeconds` is a recognized
//! knob: validated as a POSITIVE integer (`>= 1`; `0` is a malformed
//! declaration -- the prober bounds an exec probe by `timeoutSeconds` and
//! never kills/drains it, so a zero kill-grace would describe a kill that
//! never happens) and otherwise ignored, never reported as an unknown
//! handler.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

#[path = "probe_run.rs"]
pub(crate) mod run; // the handler executions (file size limit)

#[path = "probe_dispatch.rs"]
pub(crate) mod dispatch; // bounded concurrent dispatch behind `runner::probe_pass`

pub use run::{exec_probe_healthy, run_http_probe, run_tcp_probe};

/// Which probe kind a tracker belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProbeKind {
    Startup,
    Readiness,
    Liveness,
}

/// `httpGet` action: port is a NUMBER (a NAMED port is invalid, G62 —
/// never a silent fallback to 80); a missing port defaults to 80.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpGetSpec {
    pub path: String,
    pub port: u16,
}

/// `tcpSocket` action (T4.8): numeric port only — named ports
/// (IntOrString) are invalid (G62), upstream
/// `pkg/kubelet/prober/prober.go` TCP semantics: success is "connect
/// established", then close immediately (no data exchange).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TcpSocketSpec {
    pub port: u16,
}

/// `exec` action (T4.8): argv words passed VERBATIM to the container —
/// no shell wrapping (k8s parity, upstream `pkg/kubelet/prober/exec`);
/// healthy iff the process exits 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecSpec {
    pub command: Vec<String>,
}

/// The probe handler: exactly one of `httpGet` / `tcpSocket` / `exec`.
/// [`ProbeHandler::Invalid`] is the third state of a DECLARED probe
/// (G62): the declaration is malformed or uses something the prober
/// cannot execute faithfully, so it never runs and gates readiness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeHandler {
    HttpGet(HttpGetSpec),
    TcpSocket(TcpSocketSpec),
    Exec(ExecSpec),
    /// Declared but malformed/unsupported; carries the operator-facing
    /// reason (surfaced in the `ProbeInvalid` Warning event).
    Invalid(String),
}

/// One probe definition, upstream defaults applied at parse time (period
/// 10s, timeout 1s, failureThreshold 3, successThreshold 1, delay 0, "/").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeSpec {
    pub handler: ProbeHandler,
    pub initial_delay_seconds: u32,
    pub period_seconds: u32,
    pub timeout_seconds: u32,
    pub failure_threshold: u32,
    pub success_threshold: u32,
}

impl ProbeSpec {
    /// Parse one probe object (`startupProbe`/`readinessProbe`/
    /// `livenessProbe`) that the container DECLARES. Tri-state (G62): a
    /// well-formed, supported declaration parses to a usable handler;
    /// a malformed or unsupported one parses to [`ProbeHandler::Invalid`]
    /// with the reason instead of vanishing (which used to read as
    /// "undeclared" and fail the container open to Ready).
    pub fn from_json(v: &Value) -> ProbeSpec {
        let defaults = ProbeSpec {
            handler: ProbeHandler::Invalid(String::new()),
            initial_delay_seconds: 0,
            period_seconds: 10,
            timeout_seconds: 1,
            failure_threshold: 3,
            success_threshold: 1,
        };
        match (parse_handler(v), parse_knobs(v)) {
            (Ok(handler), Ok(knobs)) => ProbeSpec {
                handler,
                initial_delay_seconds: knobs.initial_delay_seconds,
                period_seconds: knobs.period_seconds,
                timeout_seconds: knobs.timeout_seconds,
                failure_threshold: knobs.failure_threshold,
                success_threshold: knobs.success_threshold,
            },
            (Err(reason), _) | (Ok(_), Err(reason)) => ProbeSpec {
                handler: ProbeHandler::Invalid(reason),
                ..defaults
            },
        }
    }

    /// Tri-state declaration reader over an optional JSON value:
    /// `None`/JSON `null` = undeclared (`None`), anything else = declared
    /// and parsed by [`ProbeSpec::from_json`] (supported or `Invalid`).
    pub fn parse_declared(v: Option<&Value>) -> Option<ProbeSpec> {
        match v {
            None | Some(Value::Null) => None,
            Some(v) => Some(ProbeSpec::from_json(v)),
        }
    }

    /// True when the declaration is malformed/unsupported (G62): the
    /// probe never runs and its container stays NotReady.
    pub fn is_invalid(&self) -> bool {
        matches!(self.handler, ProbeHandler::Invalid(_))
    }

    /// The reason of an invalid declaration, if it is one.
    pub fn invalid_reason(&self) -> Option<&str> {
        match &self.handler {
            ProbeHandler::Invalid(reason) => Some(reason.as_str()),
            _ => None,
        }
    }
}

/// The four period/threshold knobs plus the initial delay, upstream
/// defaults applied; every knob must be an integer (at least 1 for the
/// four, at least 0 for the delay) and fit `u32` — anything else is a
/// malformed declaration (G62), never silently rewritten.
fn parse_knobs(v: &Value) -> Result<ProbeKnobs, String> {
    parse_ignored_knobs(v)?;
    let knob = |key: &str, default: u32, min: u64| -> Result<u32, String> {
        let Some(raw) = v.get(key) else {
            return Ok(default);
        };
        let Some(n) = raw.as_u64() else {
            return Err(format!("{key} must be a non-negative integer, got {raw}"));
        };
        if n < min {
            return Err(format!("{key} must be >= {min}, got {n}"));
        }
        u32::try_from(n).map_err(|_| format!("{key} does not fit in u32, got {n}"))
    };
    Ok(ProbeKnobs {
        initial_delay_seconds: knob("initialDelaySeconds", 0, 0)?,
        period_seconds: knob("periodSeconds", 10, 1)?,
        timeout_seconds: knob("timeoutSeconds", 1, 1)?,
        failure_threshold: knob("failureThreshold", 3, 1)?,
        success_threshold: knob("successThreshold", 1, 1)?,
    })
}

/// Parsed knob values (named record so `..knobs` composes into
/// [`ProbeSpec`]).
struct ProbeKnobs {
    initial_delay_seconds: u32,
    period_seconds: u32,
    timeout_seconds: u32,
    failure_threshold: u32,
    success_threshold: u32,
}

/// Recognized handler keys; upstream validates exactly one, and so do we
/// (G62): several at once is a malformed declaration, not a precedence
/// game.
const HANDLER_KEYS: [&str; 3] = ["httpGet", "tcpSocket", "exec"];

/// Knob keys (excluded when listing unknown handler keys).
const KNOB_KEYS: [&str; 5] = [
    "initialDelaySeconds",
    "periodSeconds",
    "timeoutSeconds",
    "failureThreshold",
    "successThreshold",
];

/// Recognized-but-unused keys: `terminationGracePeriodSeconds` is a legal
/// upstream Probe field (how long a stuck exec probe may take to exit) —
/// the prober bounds every exec by `timeoutSeconds` and never kills or
/// drains a lingering probe process, so the value is validated and
/// otherwise ignored. Third-round review: it must be a POSITIVE integer
/// (`>= 1`); `0` is rejected as a malformed declaration because that zero
/// kill-grace is never exercised -- silently accepting it would describe
/// behavior the kubelet does not have. It is NOT an "unsupported handler":
/// a spec that only adds `terminationGracePeriodSeconds: 30` keeps probing.
const IGNORED_KNOB_KEYS: [&str; 1] = ["terminationGracePeriodSeconds"];

/// Validate the recognized-but-unused knobs: each must be a POSITIVE
/// integer when present (`null`/absent = default); `0` is invalid (see
/// [`IGNORED_KNOB_KEYS`]) instead of being silently ignored.
fn parse_ignored_knobs(v: &Value) -> Result<(), String> {
    for key in IGNORED_KNOB_KEYS {
        match v.get(key) {
            None | Some(Value::Null) => {}
            Some(Value::Number(n)) if n.as_u64().is_some_and(|n| n >= 1) => {}
            Some(other) => {
                return Err(format!(
                    "{key} must be a positive integer (>= 1), got {other}"
                ))
            }
        }
    }
    Ok(())
}

fn parse_handler(v: &Value) -> Result<ProbeHandler, String> {
    let obj = v
        .as_object()
        .ok_or_else(|| format!("probe must be an object, got {v}"))?;
    let present: Vec<&str> = HANDLER_KEYS
        .into_iter()
        .filter(|k| obj.contains_key(*k))
        .collect();
    if present.len() > 1 {
        return Err(format!(
            "exactly one of {} must be set, got {}",
            HANDLER_KEYS.join("/"),
            present.join("+")
        ));
    }
    if let Some(get) = obj.get("httpGet") {
        return parse_http_get(get);
    }
    if let Some(tcp) = obj.get("tcpSocket") {
        return parse_tcp_socket(tcp);
    }
    if let Some(ex) = obj.get("exec") {
        return parse_exec(ex);
    }
    let unknown: Vec<&str> = obj
        .keys()
        .map(String::as_str)
        .filter(|k| !KNOB_KEYS.contains(k) && !IGNORED_KNOB_KEYS.contains(k))
        .collect();
    if unknown.is_empty() {
        Err(format!(
            "no probe handler declared (one of {})",
            HANDLER_KEYS.join("/")
        ))
    } else {
        Err(format!(
            "unsupported probe handler(s): {}",
            unknown.join(", ")
        ))
    }
}

/// `httpGet`: `port` defaults to 80 when absent; a NAMED (string) port
/// is invalid — never a silent fallback to 80 (G62) — as are
/// out-of-range/non-numeric ports, an `HTTPS` scheme, a non-empty `host`
/// (the prober always targets the pod IP) and non-empty `httpHeaders`
/// (the prober sends none): the request would differ from the one the
/// spec describes, so the probe must not run "successfully".
fn parse_http_get(v: &Value) -> Result<ProbeHandler, String> {
    let obj = v
        .as_object()
        .ok_or_else(|| format!("httpGet must be an object, got {v}"))?;
    let path = match obj.get("path") {
        None => "/".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => return Err(format!("httpGet.path must be a string, got {other}")),
    };
    let port = match obj.get("port") {
        None => 80,
        Some(Value::Number(n)) => {
            let p = n
                .as_u64()
                .filter(|p| (1..=u64::from(u16::MAX)).contains(p))
                .ok_or_else(|| format!("httpGet.port must be an integer in 1..=65535, got {n}"))?;
            p as u16
        }
        Some(Value::String(s)) => {
            return Err(format!(
                "httpGet.port {s:?} is a named port; only numeric ports are supported"
            ))
        }
        Some(other) => return Err(format!("httpGet.port must be an integer, got {other}")),
    };
    match obj.get("scheme") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) if s == "HTTP" => {}
        Some(Value::String(s)) if s == "HTTPS" => {
            return Err("httpGet.scheme HTTPS is unsupported (probes speak plain HTTP)".into())
        }
        Some(other) => return Err(format!("httpGet.scheme must be HTTP or HTTPS, got {other}")),
    }
    match obj.get("host") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) if s.is_empty() => {}
        Some(other) => {
            return Err(format!(
                "httpGet.host is unsupported (probes always target the pod IP), got {other}"
            ))
        }
    }
    match obj.get("httpHeaders") {
        None | Some(Value::Null) => {}
        Some(Value::Array(a)) if a.is_empty() => {}
        Some(other) => {
            return Err(format!(
                "httpGet.httpHeaders is unsupported (probes send no custom headers), got {other}"
            ))
        }
    }
    Ok(ProbeHandler::HttpGet(HttpGetSpec { path, port }))
}

/// `tcpSocket`: a numeric port in 1..=65535 is REQUIRED — no default, and
/// a NAMED (string) port is invalid (G62), not a silent skip. A non-empty
/// `host` is invalid for the same reason as on `httpGet` (second-round
/// review): the prober dials the pod IP, so a probe aimed at another host
/// would not be the probe the spec describes.
fn parse_tcp_socket(v: &Value) -> Result<ProbeHandler, String> {
    let obj = v
        .as_object()
        .ok_or_else(|| format!("tcpSocket must be an object, got {v}"))?;
    match obj.get("host") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) if s.is_empty() => {}
        Some(other) => {
            return Err(format!(
                "tcpSocket.host is unsupported (probes always target the pod IP), got {other}"
            ))
        }
    }
    let port = match obj.get("port") {
        Some(Value::Number(n)) => {
            let p = n
                .as_u64()
                .filter(|p| (1..=u64::from(u16::MAX)).contains(p))
                .ok_or_else(|| {
                    format!("tcpSocket.port must be an integer in 1..=65535, got {n}")
                })?;
            p as u16
        }
        Some(Value::String(s)) => {
            return Err(format!(
                "tcpSocket.port {s:?} is a named port; only numeric ports are supported"
            ))
        }
        Some(other) => return Err(format!("tcpSocket.port must be an integer, got {other}")),
        None => return Err("tcpSocket.port is required".into()),
    };
    Ok(ProbeHandler::TcpSocket(TcpSocketSpec { port }))
}

/// `exec`: a non-empty array of plain strings, passed verbatim.
fn parse_exec(v: &Value) -> Result<ProbeHandler, String> {
    let obj = v
        .as_object()
        .ok_or_else(|| format!("exec must be an object, got {v}"))?;
    let command = obj
        .get("command")
        .ok_or_else(|| "exec.command is required".to_string())?
        .as_array()
        .ok_or_else(|| "exec.command must be an array of strings".to_string())?
        .iter()
        .map(|w| {
            w.as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("exec.command must contain only strings, got {w}"))
        })
        .collect::<Result<Vec<String>, String>>()?;
    if command.is_empty() {
        return Err("exec.command must not be empty".into()); // upstream requires a non-empty argv
    }
    Ok(ProbeHandler::Exec(ExecSpec { command }))
}

/// Outcome of one probe: unknown until thresholds are crossed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeStatus {
    Unknown,
    Success,
    Failure,
}

/// Per-(pod, container, kind) bookkeeping: status, consecutive counters,
/// and next probe time in unix seconds (start + initialDelay, then +period).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tracker {
    pub status: ProbeStatus,
    pub consecutive_successes: u32,
    pub consecutive_failures: u32,
    /// Unix seconds of the next probe; `None` until the container is first
    /// observed RUNNING (then armed with `initialDelaySeconds`).
    pub next_probe_at: Option<u64>,
}

impl Tracker {
    pub fn new() -> Self {
        Self {
            status: ProbeStatus::Unknown,
            consecutive_successes: 0,
            consecutive_failures: 0,
            next_probe_at: None,
        }
    }

    /// Arm the first probe (idempotent): initialDelay after first RUNNING.
    pub fn arm(&mut self, now: u64, spec: &ProbeSpec) {
        if self.next_probe_at.is_none() {
            self.next_probe_at = Some(now + u64::from(spec.initial_delay_seconds));
        }
    }

    /// True when a probe is scheduled at or before `now`.
    pub fn due(&self, now: u64) -> bool {
        self.next_probe_at.is_some_and(|t| now >= t)
    }

    /// Fold one probe outcome in (upstream semantics): a failure flips to
    /// Unknown immediately (readiness drops), reaching `Failure` only
    /// after `failureThreshold` consecutive failures (liveness restart);
    /// a success reaches `Success` after `successThreshold` successes;
    /// the next probe runs `periodSeconds` after the outcome.
    pub fn observe(&mut self, ok: bool, now: u64, spec: &ProbeSpec) {
        self.next_probe_at = Some(now + u64::from(spec.period_seconds));
        if ok {
            self.consecutive_failures = 0;
            self.consecutive_successes += 1;
            self.status = if self.consecutive_successes >= spec.success_threshold {
                ProbeStatus::Success
            } else {
                ProbeStatus::Unknown
            };
        } else {
            self.consecutive_successes = 0;
            self.consecutive_failures += 1;
            self.status = if self.consecutive_failures >= spec.failure_threshold {
                ProbeStatus::Failure
            } else {
                ProbeStatus::Unknown
            };
        }
    }

    pub fn is_success(&self) -> bool {
        self.status == ProbeStatus::Success
    }
}

impl Default for Tracker {
    fn default() -> Self {
        Self::new()
    }
}

/// Which gating probes the container SPEC declares — the status writer's
/// view of `spec.containers[].startupProbe` / `.readinessProbe` (liveness
/// never gates readiness, so it is not modelled). The runner allocates
/// trackers only when it can actually probe (READY sandbox WITH an IP and
/// a RUNNING container match), so "a tracker exists" is not evidence that
/// a probe was declared, and "no tracker exists" is not evidence that none
/// was: the declaration comes from the spec, the result from the tracker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProbeDecl {
    /// `startupProbe` is declared: readiness needs its Success first.
    pub startup: bool,
    /// `readinessProbe` is declared: readiness needs its Success.
    pub readiness: bool,
    /// At least one DECLARED probe is malformed/unsupported (G62): it can
    /// never produce a Success, so the container stays NotReady.
    pub invalid: bool,
}

impl ProbeDecl {
    /// Probe-less or liveness-only container: readiness is not probe-gated.
    pub const NONE: Self = Self {
        startup: false,
        readiness: false,
        invalid: false,
    };

    pub const fn new(startup: bool, readiness: bool) -> Self {
        Self {
            startup,
            readiness,
            invalid: false,
        }
    }

    /// Build from the three declarations of a container: the gating flags
    /// plus `invalid` when ANY declared probe (liveness included) is
    /// malformed/unsupported — upstream would have rejected the pod at
    /// admission, so the kubelet must not fail it open to Ready.
    pub fn from_probes(
        startup: Option<&ProbeSpec>,
        readiness: Option<&ProbeSpec>,
        liveness: Option<&ProbeSpec>,
    ) -> Self {
        Self {
            startup: startup.is_some(),
            readiness: readiness.is_some(),
            invalid: [startup, readiness, liveness]
                .into_iter()
                .flatten()
                .any(ProbeSpec::is_invalid),
        }
    }
}

/// The three trackers of one (pod, container) pair; trackers exist only
/// for probe kinds the spec declares (None = no probe of that kind).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContainerProbeState {
    pub startup: Option<Tracker>,
    pub readiness: Option<Tracker>,
    pub liveness: Option<Tracker>,
}

impl ContainerProbeState {
    /// The tracker for `kind`, creating a fresh one on first use.
    pub fn tracker(&mut self, kind: ProbeKind) -> &mut Tracker {
        let slot = match kind {
            ProbeKind::Startup => &mut self.startup,
            ProbeKind::Readiness => &mut self.readiness,
            ProbeKind::Liveness => &mut self.liveness,
        };
        slot.get_or_insert_with(Tracker::new)
    }

    /// Startup gate under the spec (G61 fix): an undeclared startup probe
    /// is ok; a DECLARED one needs an actual Success tracker — no tracker
    /// at all (the runner never got to probe) is "no result", not ok.
    pub fn is_startup_ok(&self, startup_declared: bool) -> bool {
        !startup_declared || self.startup.as_ref().is_some_and(Tracker::is_success)
    }

    /// Probe-side readiness (the status writer ANDs this with the CRI
    /// RUNNING state) under the spec's declarations: a declared readiness
    /// probe needs an actual Success tracker and a declared startup probe
    /// its Success first; undeclared kinds are not gated, so probe-less and
    /// liveness-only containers keep the plain RUNNING semantics. A
    /// malformed/unsupported declaration (`decl.invalid`, G62) never runs
    /// and therefore never reads Ready.
    pub fn is_ready(&self, decl: ProbeDecl) -> bool {
        if decl.invalid {
            return false;
        }
        let readiness_ok =
            !decl.readiness || self.readiness.as_ref().is_some_and(Tracker::is_success);
        readiness_ok && self.is_startup_ok(decl.startup)
    }

    /// Restart trigger: liveness Failure AND startup passed (startup
    /// failure does NOT restart in S1, only gates the others). Startup is
    /// read from the trackers here: a liveness tracker only exists once
    /// the runner probes the container, and the same pass allocates the
    /// declared startup tracker alongside it.
    pub fn liveness_failed(&self) -> bool {
        let failed = self
            .liveness
            .as_ref()
            .is_some_and(|t| t.status == ProbeStatus::Failure);
        let startup_ok = self.startup.as_ref().is_none_or(Tracker::is_success);
        failed && startup_ok
    }
}

/// All probe trackers across desired pods, keyed internally by (pod
/// IDENTITY, container_name) where the identity is `"ns/name#uid:<uid>"`
/// once the pod's UID has been noted; a new incarnation (id/attempt
/// changed) resets the pair so restarts re-arm initialDelaySeconds
/// instead of stale Failure. Public methods keep taking the plain
/// `"ns/name"` pod key (the restart planner's shape) and resolve the live
/// identity from the recorded UID map — a same-name pod with a NEW UID
/// never inherits the previous incarnation's trackers (G62).
#[derive(Debug, Clone, Default)]
pub struct PodProbeState {
    per_container: BTreeMap<(String, String), ContainerProbeState>,
    seen: BTreeMap<(String, String), (String, u32)>,
    /// Live UID per pod key; `note_pod_uid` retires every tracker of the
    /// key when it changes.
    uids: BTreeMap<String, String>,
}

/// The tracker-map identity of one pod incarnation: `"ns/name"` until its
/// UID is known, `"ns/name#uid:<uid>"` afterwards.
pub fn pod_identity(pod_key: &str, uid: &str) -> String {
    if uid.is_empty() {
        pod_key.to_string()
    } else {
        format!("{pod_key}#uid:{uid}")
    }
}

/// Inverse of [`pod_identity`]: the `"ns/name"` part of an identity.
fn identity_pod_key(identity: &str) -> &str {
    identity
        .split_once("#uid:")
        .map(|(key, _)| key)
        .unwrap_or(identity)
}

impl PodProbeState {
    pub fn new() -> Self {
        Self::default()
    }

    /// The identity the plain `pod_key` currently resolves to.
    fn id(&self, pod_key: &str) -> String {
        match self.uids.get(pod_key) {
            Some(uid) => pod_identity(pod_key, uid),
            None => pod_key.to_string(),
        }
    }

    /// Note the live UID of a pod (G62): a CHANGED uid drops every
    /// tracker of that pod key first, so a same-name new Pod starts from
    /// scratch — no inherited probe Success/Failure, no inherited restart
    /// trigger. Idempotent for the same uid.
    pub fn note_pod_uid(&mut self, pod_key: &str, uid: &str) {
        if self.uids.get(pod_key).map(String::as_str) == Some(uid) {
            return;
        }
        self.per_container
            .retain(|(id, _), _| identity_pod_key(id) != pod_key);
        self.seen
            .retain(|(id, _), _| identity_pod_key(id) != pod_key);
        self.uids.insert(pod_key.to_string(), uid.to_string());
    }

    /// Mutable access to one (pod, container) pair (created on demand).
    pub fn entry(&mut self, pod_key: &str, container: &str) -> &mut ContainerProbeState {
        let id = self.id(pod_key);
        self.per_container
            .entry((id, container.to_string()))
            .or_default()
    }

    fn get(&self, pod_key: &str, container: &str) -> Option<&ContainerProbeState> {
        let id = self.id(pod_key);
        self.per_container.get(&(id, container.to_string()))
    }

    /// Note the observed incarnation; trackers reset when it changed.
    pub fn note_incarnation(&mut self, pod_key: &str, container: &str, id: &str, attempt: u32) {
        let id_key = self.id(pod_key);
        let key = (id_key, container.to_string());
        if self.seen.get(&key) == Some(&(id.to_string(), attempt)) {
            return;
        }
        self.seen.insert(key.clone(), (id.to_string(), attempt));
        self.per_container
            .insert(key, ContainerProbeState::default());
    }

    /// True when `(uid, container, id, attempt)` is the pod incarnation the
    /// trackers currently describe (second-round review): the fence a probe
    /// result folded by a LATER pass must pass, so a result probed against
    /// a restarted container or a recreated pod never touches the new
    /// incarnation's trackers.
    pub fn tracks_incarnation(
        &self,
        pod_key: &str,
        uid: &str,
        container: &str,
        id: &str,
        attempt: u32,
    ) -> bool {
        self.uids.get(pod_key).map(String::as_str) == Some(uid)
            && self.seen.get(&(self.id(pod_key), container.to_string()))
                == Some(&(id.to_string(), attempt))
    }

    /// Startup gate under the spec: no trackers at all means "no result",
    /// so a DECLARED startup probe without a tracker is not ok (G61 fix).
    pub fn is_startup_ok(&self, pod_key: &str, container: &str, startup_declared: bool) -> bool {
        match self.get(pod_key, container) {
            Some(state) => state.is_startup_ok(startup_declared),
            None => !startup_declared,
        }
    }

    /// Probe-side readiness under the spec's declarations (G61 fix). A
    /// DECLARED readiness/startup probe requires an actual Success tracker:
    /// no tracker at all (the runner never got to probe — no sandbox IP, no
    /// RUNNING match) or a pending/Unknown one both read NotReady. With
    /// nothing declared (probe-less / liveness-only) the container keeps
    /// its plain RUNNING semantics whatever the tracker map holds.
    pub fn is_ready(&self, pod_key: &str, container: &str, decl: ProbeDecl) -> bool {
        match self.get(pod_key, container) {
            Some(state) => state.is_ready(decl),
            None => !decl.readiness && !decl.startup && !decl.invalid,
        }
    }

    /// True when the container has a tracker of `kind` (allocated by the
    /// runner or a test). Test/inspection seam for the incarnation rules.
    pub fn has_tracker(&self, pod_key: &str, container: &str, kind: ProbeKind) -> bool {
        self.get(pod_key, container).is_some_and(|s| match kind {
            ProbeKind::Startup => s.startup.is_some(),
            ProbeKind::Readiness => s.readiness.is_some(),
            ProbeKind::Liveness => s.liveness.is_some(),
        })
    }

    /// Liveness Failure AND startup passed -> the planner restarts the
    /// container (restartPolicy permitting) even while it is RUNNING.
    pub fn liveness_failed(&self, pod_key: &str, container: &str) -> bool {
        self.get(pod_key, container)
            .is_some_and(ContainerProbeState::liveness_failed)
    }

    /// True when any probe tracker of the container is due at `now`.
    pub fn next_probe_due(&self, pod_key: &str, container: &str, now: u64) -> bool {
        self.get(pod_key, container).is_some_and(|s| {
            [
                s.startup.as_ref(),
                s.readiness.as_ref(),
                s.liveness.as_ref(),
            ]
            .into_iter()
            .flatten()
            .any(|t| t.due(now))
        })
    }

    /// Drop trackers of pods no longer desired (teardown/prune). Takes the
    /// plain pod keys, matching the public method shape; the UID map is
    /// pruned with them.
    pub fn prune(&mut self, pod_keys: &BTreeSet<String>) {
        self.per_container
            .retain(|(id, _), _| pod_keys.contains(identity_pod_key(id)));
        self.seen
            .retain(|(id, _), _| pod_keys.contains(identity_pod_key(id)));
        self.uids.retain(|k, _| pod_keys.contains(k));
    }
}

/// The READY sandbox of one pod incarnation, selected by pod UID — never
/// by `namespace/name` alone (G62): a same-name new Pod must probe its own
/// sandbox, not the previous incarnation's.
pub fn ready_sandbox<'a>(
    sandboxes: &'a [crate::cri_backend::SandboxView],
    uid: &str,
) -> Option<&'a crate::cri_backend::SandboxView> {
    sandboxes
        .iter()
        .find(|sb| sb.uid == uid && sb.state == "SANDBOX_READY")
}

#[cfg(test)]
#[path = "probes_readiness_tests.rs"] // G61 readiness-fix cases (file size limit)
mod readiness_tests;

#[cfg(test)]
#[path = "probes_parse_tests.rs"] // declaration parsing cases (file size limit)
mod parse_tests;

#[cfg(test)]
#[path = "probes_tracker_tests.rs"] // handler + tracker cases (file size limit)
mod tracker_tests;
