//! Pure static file routing, MIME, HTTP Range 206, gzip, and security guards.
#![forbid(unsafe_code)]

use std::io::Write;
use std::path::{Component, Path, PathBuf};

use axum::body::Body;
use axum::http::header::{
    ACCEPT_RANGES, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE,
    VARY,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use flate2::write::GzEncoder;
use flate2::Compression;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

const MAX_GZIP_BYTES: u64 = 48 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct MountRule {
    pub prefix: String,
    pub root: PathBuf,
    pub cache_control: String,
}

#[derive(Clone, Debug)]
pub struct StaticConfig {
    pub mounts: Vec<MountRule>,
    pub allow_symlink_roots: Vec<PathBuf>,
    pub spa_fallback: Option<PathBuf>,
    pub deny_exts_404: Vec<String>,
    pub health_path: String,
}

pub fn sort_mounts(mut mounts: Vec<MountRule>) -> Vec<MountRule> {
    mounts.sort_by(|a, b| b.prefix.len().cmp(&a.prefix.len()).then_with(|| a.prefix.cmp(&b.prefix)));
    mounts
}

pub fn mime_for(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase().as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "wasm" => "application/wasm",
        "json" => "application/json; charset=utf-8",
        "xml" => "application/xml; charset=utf-8",
        "swf" => "application/x-shockwave-flash",
        "ttf" => "font/ttf",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        "txt" | "md" => "text/plain; charset=utf-8",
        "pck" | "bin" | "dat" | "nx" => "application/octet-stream",
        _ => "application/octet-stream",
    }
}

pub fn is_compressible(mime: &str) -> bool {
    matches!(
        mime,
        "text/html; charset=utf-8"
            | "text/css; charset=utf-8"
            | "application/javascript; charset=utf-8"
            | "application/wasm"
            | "application/json; charset=utf-8"
            | "application/xml; charset=utf-8"
            | "image/svg+xml"
            | "font/ttf"
            | "text/plain; charset=utf-8"
    )
}

pub fn sanitize_rel(raw_path: &str) -> Result<PathBuf, StatusCode> {
    if raw_path.contains('\0') || raw_path.contains('\\') {
        return Err(StatusCode::FORBIDDEN);
    }
    let mut rel = PathBuf::new();
    for comp in Path::new(raw_path.trim_start_matches('/')).components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if s.starts_with('.') && s != ".well-known" {
                    return Err(StatusCode::FORBIDDEN);
                }
                rel.push(seg);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(StatusCode::FORBIDDEN);
            }
        }
    }
    Ok(rel)
}

pub fn match_mount<'a>(mounts: &'a [MountRule], path: &str) -> Option<(&'a MountRule, String)> {
    for m in mounts {
        if m.prefix == "/" {
            return Some((m, path.to_string()));
        }
        if path == m.prefix {
            return Some((m, String::new()));
        }
        if let Some(rest) = path.strip_prefix(&m.prefix) {
            if rest.starts_with('/') {
                return Some((m, rest.to_string()));
            }
        }
    }
    None
}

pub fn parse_range(hdr: &str, total: u64) -> Option<Result<(u64, u64), ()>> {
    let spec = hdr.strip_prefix("bytes=")?.split(',').next()?.trim();
    let (s, e) = spec.split_once('-')?;
    if total == 0 {
        return Some(Err(()));
    }
    if s.is_empty() {
        let suffix: u64 = e.parse().ok()?;
        if suffix == 0 {
            return Some(Err(()));
        }
        let start = total.saturating_sub(suffix);
        return Some(Ok((start, total - 1)));
    }
    let start: u64 = s.parse().ok()?;
    if start >= total {
        return Some(Err(()));
    }
    let end = if e.is_empty() {
        total - 1
    } else {
        e.parse::<u64>().ok()?.min(total - 1)
    };
    if end < start {
        return Some(Err(()));
    }
    Some(Ok((start, end)))
}

fn plain(status: StatusCode, msg: &'static str) -> Response {
    Response::builder().status(status).body(Body::from(msg)).unwrap()
}

pub async fn handle_request(cfg: &StaticConfig, method: &Method, raw_path: &str, headers: &HeaderMap) -> Response {
    if raw_path == cfg.health_path {
        return plain(StatusCode::OK, "ok\n");
    }
    if method != Method::GET && method != Method::HEAD {
        return plain(StatusCode::METHOD_NOT_ALLOWED, "method not allowed\n");
    }
    let lower = raw_path.to_ascii_lowercase();
    if cfg.deny_exts_404.iter().any(|ext| lower.ends_with(ext)) {
        return plain(StatusCode::NOT_FOUND, "not found\n");
    }
    let Some((mount, rest)) = match_mount(&cfg.mounts, raw_path) else {
        return plain(StatusCode::NOT_FOUND, "not found\n");
    };
    let rel = match sanitize_rel(&rest) {
        Ok(r) => r,
        Err(code) => return plain(code, "forbidden\n"),
    };
    let mut candidate = mount.root.join(&rel);
    if tokio::fs::metadata(&candidate).await.map(|m| m.is_dir()).unwrap_or(false) {
        candidate = candidate.join("index.html");
    }
    let resolved = match tokio::fs::canonicalize(&candidate).await {
        Ok(p)
            if p.starts_with(&mount.root)
                || cfg.allow_symlink_roots.iter().any(|r| p.starts_with(r)) =>
        {
            p
        }
        _ => {
            if mount.prefix == "/" {
                if let Some(fb) = &cfg.spa_fallback {
                    if tokio::fs::metadata(fb).await.map(|m| m.is_file()).unwrap_or(false) {
                        return serve_file(fb, "no-cache", method, headers).await;
                    }
                }
            }
            return plain(StatusCode::NOT_FOUND, "not found\n");
        }
    };
    serve_file(&resolved, &mount.cache_control, method, headers).await
}

async fn serve_file(path: &Path, cache_control: &str, method: &Method, headers: &HeaderMap) -> Response {
    let Ok(meta) = tokio::fs::metadata(path).await else {
        return plain(StatusCode::NOT_FOUND, "not found\n");
    };
    if !meta.is_file() {
        return plain(StatusCode::NOT_FOUND, "not found\n");
    }
    let total = meta.len();
    let mime = mime_for(path);
    let range_hdr = headers.get("range").and_then(|v| v.to_str().ok());

    if let Some(rh) = range_hdr {
        if let Some(parsed) = parse_range(rh, total) {
            return match parsed {
                Err(()) => Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(CONTENT_RANGE, format!("bytes */{total}"))
                    .body(Body::empty())
                    .unwrap(),
                Ok((start, end)) => {
                    let len = end - start + 1;
                    let body = if method == Method::HEAD {
                        Body::empty()
                    } else {
                        let Ok(mut f) = tokio::fs::File::open(path).await else {
                            return plain(StatusCode::INTERNAL_SERVER_ERROR, "io error\n");
                        };
                        if f.seek(std::io::SeekFrom::Start(start)).await.is_err() {
                            return plain(StatusCode::INTERNAL_SERVER_ERROR, "seek error\n");
                        }
                        Body::from_stream(ReaderStream::with_capacity(f.take(len), 64 * 1024))
                    };
                    Response::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(CONTENT_TYPE, mime)
                        .header(ACCEPT_RANGES, "bytes")
                        .header(CONTENT_RANGE, format!("bytes {start}-{end}/{total}"))
                        .header(CONTENT_LENGTH, len.to_string())
                        .header(CACHE_CONTROL, cache_control)
                        .body(body)
                        .unwrap()
                }
            };
        }
    }

    let wants_gzip = headers
        .get("accept-encoding")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("gzip"))
        && is_compressible(mime)
        && total >= 1024
        && total <= MAX_GZIP_BYTES;

    if method == Method::HEAD {
        let mut b = Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, mime)
            .header(ACCEPT_RANGES, "bytes")
            .header(CONTENT_LENGTH, total.to_string())
            .header(CACHE_CONTROL, cache_control);
        if is_compressible(mime) {
            b = b.header(VARY, "Accept-Encoding");
        }
        return b.body(Body::empty()).unwrap();
    }

    if wants_gzip {
        let Ok(bytes) = tokio::fs::read(path).await else {
            return plain(StatusCode::INTERNAL_SERVER_ERROR, "read error\n");
        };
        match tokio::task::spawn_blocking(move || {
            let mut enc = GzEncoder::new(Vec::new(), Compression::new(5));
            if enc.write_all(&bytes).is_ok() {
                if let Ok(gz) = enc.finish() {
                    return Ok(gz);
                }
            }
            Err(bytes)
        })
        .await
        {
            Ok(Ok(gz)) => {
                let mut resp = Response::builder()
                    .status(StatusCode::OK)
                    .header(CONTENT_TYPE, mime)
                    .header(CONTENT_ENCODING, "gzip")
                    .header(VARY, "Accept-Encoding")
                    .header(CONTENT_LENGTH, gz.len().to_string())
                    .header(CACHE_CONTROL, cache_control)
                    .body(Body::from(gz))
                    .unwrap();
                resp.headers_mut().insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
                return resp;
            }
            Ok(Err(raw)) => {
                return Response::builder()
                    .status(StatusCode::OK)
                    .header(CONTENT_TYPE, mime)
                    .header(ACCEPT_RANGES, "bytes")
                    .header(CONTENT_LENGTH, raw.len().to_string())
                    .header(CACHE_CONTROL, cache_control)
                    .body(Body::from(raw))
                    .unwrap();
            }
            Err(_) => return plain(StatusCode::INTERNAL_SERVER_ERROR, "compress error
"),
        }
    }
    let Ok(file) = tokio::fs::File::open(path).await else {
        return plain(StatusCode::INTERNAL_SERVER_ERROR, "open error\n");
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, mime)
        .header(ACCEPT_RANGES, "bytes")
        .header(CONTENT_LENGTH, total.to_string())
        .header(CACHE_CONTROL, cache_control)
        .body(Body::from_stream(ReaderStream::with_capacity(file, 64 * 1024)))
        .unwrap()
}
