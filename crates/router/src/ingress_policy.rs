//! Pure Ingress annotation policy parser & request/response transforms (TODO **05-3**).
//!
//! Supported annotations:
//! - `router.init-pro.io/strip-prefix`: `"true"` (strips rule's own path prefix) or explicit `"/prefix"`
//! - `router.init-pro.io/response-headers`: JSON object or newline-separated `Name: Value` headers
//! - `router.init-pro.io/deny-paths`: JSON array or comma/newline list (`*.php`, `/admin0708`, `/qj/web.config`, `dotfiles`)
//! - `router.init-pro.io/deny-status`: `"403"` (default) or `"404"`
//! - `router.init-pro.io/ws-idle-timeout` / `router.init-pro.io/timeout-ms`: e.g. `"3600s"`, `"60m"`, `"3600000"`
#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use axum::http::header::{HeaderName, HeaderValue, CONTENT_TYPE};
use axum::http::{StatusCode, Uri};
use axum::response::Response;

pub const ANN_STRIP_PREFIX: &str = "router.init-pro.io/strip-prefix";
pub const ANN_RESPONSE_HEADERS: &str = "router.init-pro.io/response-headers";
pub const ANN_DENY_PATHS: &str = "router.init-pro.io/deny-paths";
pub const ANN_DENY_STATUS: &str = "router.init-pro.io/deny-status";
pub const ANN_WS_IDLE_TIMEOUT: &str = "router.init-pro.io/ws-idle-timeout";
pub const ANN_TIMEOUT_MS: &str = "router.init-pro.io/timeout-ms";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum DenyRule {
    Dotfile,
    Extension(String),
    PathPrefix(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RoutePolicy {
    pub strip_prefix: Option<String>,
    pub response_headers: Vec<(String, String)>,
    pub deny_paths: Vec<DenyRule>,
    pub deny_status: u16,
    pub timeout_ms: u64,
}

impl Default for RoutePolicy {
    fn default() -> Self {
        Self {
            strip_prefix: None,
            response_headers: Vec::new(),
            deny_paths: Vec::new(),
            deny_status: 403,
            timeout_ms: 0,
        }
    }
}

/// Deterministic internal openrusty Host label for rules requiring URI rewriting.
pub fn internal_rule_host(key: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in key.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("r-{h:016x}.ingress.internal")
}

/// Pure compiler from Ingress `metadata.annotations` + rule `path` into [`RoutePolicy`].
pub fn parse_ingress_policy(
    annotations: Option<&BTreeMap<String, String>>,
    rule_path: &str,
) -> RoutePolicy {
    let Some(ann) = annotations else {
        return RoutePolicy::default();
    };
    RoutePolicy {
        strip_prefix: ann
            .get(ANN_STRIP_PREFIX)
            .and_then(|v| parse_strip_prefix(v, rule_path)),
        response_headers: ann
            .get(ANN_RESPONSE_HEADERS)
            .map(|v| parse_response_headers(v))
            .unwrap_or_default(),
        deny_paths: ann
            .get(ANN_DENY_PATHS)
            .map(|v| parse_deny_paths(v))
            .unwrap_or_default(),
        deny_status: ann
            .get(ANN_DENY_STATUS)
            .and_then(|v| v.trim().parse::<u16>().ok())
            .filter(|&c| c == 403 || c == 404)
            .unwrap_or(403),
        timeout_ms: ann
            .get(ANN_WS_IDLE_TIMEOUT)
            .or_else(|| ann.get(ANN_TIMEOUT_MS))
            .and_then(|v| parse_duration_ms(v))
            .unwrap_or(0),
    }
}

fn parse_strip_prefix(raw: &str, rule_path: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("false") || t == "0" || t.eq_ignore_ascii_case("no") {
        return None;
    }
    let chosen = if t.eq_ignore_ascii_case("true") || t == "1" || t.eq_ignore_ascii_case("yes") {
        rule_path.trim()
    } else if t.starts_with('/') {
        t
    } else {
        return None;
    };
    let clean = chosen.trim_end_matches('/');
    (!clean.is_empty()).then(|| clean.to_string())
}

const FORBIDDEN_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "content-length",
    "host",
];

/// Pure parser for `router.init-pro.io/response-headers` (JSON object or `Name: Value` lines).
pub fn parse_response_headers(raw: &str) -> Vec<(String, String)> {
    let mut map: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut insert = |k: &str, v: &str| {
        let (name, val) = (k.trim(), v.trim());
        let lower = name.to_ascii_lowercase();
        if name.is_empty() || val.is_empty() || FORBIDDEN_HEADERS.contains(&lower.as_str()) {
            return;
        }
        if HeaderName::from_bytes(name.as_bytes()).is_ok() && HeaderValue::from_str(val).is_ok() {
            map.insert(lower, (name.to_string(), val.to_string()));
        }
    };
    let trimmed = raw.trim();
    if trimmed.starts_with('{') {
        if let Ok(serde_json::Value::Object(obj)) = serde_json::from_str(trimmed) {
            for (k, v) in obj {
                match v {
                    serde_json::Value::String(s) => insert(&k, &s),
                    serde_json::Value::Number(n) => insert(&k, &n.to_string()),
                    serde_json::Value::Bool(b) => insert(&k, &b.to_string()),
                    _ => {}
                }
            }
        }
    } else {
        for line in trimmed.lines() {
            let l = line.trim();
            if !l.is_empty() && !l.starts_with('#') {
                if let Some((k, v)) = l.split_once(':') {
                    insert(k, v);
                }
            }
        }
    }
    map.into_values().collect()
}

/// Pure parser for `router.init-pro.io/deny-paths` (JSON array or comma/newline list).
pub fn parse_deny_paths(raw: &str) -> Vec<DenyRule> {
    let trimmed = raw.trim();
    let tokens: Vec<String> = if trimmed.starts_with('[') {
        serde_json::from_str::<Vec<String>>(trimmed).unwrap_or_default()
    } else {
        trimmed
            .split([',', '\n'])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    };
    let mut out = Vec::new();
    for tok in tokens {
        let lower = tok.to_ascii_lowercase();
        let rule = if lower == "dotfiles" || lower == "/." || lower == ".*" {
            DenyRule::Dotfile
        } else if let Some(ext) = lower
            .strip_prefix("*.")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            DenyRule::Extension(format!(".{ext}"))
        } else {
            let norm = normalize_security_path(&lower);
            if norm == "/" {
                continue;
            }
            DenyRule::PathPrefix(norm)
        };
        if !out.contains(&rule) {
            out.push(rule);
        }
    }
    out
}

/// Parse human duration (`3600s`, `60m`, `1h`, `500ms`) or raw ms integer (pure).
pub fn parse_duration_ms(raw: &str) -> Option<u64> {
    let t = raw.trim().to_ascii_lowercase();
    for (suf, mult) in [("ms", 1u64), ("s", 1_000), ("m", 60_000), ("h", 3_600_000)] {
        if let Some(n) = t.strip_suffix(suf) {
            return n.trim().parse::<u64>().ok()?.checked_mul(mult);
        }
    }
    t.parse::<u64>().ok()
}

fn percent_decode_once(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Some(val) = std::str::from_utf8(&bytes[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
            {
                out.push(val);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Normalize a request path for security matching: double percent-decode, `\` -> `/`, resolve `.`/`..`.
pub fn normalize_security_path(raw: &str) -> String {
    let path_only = raw.split('?').next().unwrap_or(raw);
    let dec = percent_decode_once(&percent_decode_once(path_only)).replace('\\', "/");
    let mut segs: Vec<&str> = Vec::new();
    for seg in dec.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                segs.pop();
            }
            other => segs.push(other),
        }
    }
    format!("/{}", segs.join("/"))
}

fn matches_deny_rule(norm_lower: &str, rule: &DenyRule) -> bool {
    match rule {
        DenyRule::Dotfile => norm_lower
            .split('/')
            .skip(1)
            .any(|seg| seg.starts_with('.') && seg.len() > 1),
        DenyRule::Extension(ext) => norm_lower
            .split('/')
            .skip(1)
            .any(|seg| seg.ends_with(ext.as_str())),
        DenyRule::PathPrefix(prefix) => {
            norm_lower == prefix.as_str()
                || norm_lower
                    .strip_prefix(prefix.as_str())
                    .map(|rem| rem.starts_with('/'))
                    .unwrap_or(false)
        }
    }
}

/// True iff `raw_path` (or its post-strip equivalent when `strip_prefix` is set) hits any deny rule.
pub fn is_path_denied(policy: &RoutePolicy, raw_path: &str) -> bool {
    if policy.deny_paths.is_empty() {
        return false;
    }
    let raw_norm = normalize_security_path(raw_path).to_ascii_lowercase();
    if policy
        .deny_paths
        .iter()
        .any(|r| matches_deny_rule(&raw_norm, r))
    {
        return true;
    }
    if let Some(prefix) = policy.strip_prefix.as_deref() {
        if let Some(stripped) = strip_path_prefix(&raw_norm, &prefix.to_ascii_lowercase()) {
            return policy
                .deny_paths
                .iter()
                .any(|r| matches_deny_rule(&stripped, r));
        }
    }
    false
}

/// Strip `prefix` on a segment boundary (pure).
pub fn strip_path_prefix(path: &str, prefix: &str) -> Option<String> {
    let clean = prefix.trim_end_matches('/');
    if clean.is_empty() {
        return None;
    }
    if path == clean {
        return Some("/".to_string());
    }
    path.strip_prefix(clean)
        .filter(|rem| rem.starts_with('/'))
        .map(str::to_string)
}

/// Rewrite a [`Uri`] by stripping `prefix` from its path while preserving any `?query` (pure).
pub fn rewrite_stripped_uri(uri: &Uri, prefix: &str) -> Option<Uri> {
    let new_path = strip_path_prefix(uri.path(), prefix)?;
    let pq = match uri.query() {
        Some(q) => format!("{new_path}?{q}"),
        None => new_path,
    };
    pq.parse::<Uri>().ok()
}

/// Inject configured response headers onto non-101 upstream responses.
pub fn apply_response_headers(resp: &mut Response, policy: &RoutePolicy) {
    if policy.response_headers.is_empty() || resp.status() == StatusCode::SWITCHING_PROTOCOLS {
        return;
    }
    let headers = resp.headers_mut();
    for (k, v) in &policy.response_headers {
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            headers.insert(hn, hv);
        }
    }
}

/// Build the 403/404 response for a blocked `deny-paths` hit (pure).
pub fn denied_response(status_code: u16) -> Response {
    let status = StatusCode::from_u16(status_code).unwrap_or(StatusCode::FORBIDDEN);
    let body = if status == StatusCode::NOT_FOUND {
        "404 not found"
    } else {
        "403 forbidden"
    };
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, HeaderValue::from_static("text/plain"))
        .body(axum::body::Body::from(body))
        .expect("deny resp")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_game_annotations_and_blocks_traversal_bypasses() {
        let mut ann = BTreeMap::new();
        ann.insert(ANN_STRIP_PREFIX.into(), "true".into());
        ann.insert(
            ANN_RESPONSE_HEADERS.into(),
            "Cross-Origin-Opener-Policy: same-origin\nCross-Origin-Embedder-Policy: require-corp\nTransfer-Encoding: chunked\n"
                .into(),
        );
        ann.insert(
            ANN_DENY_PATHS.into(),
            "*.php, /admin0708, /qj/web.config, dotfiles".into(),
        );
        ann.insert(ANN_WS_IDLE_TIMEOUT.into(), "3600s".into());

        let pol = parse_ingress_policy(Some(&ann), "/mu");
        assert_eq!(pol.strip_prefix.as_deref(), Some("/mu"));
        assert_eq!(pol.timeout_ms, 3_600_000);
        assert_eq!(pol.response_headers.len(), 2);
        for blocked in [
            "/mu/index.PHP",
            "/mu/admin0708/login",
            "/mu/%61dmin0708",
            "/mu/foo/../admin0708",
            "/mu/qj/web.config",
            "/mu/.env",
            "/mu/%252egit/config",
        ] {
            assert!(is_path_denied(&pol, blocked), "expected denied: {blocked}");
        }
        assert!(!is_path_denied(&pol, "/mu/api/status"));
        assert!(!is_path_denied(&pol, "/mu/admin07080/ok"));
        let u: Uri = "/mu/ws/game?tok=1".parse().unwrap();
        assert_eq!(
            rewrite_stripped_uri(&u, "/mu").unwrap().to_string(),
            "/ws/game?tok=1"
        );
        let root: Uri = "/mu".parse().unwrap();
        assert_eq!(rewrite_stripped_uri(&root, "/mu").unwrap().to_string(), "/");
    }
}
