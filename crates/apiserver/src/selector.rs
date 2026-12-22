//! Server-side Kubernetes `labelSelector` and `fieldSelector` parsing and
//! evaluation for `GET /<collection>` LIST and WATCH (Bug B28).
//!
//! Pure, zero-I/O, zero-`Value::pointer` (no per-segment heap allocations).
//! Rejects malformed selector syntax so handlers fail closed with `400`.

use serde_json::Value;
use storage::StoredEntry;

/// Positive equality/membership constraint eligible for inverted-index lookup.
#[derive(Debug, Clone, Copy)]
pub(crate) enum IndexHint<'a> {
    LabelEq(&'a str, &'a str),
    LabelExists(&'a str),
    LabelIn(&'a str, &'a [String]),
    FieldName(&'a str),
    FieldNamespace(&'a str),
    FieldNode(&'a str),
    FieldPhase(&'a str),
}

/// Compiled combined filter for one LIST or WATCH request.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ObjectFilter {
    labels: Vec<LabelReq>,
    fields: Vec<FieldReq>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LabelOp {
    Eq(String),
    Neq(String),
    In(Vec<String>),
    NotIn(Vec<String>),
    Exists,
    DoesNotExist,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LabelReq {
    key: String,
    op: LabelOp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FieldReq {
    path: Vec<String>,
    negated: bool,
    expected: String,
}

impl ObjectFilter {
    /// Parse optional `?labelSelector=` and `?fieldSelector=` parameters.
    pub(crate) fn parse(
        label_selector: Option<&str>,
        field_selector: Option<&str>,
    ) -> Result<Self, String> {
        let labels = match label_selector {
            Some(s) if !s.trim().is_empty() => parse_label_selector(s)?,
            _ => Vec::new(),
        };
        let fields = match field_selector {
            Some(s) if !s.trim().is_empty() => parse_field_selector(s)?,
            _ => Vec::new(),
        };
        Ok(Self { labels, fields })
    }

    /// True when neither selector constrains the stream (fast-path skip).
    pub(crate) fn is_empty(&self) -> bool {
        self.labels.is_empty() && self.fields.is_empty()
    }

    /// Extract indexable positive constraints for `CollectionIndex`.
    pub(crate) fn index_hints(&self) -> Vec<IndexHint<'_>> {
        let mut hints = Vec::with_capacity(self.labels.len() + self.fields.len());
        for req in &self.labels {
            match &req.op {
                LabelOp::Eq(v) => hints.push(IndexHint::LabelEq(&req.key, v)),
                LabelOp::Exists => hints.push(IndexHint::LabelExists(&req.key)),
                LabelOp::In(vs) => hints.push(IndexHint::LabelIn(&req.key, vs)),
                LabelOp::Neq(_) | LabelOp::NotIn(_) | LabelOp::DoesNotExist => {}
            }
        }
        for req in &self.fields {
            if req.negated || req.expected.is_empty() || req.path.len() != 2 {
                continue;
            }
            match (req.path[0].as_str(), req.path[1].as_str()) {
                ("metadata", "name") => hints.push(IndexHint::FieldName(&req.expected)),
                ("metadata", "namespace") => hints.push(IndexHint::FieldNamespace(&req.expected)),
                ("spec", "nodeName") => hints.push(IndexHint::FieldNode(&req.expected)),
                ("status", "phase") => hints.push(IndexHint::FieldPhase(&req.expected)),
                _ => {}
            }
        }
        hints
    }

    /// True when every clause in the filter is represented as an exact `IndexHint`.
    pub(crate) fn all_clauses_indexed(&self, hint_count: usize) -> bool {
        self.labels.len() + self.fields.len() == hint_count
    }

    /// Evaluate all label and field requirements against one stored entry,
    /// projecting `entry.mod_revision` as `metadata.resourceVersion` (Bug B35).
    pub(crate) fn matches_entry(&self, entry: &StoredEntry) -> bool {
        self.matches_with_rev(&entry.value, Some(entry.mod_revision))
    }

    /// Evaluate all label and field requirements against one object JSON.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn matches(&self, obj: &Value) -> bool {
        self.matches_with_rev(obj, None)
    }

    fn matches_with_rev(&self, obj: &Value, mod_revision: Option<u64>) -> bool {
        if !self.labels.is_empty() {
            let labels = obj
                .get("metadata")
                .and_then(|m| m.get("labels"))
                .and_then(Value::as_object);
            for req in &self.labels {
                let actual = labels.and_then(|m| m.get(&req.key)).and_then(Value::as_str);
                let ok = match &req.op {
                    LabelOp::Eq(v) => actual == Some(v.as_str()),
                    LabelOp::Neq(v) => actual != Some(v.as_str()),
                    LabelOp::In(vs) => actual.is_some_and(|a| vs.iter().any(|v| v == a)),
                    LabelOp::NotIn(vs) => actual.is_none_or(|a| !vs.iter().any(|v| v == a)),
                    LabelOp::Exists => actual.is_some(),
                    LabelOp::DoesNotExist => actual.is_none(),
                };
                if !ok {
                    return false;
                }
            }
        }
        for req in &self.fields {
            let eq = if let (Some(rev), true) = (
                mod_revision,
                req.path.len() == 2
                    && req.path[0] == "metadata"
                    && req.path[1] == "resourceVersion",
            ) {
                eq_u64_str(rev, &req.expected)
            } else {
                field_equals(obj, &req.path, &req.expected)
            };
            if req.negated == eq {
                return false;
            }
        }
        true
    }
}

/// Split comma-separated clauses without splitting inside `(...)`.
fn split_top_level_commas(input: &str) -> Result<Vec<&str>, String> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, ch) in input.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                if depth == 0 {
                    return Err("unmatched ')' in selector".to_string());
                }
                depth -= 1;
            }
            ',' if depth == 0 => {
                parts.push(&input[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if depth != 0 {
        return Err("unclosed '(' in selector".to_string());
    }
    parts.push(&input[start..]);
    Ok(parts)
}

fn valid_selector_key(k: &str) -> bool {
    !k.is_empty()
        && !k.contains(' ')
        && !k.contains('\t')
        && !k.contains('(')
        && !k.contains(')')
        && !k.contains('!')
        && !k.contains('=')
}

fn parse_value_set(raw: &str) -> Result<Vec<String>, String> {
    let trimmed = raw.trim();
    let Some(inner) = trimmed.strip_prefix('(').and_then(|s| s.strip_suffix(')')) else {
        return Err(format!("expected parenthesized value set, got {trimmed:?}"));
    };
    if inner.trim().is_empty() {
        return Err("empty value set in labelSelector".to_string());
    }
    Ok(inner.split(',').map(|s| s.trim().to_string()).collect())
}

fn parse_label_selector(input: &str) -> Result<Vec<LabelReq>, String> {
    let mut out = Vec::new();
    for raw_clause in split_top_level_commas(input)? {
        let clause = raw_clause.trim();
        if clause.is_empty() {
            return Err("empty requirement in labelSelector".to_string());
        }
        if let Some((k, v)) = clause.split_once("!=") {
            let key = k.trim();
            if !valid_selector_key(key) {
                return Err(format!("invalid labelSelector key {key:?}"));
            }
            out.push(LabelReq {
                key: key.to_string(),
                op: LabelOp::Neq(v.trim().to_string()),
            });
            continue;
        }
        if let Some((k, v)) = clause.split_once("==") {
            let key = k.trim();
            if !valid_selector_key(key) {
                return Err(format!("invalid labelSelector key {key:?}"));
            }
            out.push(LabelReq {
                key: key.to_string(),
                op: LabelOp::Eq(v.trim().to_string()),
            });
            continue;
        }
        if let Some((k, v)) = clause.split_once('=') {
            let key = k.trim();
            if !valid_selector_key(key) {
                return Err(format!("invalid labelSelector key {key:?}"));
            }
            out.push(LabelReq {
                key: key.to_string(),
                op: LabelOp::Eq(v.trim().to_string()),
            });
            continue;
        }
        if let Some(rest) = clause.strip_prefix('!') {
            let key = rest.trim();
            if !valid_selector_key(key) {
                return Err(format!("invalid labelSelector key {key:?}"));
            }
            out.push(LabelReq {
                key: key.to_string(),
                op: LabelOp::DoesNotExist,
            });
            continue;
        }
        if let Some(req) = parse_set_clause(clause)? {
            out.push(req);
            continue;
        }
        if !valid_selector_key(clause) {
            return Err(format!("invalid labelSelector requirement {clause:?}"));
        }
        out.push(LabelReq {
            key: clause.to_string(),
            op: LabelOp::Exists,
        });
    }
    Ok(out)
}

/// Parse `<key> in (<v1>,<v2>)` or `<key> notin (<v1>,<v2>)`.
fn parse_set_clause(clause: &str) -> Result<Option<LabelReq>, String> {
    let Some(ws_idx) = clause.find(char::is_whitespace) else {
        return Ok(None);
    };
    let key = clause[..ws_idx].trim();
    let rest = clause[ws_idx..].trim_start();
    let (is_in, after_op) = if let Some(r) = rest.strip_prefix("notin") {
        (false, r)
    } else if let Some(r) = rest.strip_prefix("in") {
        (true, r)
    } else {
        return Err(format!("invalid operator in labelSelector {clause:?}"));
    };
    if !after_op.starts_with(char::is_whitespace) && !after_op.starts_with('(') {
        return Err(format!("invalid operator in labelSelector {clause:?}"));
    }
    if !valid_selector_key(key) {
        return Err(format!("invalid labelSelector key {key:?}"));
    }
    let vals = parse_value_set(after_op)?;
    Ok(Some(LabelReq {
        key: key.to_string(),
        op: if is_in {
            LabelOp::In(vals)
        } else {
            LabelOp::NotIn(vals)
        },
    }))
}

fn parse_field_selector(input: &str) -> Result<Vec<FieldReq>, String> {
    let mut out = Vec::new();
    for raw_clause in input.split(',') {
        let clause = raw_clause.trim();
        if clause.is_empty() {
            return Err("empty requirement in fieldSelector".to_string());
        }
        let (field_raw, negated, expected) = if let Some((k, v)) = clause.split_once("!=") {
            (k.trim(), true, v.trim())
        } else if let Some((k, v)) = clause.split_once("==") {
            (k.trim(), false, v.trim())
        } else if let Some((k, v)) = clause.split_once('=') {
            (k.trim(), false, v.trim())
        } else {
            return Err(format!(
                "invalid fieldSelector requirement {clause:?}: expected =, ==, or !="
            ));
        };
        let path: Vec<String> = field_raw
            .split('.')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        if path.is_empty() || path.len() != field_raw.split('.').count() {
            return Err(format!("invalid fieldSelector path {field_raw:?}"));
        }
        out.push(FieldReq {
            path,
            negated,
            expected: expected.to_string(),
        });
    }
    Ok(out)
}

/// Traverse a dotted JSON path without heap allocation, converting scalars to
/// strings (absent/null -> `None`, treated as `""` like upstream k8s).
/// Zero-allocation exact decimal comparison matching `n.to_string() == expected`.
fn eq_u64_str(n: u64, expected: &str) -> bool {
    if expected.is_empty()
        || (expected.len() > 1 && expected.starts_with('0'))
        || !expected.bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    expected.parse::<u64>().ok() == Some(n)
}

/// Zero-allocation dotted field equality (missing/null/non-scalar equals `""`).
fn field_equals(obj: &Value, path: &[String], expected: &str) -> bool {
    let mut cur = obj;
    for seg in path {
        match cur.get(seg.as_str()) {
            Some(next) => cur = next,
            None => return expected.is_empty(),
        }
    }
    match cur {
        Value::Null => expected.is_empty(),
        Value::String(s) => s == expected,
        Value::Bool(b) => (*b && expected == "true") || (!*b && expected == "false"),
        Value::Number(n) => n.to_string() == expected,
        _ => expected.is_empty(),
    }
}

#[cfg(test)]
#[path = "selector_tests.rs"]
mod tests;
