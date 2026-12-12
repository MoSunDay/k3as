//! Pure-functional static asset server for k3as games behind openrusty Router (TODO 07-4).
#![forbid(unsafe_code)]

mod serve;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, Method, Uri};
use axum::response::Response;
use axum::Router;
use tokio::net::TcpListener;

use crate::serve::{handle_request, sort_mounts, MountRule, StaticConfig};

fn parse_args() -> Result<(SocketAddr, StaticConfig), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut listen = "0.0.0.0:18084".to_string();
    let mut mounts = Vec::new();
    let mut allow_symlink_roots = Vec::new();
    let mut spa_fallback: Option<PathBuf> = None;
    let mut deny_exts_404 = Vec::new();
    let mut health_path = "/healthz".to_string();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--listen" => {
                i += 1;
                listen = args.get(i).ok_or("--listen requires value")?.clone();
            }
            "--mount" => {
                i += 1;
                let spec = args.get(i).ok_or("--mount requires prefix=dir[|cache]")?;
                let (prefix_raw, rest) = spec.split_once('=').ok_or("mount missing '='")?;
                let (dir_raw, cache) = match rest.split_once('|') {
                    Some((d, c)) => (d, c.to_string()),
                    None => (rest, "public, max-age=3600".to_string()),
                };
                let prefix = if prefix_raw == "/" {
                    "/".to_string()
                } else {
                    prefix_raw.trim_end_matches('/').to_string()
                };
                let root = std::fs::canonicalize(dir_raw)
                    .map_err(|e| format!("cannot canonicalize mount root {dir_raw}: {e}"))?;
                mounts.push(MountRule { prefix, root, cache_control: cache });
            }
            "--allow-symlink-root" => {
                i += 1;
                let p = args.get(i).ok_or("--allow-symlink-root requires path")?;
                allow_symlink_roots.push(
                    std::fs::canonicalize(p)
                        .map_err(|e| format!("cannot canonicalize symlink root {p}: {e}"))?,
                );
            }
            "--spa-fallback" => {
                i += 1;
                let p = args.get(i).ok_or("--spa-fallback requires path")?;
                spa_fallback = Some(
                    std::fs::canonicalize(p)
                        .map_err(|e| format!("cannot canonicalize spa-fallback {p}: {e}"))?,
                );
            }
            "--deny-ext-404" => {
                i += 1;
                let ext = args.get(i).ok_or("--deny-ext-404 requires extension")?;
                deny_exts_404.push(ext.to_ascii_lowercase());
            }
            "--health-path" => {
                i += 1;
                health_path = args.get(i).ok_or("--health-path requires path")?.clone();
            }
            "--version" => {
                println!("k3as-game-static 0.1.0");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
        i += 1;
    }

    let addr: SocketAddr = listen.parse().map_err(|e| format!("invalid --listen {listen}: {e}"))?;
    if mounts.is_empty() {
        return Err("at least one --mount prefix=dir is required".into());
    }
    Ok((
        addr,
        StaticConfig {
            mounts: sort_mounts(mounts),
            allow_symlink_roots,
            spa_fallback,
            deny_exts_404,
            health_path,
        },
    ))
}

async fn fallback_handler(
    State(cfg): State<Arc<StaticConfig>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    handle_request(&cfg, &method, uri.path(), &headers).await
}

#[tokio::main]
async fn main() {
    let (addr, cfg) = match parse_args() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("k3as-game-static error: {e}");
            std::process::exit(2);
        }
    };
    let app = Router::new().fallback(fallback_handler).with_state(Arc::new(cfg));
    let listener = TcpListener::bind(addr).await.expect("bind k3as-game-static");
    eprintln!("k3as-game-static listening on http://{addr}");
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .expect("serve k3as-game-static");
}

#[cfg(test)]
mod tests {
    use super::serve::*;
    use std::path::Path;

    #[test]
    fn longest_prefix_and_range_and_traversal_behave() {
        let mounts = sort_mounts(vec![
            MountRule { prefix: "/".into(), root: "/a".into(), cache_control: "no-cache".into() },
            MountRule { prefix: "/qj".into(), root: "/b".into(), cache_control: "max-age=60".into() },
            MountRule { prefix: "/qj/fonts".into(), root: "/c".into(), cache_control: "immutable".into() },
        ]);
        let (m, rest) = match_mount(&mounts, "/qj/fonts/a.ttf").unwrap();
        assert_eq!(m.prefix, "/qj/fonts");
        assert_eq!(rest, "/a.ttf");
        assert_eq!(mime_for(Path::new("ruffle.wasm")), "application/wasm");
        assert_eq!(parse_range("bytes=0-15", 100), Some(Ok((0, 15))));
        assert!(sanitize_rel("/../etc/passwd").is_err());
        assert!(sanitize_rel("/.env").is_err());
    }
}
