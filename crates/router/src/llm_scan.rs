//! Single-pass zero-DOM routing hint scanner for OpenAI-compatible JSON &
//! multipart LLM request bodies (lazy UTF-8 + `str::find` + RFC 8259 decode).
#![forbid(unsafe_code)]

/// Pure routing hints extracted from an OpenAI-compatible JSON or multipart request body.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RequestRoutingHints {
    pub model: Option<String>,
    pub salt: Option<String>,
}

const MAX_HINT_RAW_BYTES: usize = 2048;

/// Extract `model` and highest-priority non-empty salt (`cache_salt` >
/// `prompt_cache_key` > `session_id` > `extra_body.cache_salt`) in a single pass.
pub fn extract_routing_hints(body: &[u8]) -> RequestRoutingHints {
    let start = skip_ws(body, 0);
    if start >= body.len() {
        return RequestRoutingHints::default();
    }
    if body[start] == b'{' {
        let mut utf8_cache: Option<Option<&str>> = None;
        return scan_json_hints(body, &mut utf8_cache, start);
    }
    RequestRoutingHints {
        model: scan_multipart_model(body),
        salt: None,
    }
}

#[inline]
fn skip_ws(body: &[u8], mut i: usize) -> usize {
    while i < body.len() && body[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// Skip a JSON string (inline <= 64B fast path, lazy `str::find` beyond).
fn skip_json_string<'a>(
    body: &'a [u8],
    utf8: &mut Option<Option<&'a str>>,
    start: usize,
) -> Option<usize> {
    if body.get(start) != Some(&b'"') {
        return None;
    }
    let mut i = start + 1;
    // Fast inline scan for short keys/values (avoids touching 64MiB tail on early exit).
    let short_end = (i + 64).min(body.len());
    while i < short_end {
        match body[i] {
            b'\\' => {
                i += 2;
                if i >= short_end {
                    break;
                }
            }
            b'"' => return Some(i + 1),
            _ => i += 1,
        }
    }
    if let Some(s) = *utf8.get_or_insert_with(|| std::str::from_utf8(body).ok()) {
        while i < s.len() && !s.is_char_boundary(i) {
            i += 1;
        }
        while i < s.len() {
            let rest = &s[i..];
            let q = rest.find('"')?;
            match rest[..q].find('\\') {
                None => return Some(i + q + 1),
                Some(bs) => {
                    i += bs + 2;
                    if i > s.len() {
                        return None;
                    }
                    while i < s.len() && !s.is_char_boundary(i) {
                        i += 1;
                    }
                }
            }
        }
        return None;
    }
    while i < body.len() {
        match body[i] {
            b'\\' => i += 2,
            b'"' => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

/// Decode a JSON string literal (fast-path unescaped, `serde_json` when escaped).
fn decode_json_string<'a>(
    body: &'a [u8],
    utf8: &mut Option<Option<&'a str>>,
    start: usize,
) -> Option<(String, usize)> {
    let end = skip_json_string(body, utf8, start)?;
    let raw = &body[start..end];
    if raw.len() > MAX_HINT_RAW_BYTES {
        return Some((String::new(), end));
    }
    let inner = &body[start + 1..end - 1];
    if !inner.contains(&b'\\') {
        let s = match std::str::from_utf8(inner) {
            Ok(u) => u.to_string(),
            Err(_) => String::from_utf8_lossy(inner).into_owned(),
        };
        return Some((s, end));
    }
    if let Ok(decoded) = serde_json::from_slice::<String>(raw) {
        return Some((decoded, end));
    }
    // Fallback for invalid-UTF8 raw sequences inside escaped strings.
    let mut out = Vec::with_capacity(inner.len());
    let mut i = 0;
    while i < inner.len() {
        if inner[i] == b'\\' && i + 1 < inner.len() {
            let esc = match inner[i + 1] {
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'b' => 0x08,
                b'f' => 0x0C,
                other => other,
            };
            out.push(esc);
            i += 2;
        } else {
            out.push(inner[i]);
            i += 1;
        }
    }
    Some((String::from_utf8_lossy(&out).into_owned(), end))
}

/// Skip an arbitrary JSON value (string, object, array, number, bool, null).
fn skip_json_value<'a>(
    body: &'a [u8],
    utf8: &mut Option<Option<&'a str>>,
    start: usize,
) -> Option<usize> {
    let mut i = skip_ws(body, start);
    let b = *body.get(i)?;
    match b {
        b'"' => skip_json_string(body, utf8, i),
        b'{' | b'[' => {
            let mut depth = 1usize;
            i += 1;
            while i < body.len() && depth > 0 {
                match body[i] {
                    b'"' => i = skip_json_string(body, utf8, i)?,
                    b'{' | b'[' => {
                        depth += 1;
                        i += 1;
                    }
                    b'}' | b']' => {
                        depth -= 1;
                        i += 1;
                    }
                    _ => i += 1,
                }
            }
            Some(i)
        }
        _ => {
            while i < body.len()
                && !matches!(body[i], b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n')
            {
                i += 1;
            }
            Some(i)
        }
    }
}

/// Scan a nested `extra_body` JSON object (depth 1 only) for `"cache_salt"`.
fn scan_extra_body_salt<'a>(
    body: &'a [u8],
    utf8: &mut Option<Option<&'a str>>,
    start: usize,
) -> (Option<String>, usize) {
    let mut i = start + 1; // past '{'
    let mut found = None;
    while i < body.len() {
        i = skip_ws(body, i);
        if i >= body.len() {
            break;
        }
        match body[i] {
            b'}' => return (found, i + 1),
            b',' => {
                i += 1;
                continue;
            }
            b'"' => {
                let Some(key_end) = skip_json_string(body, utf8, i) else {
                    return (found, body.len());
                };
                let is_salt = &body[i + 1..key_end - 1] == b"cache_salt";
                i = skip_ws(body, key_end);
                if body.get(i) != Some(&b':') {
                    continue;
                }
                i = skip_ws(body, i + 1);
                if is_salt && found.is_none() && body.get(i) == Some(&b'"') {
                    if let Some((val, next_i)) = decode_json_string(body, utf8, i) {
                        let t = val.trim();
                        if !t.is_empty() {
                            found = Some(t.to_string());
                        }
                        i = next_i;
                        continue;
                    }
                }
                let Some(next_i) = skip_json_value(body, utf8, i) else {
                    return (found, body.len());
                };
                i = next_i;
            }
            _ => i += 1,
        }
    }
    (found, i)
}

fn scan_json_hints<'a>(
    body: &'a [u8],
    utf8: &mut Option<Option<&'a str>>,
    obj_start: usize,
) -> RequestRoutingHints {
    let mut model: Option<String> = None;
    let mut cache_salt: Option<String> = None;
    let mut prompt_cache_key: Option<String> = None;
    let mut session_id: Option<String> = None;
    let mut extra_cache_salt: Option<String> = None;

    let mut i = obj_start + 1;
    while i < body.len() {
        if model.is_some() && cache_salt.is_some() {
            break;
        }
        i = skip_ws(body, i);
        if i >= body.len() {
            break;
        }
        match body[i] {
            b'}' => break,
            b',' => {
                i += 1;
                continue;
            }
            b'"' => {
                let Some(key_end) = skip_json_string(body, utf8, i) else {
                    break;
                };
                let key_bytes = &body[i + 1..key_end - 1];
                i = skip_ws(body, key_end);
                if body.get(i) != Some(&b':') {
                    continue;
                }
                i = skip_ws(body, i + 1);
                if i >= body.len() {
                    break;
                }
                let slot = match key_bytes {
                    b"model" if model.is_none() => Some(&mut model),
                    b"cache_salt" if cache_salt.is_none() => Some(&mut cache_salt),
                    b"prompt_cache_key" if cache_salt.is_none() && prompt_cache_key.is_none() => {
                        Some(&mut prompt_cache_key)
                    }
                    b"session_id"
                        if cache_salt.is_none()
                            && prompt_cache_key.is_none()
                            && session_id.is_none() =>
                    {
                        Some(&mut session_id)
                    }
                    _ => None,
                };
                if let Some(target) = slot {
                    if body[i] == b'"' {
                        if let Some((v, next_i)) = decode_json_string(body, utf8, i) {
                            let t = v.trim();
                            if !t.is_empty() {
                                *target = Some(t.to_string());
                            }
                            i = next_i;
                            continue;
                        }
                    }
                } else if key_bytes == b"extra_body"
                    && cache_salt.is_none()
                    && prompt_cache_key.is_none()
                    && session_id.is_none()
                    && extra_cache_salt.is_none()
                    && body[i] == b'{'
                {
                    let (salt, next_i) = scan_extra_body_salt(body, utf8, i);
                    if salt.is_some() {
                        extra_cache_salt = salt;
                    }
                    i = next_i;
                    continue;
                }
                let Some(next_i) = skip_json_value(body, utf8, i) else {
                    break;
                };
                i = next_i;
            }
            _ => i += 1,
        }
    }

    RequestRoutingHints {
        model,
        salt: cache_salt
            .or(prompt_cache_key)
            .or(session_id)
            .or(extra_cache_salt),
    }
}

fn scan_multipart_model(body: &[u8]) -> Option<String> {
    let needle = br#"name="model""#;
    let pos = body.windows(needle.len()).position(|w| w == needle)?;
    let rest = &body[pos + needle.len()..];
    let sep_pos = rest
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| p + 4)
        .or_else(|| rest.windows(2).position(|w| w == b"\n\n").map(|p| p + 2))?;
    let val_bytes = &rest[sep_pos..];
    let end = val_bytes
        .iter()
        .position(|&b| b == b'\r' || b == b'\n')
        .unwrap_or(val_bytes.len());
    let s = std::str::from_utf8(&val_bytes[..end]).ok()?.trim();
    (!s.is_empty()).then(|| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_json_escapes_and_handles_escaped_quotes_inside_nested_strings() {
        let body = br#"{
            "messages": [{"role": "user", "content": "quote \" } ] \\\" still string"}],
            "session_id": "low-prio",
            "extra_body": {"cache_salt": "extra-salt"},
            "model": "org\/Qwen4-\u0033\u0035B",
            "cache_salt": "line1\nline2\t\"quoted\"\\end"
        }"#;
        let h = extract_routing_hints(body);
        assert_eq!(h.model.as_deref(), Some("org/Qwen4-35B"));
        assert_eq!(h.salt.as_deref(), Some("line1\nline2\t\"quoted\"\\end"));
    }

    #[test]
    fn salt_priority_order_is_independent_of_field_order() {
        let body = br#"{"extra_body":{"cache_salt":"s4"},"session_id":"s3","prompt_cache_key":"s2","model":"m1"}"#;
        let h = extract_routing_hints(body);
        assert_eq!(h.model.as_deref(), Some("m1"));
        assert_eq!(h.salt.as_deref(), Some("s2"));

        let body2 = br#"{"extra_body":{"nested":{"a":"b"},"cache_salt":"s4"},"model":"m2"}"#;
        let h2 = extract_routing_hints(body2);
        assert_eq!(h2.model.as_deref(), Some("m2"));
        assert_eq!(h2.salt.as_deref(), Some("s4"));
    }

    #[test]
    fn multipart_extracts_model_and_json_never_triggers_multipart_scan() {
        let mp =
            b"--b\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nwhisper-v3\r\n--b--";
        let h = extract_routing_hints(mp);
        assert_eq!(h.model.as_deref(), Some("whisper-v3"));
        assert_eq!(h.salt, None);

        let tricky_json = br#"{"prompt":"name=\"model\"\r\n\r\nfake-model\r\n"}"#;
        assert_eq!(extract_routing_hints(tricky_json).model, None);
    }
}
