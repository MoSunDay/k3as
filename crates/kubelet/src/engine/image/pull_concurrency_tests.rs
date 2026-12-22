//! Concurrency, digest deduplication, and benchmark tests for [`super::pull::Puller`] (09-4, B42b).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::cas::ImageStore;
use super::manifest::sha256_digest;
use super::pull::Puller;

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "init-pro-pull-conc-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Spawn a mock OCI registry serving 1 config + `n_unique` raw tar layers
/// (plus `dup_count` repeated layer refs) with optional `blob_delay` per blob.
async fn spawn_mock_oci_registry(
    n_unique: usize,
    dup_count: usize,
    blob_delay: Duration,
) -> (
    std::net::SocketAddr,
    Arc<AtomicUsize>,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let config_bytes = br#"{"architecture":"amd64","os":"linux","config":{}}"#.to_vec();
    let config_digest = sha256_digest(&config_bytes);

    let mut blobs: HashMap<String, Vec<u8>> = HashMap::new();
    blobs.insert(config_digest.clone(), config_bytes.clone());

    let mut layer_descriptors = Vec::new();
    let mut unique_digests = Vec::new();
    for i in 0..n_unique {
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            let data = format!("layer-{i:02}\n");
            let mut hdr = tar::Header::new_gnu();
            hdr.set_size(data.len() as u64);
            hdr.set_mode(0o644);
            hdr.set_cksum();
            builder
                .append_data(&mut hdr, format!("layer-{i:02}.txt"), data.as_bytes())
                .unwrap();
            builder.finish().unwrap();
        }
        let d = sha256_digest(&tar_bytes);
        layer_descriptors.push(serde_json::json!({
            "mediaType": "application/vnd.oci.image.layer.v1.tar",
            "digest": d,
            "size": tar_bytes.len()
        }));
        unique_digests.push(d.clone());
        blobs.insert(d, tar_bytes);
    }
    for dup_idx in 0..dup_count {
        let d = &unique_digests[dup_idx % unique_digests.len()];
        let sz = blobs[d].len();
        layer_descriptors.push(serde_json::json!({
            "mediaType": "application/vnd.oci.image.layer.v1.tar",
            "digest": d,
            "size": sz
        }));
    }

    let manifest_bytes = serde_json::to_vec(&serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {
            "mediaType": "application/vnd.oci.image.config.v1+json",
            "digest": config_digest,
            "size": config_bytes.len()
        },
        "layers": layer_descriptors
    }))
    .unwrap();
    let manifest_digest = sha256_digest(&manifest_bytes);

    let blobs = Arc::new(blobs);
    let manifest_bytes = Arc::new(manifest_bytes);
    let manifest_digest = Arc::new(manifest_digest);
    let blob_hits = Arc::new(AtomicUsize::new(0));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
    let blobs_srv = blobs.clone();
    let man_srv = manifest_bytes.clone();
    let mand_srv = manifest_digest.clone();
    let hits_srv = blob_hits.clone();
    let srv = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                Ok((mut sock, _)) = listener.accept() => {
                    let blobs = blobs_srv.clone();
                    let man = man_srv.clone();
                    let mand = mand_srv.clone();
                    let hits = hits_srv.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let Ok(n) = sock.read(&mut buf).await else { return };
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("");
                        if path.contains("/manifests/") {
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.oci.image.manifest.v1+json\r\nDocker-Content-Digest: {mand}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                man.len()
                            );
                            let _ = sock.write_all(head.as_bytes()).await;
                            let _ = sock.write_all(&man).await;
                        } else if let Some(d) = path.rsplit("/blobs/").next() {
                            hits.fetch_add(1, Ordering::Relaxed);
                            if !blob_delay.is_zero() {
                                tokio::time::sleep(blob_delay).await;
                            }
                            if let Some(body) = blobs.get(d) {
                                let head = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                );
                                let _ = sock.write_all(head.as_bytes()).await;
                                let _ = sock.write_all(body).await;
                            }
                        }
                    });
                }
            }
        }
    });
    (addr, blob_hits, stop_tx, srv)
}

#[tokio::test]
#[ignore = "benchmark; run with --ignored --nocapture"]
async fn bench_image_pull_16_layers() {
    let root = temp_root("bench-pull-16");
    let store = ImageStore::open(&root).unwrap();
    let (addr, blob_hits, stop_tx, srv) =
        spawn_mock_oci_registry(16, 2, Duration::from_millis(20)).await;

    let puller = Puller::new(&addr.to_string(), store);
    let t0 = Instant::now();
    let img = puller.pull("demo/app:v1").await.unwrap();
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let _ = stop_tx.send(());
    let _ = srv.await;

    assert_eq!(img.layers.len(), 18);
    let downloads = blob_hits.load(Ordering::Relaxed);
    let _ = std::fs::remove_dir_all(&root);
    println!(
        "BENCH_JSON: {{\"bench\":\"image_pull_16_layers\",\"layers\":18,\"unique_blobs\":17,\"blob_requests\":{downloads},\"elapsed_ms\":{elapsed_ms:.3}}}"
    );
}

#[tokio::test]
async fn duplicate_layer_digests_download_once() {
    let root = temp_root("dedupe");
    let store = ImageStore::open(&root).unwrap();
    let (addr, blob_hits, stop_tx, srv) =
        spawn_mock_oci_registry(4, 3, Duration::from_millis(5)).await;

    let puller = Puller::new(&addr.to_string(), store);
    let img = puller.pull("demo/dedupe:v1").await.unwrap();
    let _ = stop_tx.send(());
    let _ = srv.await;

    assert_eq!(
        img.layers.len(),
        7,
        "manifest layer order & duplicates preserved"
    );
    assert_eq!(
        blob_hits.load(Ordering::Relaxed),
        5,
        "1 config + 4 unique layers must issue exactly 5 blob GETs"
    );
    let _ = std::fs::remove_dir_all(&root);
}
