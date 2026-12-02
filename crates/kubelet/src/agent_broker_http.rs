//! T7.7 D8 (Q63): HTTP response-body decoding for the node-side provider
//! broker's loopback upstream leg — `Transfer-Encoding: chunked` bodies are
//! de-chunked before the JSON/text interpretation (OpenAI-compatible servers
//! may chunk even non-streaming replies). Pure functions, no I/O; split from
//! `agent_broker.rs` to respect the file-size budget.

/// `head` = the response head up to (not including) the blank line;
/// `raw` = everything after it (read to EOF, `Connection: close`).
/// Chunked bodies are decoded; anything else passes through verbatim.
pub fn decode_response_body(head: &str, raw: &[u8]) -> Result<Vec<u8>, String> {
    if is_chunked(head) {
        dechunk(raw)
    } else {
        Ok(raw.to_vec())
    }
}

/// Case-insensitive `Transfer-Encoding: … chunked …` detection.
fn is_chunked(head: &str) -> bool {
    head.lines()
        .skip(1) // status line
        .filter_map(|l| l.split_once(':'))
        .any(|(name, value)| {
            name.trim().eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
        })
}

/// RFC 9112 chunked decoding of a COMPLETE body (the broker reads the
/// upstream to EOF, so the terminating zero-size chunk is always present).
/// Chunk extensions (`;ext=1`) and trailers are ignored; a malformed size,
/// a truncated chunk or a missing chunk terminator is an error. Line
/// endings are lenient about a bare LF (as browsers are) — the body is
/// read to EOF on a `Connection: close` leg, so no leniency can ever
/// desynchronize a following message.
pub fn dechunk(raw: &[u8]) -> Result<Vec<u8>, String> {
    const BAD: &str = "upstream unavailable: malformed chunked body";
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let eol = raw[pos..]
            .iter()
            .position(|b| *b == b'\n')
            .map(|i| pos + i)
            .ok_or_else(|| BAD.to_string())?;
        let line = std::str::from_utf8(&raw[pos..eol]).map_err(|_| BAD.to_string())?;
        let line = line.strip_suffix('\r').unwrap_or(line);
        let size_text = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16).map_err(|_| BAD.to_string())?;
        pos = eol + 1;
        if size == 0 {
            return Ok(out); // trailers follow; nothing else to decode
        }
        let end = pos
            .checked_add(size)
            .filter(|e| *e <= raw.len())
            .ok_or_else(|| BAD.to_string())?;
        out.extend_from_slice(&raw[pos..end]);
        pos = end;
        // Chunk terminator: CRLF (lenient about a bare LF).
        if raw[pos..].starts_with(b"\r\n") {
            pos += 2;
        } else if raw[pos..].starts_with(b"\n") {
            pos += 1;
        } else {
            return Err(BAD.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(parts: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for p in parts {
            out.extend_from_slice(format!("{:x}\r\n{}\r\n", p.len(), p).as_bytes());
        }
        out.extend_from_slice(b"0\r\n\r\n");
        out
    }

    #[test]
    fn chunked_bodies_are_stitched_in_order() {
        let json = "{\"echo\":\"hi\"}";
        assert_eq!(dechunk(&body(&[json])).unwrap(), json.as_bytes().to_vec());
        // Multiple chunks concatenate in order (split mid-token).
        assert_eq!(
            dechunk(&body(&["{\"echo\":", "\"hi\"}"])).unwrap(),
            json.as_bytes().to_vec()
        );
        // Extension + trailers are ignored.
        let mut ext = b"4;foo=bar\r\nabcd\r\n".to_vec();
        ext.extend_from_slice(b"0\r\nX-Trailer: 1\r\n\r\n");
        assert_eq!(dechunk(&ext).unwrap(), b"abcd".to_vec());
        // A bare-LF chunk terminator is accepted (lenient servers).
        assert_eq!(dechunk(b"2\nhi\n0\n\n").unwrap(), b"hi".to_vec());
    }

    #[test]
    fn malformed_or_truncated_chunked_bodies_are_errors() {
        for raw in [
            &b"zz\r\nabcd\r\n0\r\n\r\n"[..], // bad hex size
            b"20\r\nabcd\r\n0\r\n\r\n",      // size beyond the buffer
            b"4\r\nabcdX0\r\n\r\n",          // missing chunk terminator
            b"4\r\nabcd",                    // truncated (no terminator, no end)
            b"4",                            // no size line terminator
        ] {
            assert!(dechunk(raw).is_err(), "{raw:?} must be rejected");
        }
        // The empty body is NOT a valid chunked stream (no zero chunk).
        assert!(dechunk(b"").is_err());
        // A lone terminating chunk is valid and decodes to nothing.
        assert_eq!(dechunk(b"0\r\n\r\n").unwrap(), b"");
    }

    #[test]
    fn transfer_encoding_detection_is_case_insensitive() {
        let ok =
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n";
        assert!(is_chunked(ok));
        assert!(is_chunked(
            "HTTP/1.1 200 OK\r\ntransfer-encoding: Chunked\r\n"
        ));
        assert!(!is_chunked("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n"));
        assert!(!is_chunked(
            "HTTP/1.1 200 OK\r\nX-Transfer-Encoding: chunked\r\n"
        ));
        // The status line is never mistaken for a header.
        assert!(!is_chunked("HTTP/1.1 200 transfer-encoding: chunked\r\n"));
    }

    #[test]
    fn decode_routes_chunked_and_passthrough_bodies() {
        let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n";
        let decoded = decode_response_body(chunked, &body(&["{\"a\":1}"])).unwrap();
        assert_eq!(decoded, b"{\"a\":1}".to_vec());
        let plain = "HTTP/1.1 200 OK\r\nContent-Length: 7\r\n";
        let passthrough = decode_response_body(plain, b"{\"a\":1}").unwrap();
        assert_eq!(passthrough, b"{\"a\":1}".to_vec());
        // Binary-ish bytes (SSE text, invalid UTF-8) survive verbatim.
        let raw = [0xff, 0xfe, b'\n'];
        assert_eq!(decode_response_body(plain, &raw).unwrap(), raw.to_vec());
        assert!(decode_response_body(chunked, b"garbage").is_err());
    }
}
