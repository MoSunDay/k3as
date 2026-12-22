//! Blob upload sessions (Docker Registry HTTP API V2; TODO **T6.3**,
//! decision **Q40**).
//!
//! Three shapes, all hitting the same handlers: monolithic single-POST
//! (`POST .../blobs/uploads/?digest=`), cross-repo mount
//! (`?mount=<digest>&from=<repo>` — trivial against the global CAS),
//! and the resumable POST -> PATCH(+) -> PUT?digest= dance docker and
//! containerd actually perform. Session state is the staging file
//! itself (`uploads/<uuid>`): no in-memory maps, so a server restart
//! simply sweeps the leftovers (gc.rs).

use std::collections::HashMap;
use std::io;
use std::path::Path;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt;
use tokio_stream::StreamExt as _;

use crate::api::{respond, v2_error, RegState, PUSH_SEQ};
use crate::store;
use crate::validate;

/// Hard upper bound on a single staged blob upload (8 GiB).
const MAX_BLOB_UPLOAD_BYTES: u64 = 8 * 1024 * 1024 * 1024;

fn new_uuid() -> String {
    use std::io::Read;
    let mut bytes = [0u8; 16];
    if std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .is_ok()
    {
        let mut out = String::with_capacity(32);
        for b in bytes {
            use std::fmt::Write;
            let _ = write!(&mut out, "{b:02x}");
        }
        return out;
    }
    format!(
        "{}-{:x}",
        crate::now_millis(),
        PUSH_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

fn valid_uuid(u: &str) -> bool {
    !u.is_empty() && u.len() <= 64 && u.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Percent-decode a query component (digests arrive as `sha256%3A...`).
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let h = (b[i + 1] as char).to_digit(16);
            let l = (b[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (h, l) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn query_map(q: Option<&str>) -> HashMap<String, String> {
    let mut m = HashMap::new();
    let Some(q) = q else { return m };
    for pair in q.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        m.insert(percent_decode(k), percent_decode(v));
    }
    m
}

/// Stream a request body onto the end of a staging file; returns the
/// bytes appended (blobs are never buffered whole in memory).
///
/// Failure cleanup (bug fix **B9**): an interrupted or rejected body
/// write removes the partial staging file best-effort before the error
/// is returned, so a failed push leaves nothing behind. Session state IS
/// the staging file, so a dropped client mid-PATCH must not leave an
/// orphan that only the boot sweep (or the hourly sweep in gc.rs) would
/// reclaim.
async fn append_body(body: Body, path: &Path) -> io::Result<u64> {
    append_body_with_limit(body, path, MAX_BLOB_UPLOAD_BYTES).await
}

async fn append_body_with_limit(body: Body, path: &Path, limit: u64) -> io::Result<u64> {
    append_and_hash_with_limit(body, path, limit, false)
        .await
        .map(|(n, _)| n)
}

/// Stream body to `path` while computing SHA-256 in a single pass when the
/// staging file starts empty (`existing == 0`), eliminating the second full
/// disk read on monolithic `POST ?digest=` and single-shot `PUT ?digest=`.
async fn append_and_hash_body(body: Body, path: &Path) -> io::Result<(u64, Option<String>)> {
    append_and_hash_with_limit(body, path, MAX_BLOB_UPLOAD_BYTES, true).await
}

async fn append_and_hash_with_limit(
    body: Body,
    path: &Path,
    limit: u64,
    want_hash: bool,
) -> io::Result<(u64, Option<String>)> {
    match append_chunks_with_limit(body, path, limit, want_hash).await {
        Ok(res) => Ok(res),
        Err(e) => {
            if let Err(cleanup) = tokio::fs::remove_file(path).await {
                tracing::debug!(
                    target: "init-pro",
                    path = %path.display(),
                    error = %cleanup,
                    "registry: partial upload cleanup skipped"
                );
            }
            Err(e)
        }
    }
}

/// The append itself: open (create) the staging file, stream the body up to
/// `limit` total staged bytes, optionally hashing in-flight when `existing == 0`.
async fn append_chunks_with_limit(
    body: Body,
    path: &Path,
    limit: u64,
    want_hash: bool,
) -> io::Result<(u64, Option<String>)> {
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await?;
    let existing = file.metadata().await.map(|m| m.len()).unwrap_or(0);
    let mut hasher = (want_hash && existing == 0).then(Sha256::new);
    let mut stream = body.into_data_stream();
    let mut n = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(io::Error::other)?;
        let next_total = existing
            .saturating_add(n)
            .saturating_add(chunk.len() as u64);
        if next_total > limit {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                format!("blob upload exceeds {limit} byte limit"),
            ));
        }
        if let Some(h) = hasher.as_mut() {
            h.update(&chunk);
        }
        file.write_all(&chunk).await?;
        n += chunk.len() as u64;
    }
    file.flush().await?;
    let digest = hasher.map(|h| format!("sha256:{:x}", h.finalize()));
    Ok((n, digest))
}

fn range_start(v: &str) -> Option<u64> {
    let first = v.trim().split('/').next()?;
    let (a, b) = first.split_once('-')?;
    let start: u64 = a.parse().ok()?;
    let end: u64 = b.parse().ok()?;
    (end >= start).then_some(start)
}

/// Fail closed with `416 RANGE_INVALID` whenever `Content-Range` is present
/// but malformed, non-UTF-8, or misaligned with `cur` (Bug B41).
fn check_content_range(headers: &HeaderMap, cur: u64) -> Option<Response> {
    let raw = headers.get("content-range")?;
    let parsed = raw.to_str().ok().and_then(range_start);
    match parsed {
        Some(start) if start == cur => None,
        Some(start) => Some(respond(
            StatusCode::RANGE_NOT_SATISFIABLE,
            &[("Range", format!("0-{}", cur.saturating_sub(1)))],
            format!(
                "{{\"errors\":[{{\"code\":\"RANGE_INVALID\",\"message\":\"offset {start} does not match current {cur}\"}}]}}"
            ),
        )),
        None => Some(respond(
            StatusCode::RANGE_NOT_SATISFIABLE,
            &[("Range", format!("0-{}", cur.saturating_sub(1)))],
            "{\"errors\":[{\"code\":\"RANGE_INVALID\",\"message\":\"malformed Content-Range header\"}]}",
        )),
    }
}

/// POST `/v2/<name>/blobs/uploads/` — start a session, mount, or
/// complete a monolithic push in one round-trip.
pub(crate) async fn create(st: &RegState, repo: &str, query: Option<&str>, body: Body) -> Response {
    if !validate::valid_repo_name(repo) {
        return v2_error(
            StatusCode::BAD_REQUEST,
            "NAME_INVALID",
            "invalid repository name",
        );
    }
    let q = query_map(query);
    if let Err(e) = store::ensure_uploads(&st.root).await {
        tracing::warn!(target: "init-pro", error = %e, "registry: uploads dir heal failed");
    }
    if let (Some(mount), Some(from)) = (q.get("mount"), q.get("from")) {
        if validate::valid_digest(mount)
            && validate::valid_repo_name(from)
            && store::blob_exists(&st.root, mount).await
        {
            return respond(
                StatusCode::CREATED,
                &[
                    ("Location", format!("/v2/{repo}/blobs/{mount}")),
                    ("Docker-Content-Digest", mount.clone()),
                ],
                "",
            );
        }
        // Mount miss falls through to a normal session (spec-allowed).
    }
    if let Some(digest) = q.get("digest") {
        if !validate::valid_digest(digest) {
            return v2_error(
                StatusCode::BAD_REQUEST,
                "DIGEST_INVALID",
                "malformed digest",
            );
        }
        let uuid = new_uuid();
        let staged = store::upload_file(&st.root, &uuid);
        let streamed_hash = match append_and_hash_body(body, &staged).await {
            Ok((_, h)) => h,
            Err(e) if e.kind() == io::ErrorKind::FileTooLarge => {
                return v2_error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "SIZE_INVALID",
                    "blob upload exceeds maximum allowed size",
                );
            }
            Err(e) => {
                tracing::warn!(target: "init-pro", error = %e, "registry: monolithic upload failed");
                return v2_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "UNKNOWN",
                    "upload staging failed",
                );
            }
        };
        let actual_res = match streamed_hash {
            Some(h) => Ok(h),
            None => store::hash_file(&staged).await,
        };
        return match actual_res {
            Ok(actual) if actual == *digest => {
                match store::commit_blob(&st.root, &staged, digest).await {
                    Ok(()) => respond(
                        StatusCode::CREATED,
                        &[
                            ("Location", format!("/v2/{repo}/blobs/{digest}")),
                            ("Docker-Content-Digest", digest.clone()),
                        ],
                        "",
                    ),
                    Err(_) => v2_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "UNKNOWN",
                        "blob commit failed",
                    ),
                }
            }
            _ => {
                let _ = tokio::fs::remove_file(&staged).await;
                v2_error(
                    StatusCode::BAD_REQUEST,
                    "DIGEST_INVALID",
                    "digest does not match uploaded content",
                )
            }
        };
    }
    let uuid = new_uuid();
    let staged = store::upload_file(&st.root, &uuid);
    if let Err(e) = tokio::fs::File::create(&staged).await {
        tracing::warn!(target: "init-pro", error = %e, "registry: upload session create failed");
        return v2_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "UNKNOWN",
            "upload staging failed",
        );
    }
    respond(
        StatusCode::ACCEPTED,
        &[
            ("Location", format!("/v2/{repo}/blobs/uploads/{uuid}")),
            ("Range", "0-0".to_string()),
            ("Docker-Upload-UUID", uuid),
        ],
        "",
    )
}

async fn current_len(st: &RegState, uuid: &str) -> Option<u64> {
    if !valid_uuid(uuid) {
        return None;
    }
    tokio::fs::metadata(store::upload_file(&st.root, uuid))
        .await
        .ok()
        .map(|m| m.len())
}

/// PATCH `/v2/<name>/blobs/uploads/<uuid>` — append streamed chunks.
pub(crate) async fn patch(st: &RegState, repo: &str, uuid: &str, req: Request) -> Response {
    if !validate::valid_repo_name(repo) {
        return v2_error(
            StatusCode::BAD_REQUEST,
            "NAME_INVALID",
            "invalid repository name",
        );
    }
    let (parts, body) = req.into_parts();
    let Some(cur) = current_len(st, uuid).await else {
        return v2_error(
            StatusCode::NOT_FOUND,
            "BLOB_UPLOAD_UNKNOWN",
            "upload session not found",
        );
    };
    if let Some(resp) = check_content_range(&parts.headers, cur) {
        return resp;
    }
    let staged = store::upload_file(&st.root, uuid);
    match append_body(body, &staged).await {
        Ok(n) => {
            let end = cur + n;
            let range = if end > 0 {
                vec![("Range", format!("0-{}", end - 1))]
            } else {
                vec![]
            };
            let mut headers = range;
            headers.push(("Location", format!("/v2/{repo}/blobs/uploads/{uuid}")));
            headers.push(("Docker-Upload-UUID", uuid.to_string()));
            respond(StatusCode::ACCEPTED, &headers, "")
        }
        Err(e) if e.kind() == io::ErrorKind::FileTooLarge => v2_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "SIZE_INVALID",
            "blob upload exceeds maximum allowed size",
        ),
        Err(e) => {
            tracing::warn!(target: "init-pro", error = %e, "registry: upload append failed");
            v2_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "UNKNOWN",
                "upload append failed",
            )
        }
    }
}

/// PUT `/v2/<name>/blobs/uploads/<uuid>?digest=` — finalize into the CAS.
pub(crate) async fn finish(
    st: &RegState,
    repo: &str,
    uuid: &str,
    query: Option<&str>,
    req: Request,
) -> Response {
    if !validate::valid_repo_name(repo) {
        return v2_error(
            StatusCode::BAD_REQUEST,
            "NAME_INVALID",
            "invalid repository name",
        );
    }
    let q = query_map(query);
    let Some(digest) = q.get("digest") else {
        return v2_error(
            StatusCode::BAD_REQUEST,
            "DIGEST_INVALID",
            "digest query parameter is required",
        );
    };
    if !validate::valid_digest(digest) {
        return v2_error(
            StatusCode::BAD_REQUEST,
            "DIGEST_INVALID",
            "malformed digest",
        );
    }
    let (parts, body) = req.into_parts();
    let Some(cur) = current_len(st, uuid).await else {
        return v2_error(
            StatusCode::NOT_FOUND,
            "BLOB_UPLOAD_UNKNOWN",
            "upload session not found",
        );
    };
    if let Some(resp) = check_content_range(&parts.headers, cur) {
        return resp;
    }
    let staged = store::upload_file(&st.root, uuid);
    let streamed_hash = match append_and_hash_body(body, &staged).await {
        Ok((_, h)) => h,
        Err(e) if e.kind() == io::ErrorKind::FileTooLarge => {
            return v2_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "SIZE_INVALID",
                "blob upload exceeds maximum allowed size",
            );
        }
        Err(e) => {
            tracing::warn!(target: "init-pro", error = %e, "registry: upload finalize append failed");
            return v2_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "UNKNOWN",
                "upload append failed",
            );
        }
    };
    let actual_res = match streamed_hash {
        Some(h) => Ok(h),
        None => store::hash_file(&staged).await,
    };
    match actual_res {
        Ok(actual) if actual == *digest => {
            match store::commit_blob(&st.root, &staged, digest).await {
                Ok(()) => respond(
                    StatusCode::CREATED,
                    &[
                        ("Location", format!("/v2/{repo}/blobs/{digest}")),
                        ("Docker-Content-Digest", digest.clone()),
                    ],
                    "",
                ),
                Err(e) => {
                    tracing::warn!(target: "init-pro", error = %e, "registry: blob commit failed");
                    v2_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "UNKNOWN",
                        "blob commit failed",
                    )
                }
            }
        }
        _ => {
            let _ = tokio::fs::remove_file(&staged).await;
            v2_error(
                StatusCode::BAD_REQUEST,
                "DIGEST_INVALID",
                "digest does not match uploaded content",
            )
        }
    }
}

/// DELETE `/v2/<name>/blobs/uploads/<uuid>` — cancel a session.
pub(crate) async fn cancel(st: &RegState, _repo: &str, uuid: &str) -> Response {
    if current_len(st, uuid).await.is_none() {
        return v2_error(
            StatusCode::NOT_FOUND,
            "BLOB_UPLOAD_UNKNOWN",
            "upload session not found",
        );
    }
    let _ = store::delete_upload(&st.root, uuid).await;
    respond(StatusCode::NO_CONTENT, &[], "")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scratch uploads dir for one test (unique per process+test name).
    async fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "init-pro-registry-uploads-{}-{name}",
            std::process::id()
        ));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        dir
    }

    /// A body whose stream errors after one chunk (the shape a client
    /// disconnect mid-PATCH produces).
    fn broken_body() -> Body {
        let chunks: Vec<Result<axum::body::Bytes, std::io::Error>> = vec![
            Ok(axum::body::Bytes::from_static(b"first-chunk")),
            Err(std::io::Error::other("client disconnected")),
        ];
        Body::from_stream(tokio_stream::iter(chunks))
    }

    /// B9: a failed staging write must leave nothing behind.
    #[tokio::test]
    async fn a_failed_append_removes_the_partial_staging_file() {
        let dir = scratch("failed-append").await;
        let staged = dir.join("upload-1");
        // An earlier chunk of the same session already landed.
        tokio::fs::write(&staged, b"partial").await.unwrap();

        let err = append_body(broken_body(), &staged)
            .await
            .expect_err("a broken body must fail the append");
        assert!(err.to_string().contains("client disconnected"), "{err}");
        assert!(
            !staged.exists(),
            "a failed push must not leave a partial staging file behind"
        );

        // A healthy append still works and keeps the file.
        let ok = dir.join("upload-2");
        let n = append_body(Body::from("hello"), &ok).await.unwrap();
        assert_eq!(n, 5);
        assert!(ok.exists());
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[test]
    fn uuids_and_ranges() {
        assert!(valid_uuid("123-abc"));
        assert!(!valid_uuid(""));
        assert!(!valid_uuid("../etc"));
        assert!(!valid_uuid(&"x".repeat(65)));
        assert_eq!(range_start("0-668"), Some(0));
        assert_eq!(range_start("669-1337/2000"), Some(669));
        assert_eq!(range_start("junk"), None);
    }

    #[test]
    fn query_decoding() {
        let q = query_map(Some("digest=sha256%3Aaa&mount=sha256%3Abb&empty="));
        assert_eq!(q.get("digest").unwrap(), "sha256:aa");
        assert_eq!(q.get("mount").unwrap(), "sha256:bb");
        assert_eq!(q.get("empty").unwrap(), "");
        assert!(query_map(None).is_empty());
    }

    #[tokio::test]
    async fn append_enforces_upload_size_limit_and_cleans_up() {
        let dir = std::env::temp_dir().join(format!("init-pro-reg-limit-{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let staged = dir.join("upload-oversize");
        let err = append_body_with_limit(Body::from("0123456789"), &staged, 4)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::FileTooLarge);
        assert!(!staged.exists(), "oversized upload must be cleaned up");
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[test]
    fn new_uuid_is_unpredictable_and_valid() {
        let a = new_uuid();
        let b = new_uuid();
        assert_ne!(a, b);
        assert!(valid_uuid(&a) && valid_uuid(&b));
        assert_eq!(a.len(), 32);
    }

    #[test]
    fn malformed_content_range_returns_416_fail_closed() {
        assert_eq!(range_start("100-50"), None);
        let mut hdrs = HeaderMap::new();
        hdrs.insert("content-range", "garbage".parse().unwrap());
        let resp = check_content_range(&hdrs, 0).expect("malformed range must fail");
        assert_eq!(resp.status(), StatusCode::RANGE_NOT_SATISFIABLE);

        hdrs.insert("content-range", "10-5".parse().unwrap());
        let resp2 = check_content_range(&hdrs, 10).expect("inverted range must fail");
        assert_eq!(resp2.status(), StatusCode::RANGE_NOT_SATISFIABLE);

        hdrs.insert("content-range", "10-20".parse().unwrap());
        assert!(check_content_range(&hdrs, 10).is_none());
    }

    #[tokio::test]
    async fn single_pass_append_and_hash_matches_file_hash() {
        let dir = scratch("single-pass-hash").await;
        let staged = dir.join("blob-1");
        let payload = b"single-pass-streaming-digest-payload";
        let (n, streamed) = append_and_hash_body(Body::from(&payload[..]), &staged)
            .await
            .unwrap();
        assert_eq!(n, payload.len() as u64);
        let expected = store::hash_file(&staged).await.unwrap();
        assert_eq!(streamed.as_deref(), Some(expected.as_str()));

        let (n2, streamed2) = append_and_hash_body(Body::from(&b"-tail"[..]), &staged)
            .await
            .unwrap();
        assert_eq!(n2, 5);
        assert_eq!(streamed2, None);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
