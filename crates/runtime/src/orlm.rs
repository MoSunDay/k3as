//! Discovery, checksum verification, and staging of the `orlm` inference
//! binary (TODO **04-1**), symmetrical to [`crate::opencoder`].
//!
//! Strict discovery precedence (first hit wins):
//! 1. `INIT_PRO_ORLM_BIN` — explicit override, used AS-IS. If set to a
//!    missing or non-executable path, fails closed (`OrlmRunnerMissing`) with
//!    NO silent fallback so negative tests stay deterministic.
//! 2. `<data_dir>/bin/orlm` — node-staged managed binary (verifies sibling
//!    `<data_dir>/bin/orlm.sha256` sidecar if present).
//! 3. `/opt/orlm/zig-out/bin/orlm` — node preinstalled binary.
//!
//! Missing/corrupted binaries never crash agent boot: callers surface
//! [`REASON_ORLM_RUNNER_MISSING`] or [`REASON_ORLM_CHECKSUM_MISMATCH`] on
//! `LlmStatus` while keeping the node agent healthy.
#![forbid(unsafe_code)]

use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// Managed `orlm` binary filename under `<data_dir>/bin/`.
pub const ORLM_BIN_NAME: &str = "orlm";
/// Sidecar SHA-256 filename under `<data_dir>/bin/`.
pub const ORLM_SHA256_NAME: &str = "orlm.sha256";
/// Explicit binary override env var (highest precedence).
pub const ENV_ORLM_BIN: &str = "INIT_PRO_ORLM_BIN";
/// Optional expected lowercase SHA-256 hex digest override.
pub const ENV_ORLM_SHA256: &str = "INIT_PRO_ORLM_SHA256";
/// Default preinstalled binary path on inference nodes (e.g. `node03`).
pub const PREINSTALLED_ORLM_BIN: &str = "/opt/orlm/zig-out/bin/orlm";

/// Condition reason when no executable `orlm` binary is found.
pub const REASON_ORLM_RUNNER_MISSING: &str = "OrlmRunnerMissing";
/// Condition reason when the resolved binary's SHA-256 mismatches expectation.
pub const REASON_ORLM_CHECKSUM_MISMATCH: &str = "OrlmChecksumMismatch";

/// Where the resolved `orlm` binary came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrlmSource {
    EnvOverride,
    Staged,
    Preinstalled,
}

/// Verified, executable `orlm` binary ready for `kubelet::llms` launch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrlmBinary {
    pub path: PathBuf,
    pub source: OrlmSource,
    pub sha256: String,
    pub size_bytes: u64,
}

/// Observable non-fatal resolution error mapped onto `LlmStatus.conditions`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrlmResolveError {
    pub reason: &'static str,
    pub message: String,
    pub searched: Vec<PathBuf>,
}

/// Pure ordered candidate list for discovery (no filesystem I/O).
pub fn candidate_paths(
    env_bin: Option<&Path>,
    data_dir: &Path,
    preinstalled: &Path,
) -> Vec<(OrlmSource, PathBuf)> {
    if let Some(p) = env_bin.filter(|p| !p.as_os_str().is_empty()) {
        return vec![(OrlmSource::EnvOverride, p.to_path_buf())];
    }
    vec![
        (OrlmSource::Staged, staged_orlm_path(data_dir)),
        (OrlmSource::Preinstalled, preinstalled.to_path_buf()),
    ]
}

/// Canonical staged path: `<data_dir>/bin/orlm`.
pub fn staged_orlm_path(data_dir: &Path) -> PathBuf {
    data_dir.join("bin").join(ORLM_BIN_NAME)
}

/// Canonical sidecar checksum path: `<data_dir>/bin/orlm.sha256`.
pub fn staged_sha256_path(data_dir: &Path) -> PathBuf {
    data_dir.join("bin").join(ORLM_SHA256_NAME)
}

/// Resolve & fingerprint `orlm` using process env + `data_dir` + default preinstalled path.
pub fn resolve_orlm_binary(data_dir: &Path) -> Result<OrlmBinary, OrlmResolveError> {
    let env_bin = std::env::var_os(ENV_ORLM_BIN).map(PathBuf::from);
    let env_sha = std::env::var(ENV_ORLM_SHA256).ok();
    resolve_orlm_binary_from(
        env_bin.as_deref(),
        env_sha.as_deref(),
        data_dir,
        Path::new(PREINSTALLED_ORLM_BIN),
    )
}

/// Pure-input resolver seam (all inputs explicit for deterministic unit tests).
pub fn resolve_orlm_binary_from(
    env_bin: Option<&Path>,
    expected_sha256: Option<&str>,
    data_dir: &Path,
    preinstalled: &Path,
) -> Result<OrlmBinary, OrlmResolveError> {
    let candidates = candidate_paths(env_bin, data_dir, preinstalled);
    let searched: Vec<PathBuf> = candidates.iter().map(|(_, p)| p.clone()).collect();
    let explicit_sha = expected_sha256
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    for (source, path) in candidates {
        if !is_exec_file(&path) {
            continue;
        }
        let (sha256, size_bytes) = sha256_file(&path).map_err(|e| OrlmResolveError {
            reason: REASON_ORLM_RUNNER_MISSING,
            message: format!("failed to read orlm binary {}: {e}", path.display()),
            searched: searched.clone(),
        })?;

        let expected = match (&explicit_sha, source) {
            (Some(want), _) => Some(want.clone()),
            (None, OrlmSource::Staged) => read_sidecar_sha256(&staged_sha256_path(data_dir))
                .map_err(|msg| OrlmResolveError {
                    reason: REASON_ORLM_CHECKSUM_MISMATCH,
                    message: msg,
                    searched: searched.clone(),
                })?,
            (None, _) => None,
        };
        if let Some(want) = expected {
            if sha256 != want {
                return Err(OrlmResolveError {
                    reason: REASON_ORLM_CHECKSUM_MISMATCH,
                    message: format!(
                        "orlm binary {} sha256 {sha256} != expected {want}",
                        path.display()
                    ),
                    searched,
                });
            }
        }
        return Ok(OrlmBinary {
            path,
            source,
            sha256,
            size_bytes,
        });
    }

    let list: Vec<String> = searched.iter().map(|p| p.display().to_string()).collect();
    Err(OrlmResolveError {
        reason: REASON_ORLM_RUNNER_MISSING,
        message: format!(
            "no executable orlm binary found (searched: {})",
            list.join(", ")
        ),
        searched,
    })
}

/// Atomically stage `src` to `<data_dir>/bin/orlm` (mode `0755`) and write
/// `<data_dir>/bin/orlm.sha256`. Byte-hash idempotent (keeps existing inode
/// when SHA-256 already matches).
pub fn stage_orlm_from(src: &Path, data_dir: &Path) -> Result<OrlmBinary, String> {
    if !is_exec_file(src) {
        return Err(format!(
            "orlm source {} is missing or not executable",
            src.display()
        ));
    }
    let (src_sha, src_len) =
        sha256_file(src).map_err(|e| format!("hash {}: {e}", src.display()))?;
    let dest = staged_orlm_path(data_dir);
    let sidecar = staged_sha256_path(data_dir);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let already_matches = is_exec_file(&dest)
        && sha256_file(&dest)
            .map(|(d_sha, _)| d_sha == src_sha)
            .unwrap_or(false);
    if !already_matches {
        let tmp = dest.with_extension("tmp");
        fs::copy(src, &tmp)
            .map_err(|e| format!("copy {} -> {}: {e}", src.display(), tmp.display()))?;
        let perms = fs::Permissions::from_mode(0o755);
        fs::set_permissions(&tmp, perms).map_err(|e| format!("chmod {}: {e}", tmp.display()))?;
        fs::rename(&tmp, &dest)
            .map_err(|e| format!("rename {} -> {}: {e}", tmp.display(), dest.display()))?;
    }
    let sidecar_body = format!("{src_sha}  {ORLM_BIN_NAME}\n");
    fs::write(&sidecar, sidecar_body).map_err(|e| format!("write {}: {e}", sidecar.display()))?;
    Ok(OrlmBinary {
        path: dest,
        source: OrlmSource::Staged,
        sha256: src_sha,
        size_bytes: src_len,
    })
}

/// Stream-hash a file in 64KiB chunks into lowercase 64-char SHA-256 hex + byte size.
pub fn sha256_file(path: &Path) -> io::Result<(String, u64)> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65_536];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        hex.push_str(&format!("{b:02x}"));
    }
    Ok((hex, total))
}

/// Parse a standard `sha256sum` line (`"<64-hex>  <name>"`) or bare 64-hex string.
pub fn parse_sha256_sidecar(raw: &str) -> Option<String> {
    let token = raw.split_whitespace().next()?.trim();
    if token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(token.to_ascii_lowercase())
    } else {
        None
    }
}

fn read_sidecar_sha256(path: &Path) -> Result<Option<String>, String> {
    if !path.is_file() {
        return Ok(None);
    }
    let raw = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    parse_sha256_sidecar(&raw)
        .map(Some)
        .ok_or_else(|| format!("malformed sha256 sidecar {}", path.display()))
}

fn is_exec_file(p: &Path) -> bool {
    fs::metadata(p)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    fn tmp_dir(tag: &str) -> PathBuf {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "init-pro-orlm-test-{}-{tag}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_exec(path: &Path, body: &[u8]) -> PathBuf {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        path.to_path_buf()
    }

    #[test]
    fn discovery_precedence_env_beats_staged_beats_preinstalled() {
        let data = tmp_dir("prec");
        let pre = write_exec(&data.join("opt/orlm"), b"preinstalled-bin");
        let staged = write_exec(&staged_orlm_path(&data), b"staged-bin");
        let env = write_exec(&data.join("override/orlm"), b"env-bin");

        let r1 = resolve_orlm_binary_from(Some(&env), None, &data, &pre).unwrap();
        assert_eq!(r1.source, OrlmSource::EnvOverride);
        assert_eq!(r1.path, env);

        let r2 = resolve_orlm_binary_from(None, None, &data, &pre).unwrap();
        assert_eq!(r2.source, OrlmSource::Staged);
        assert_eq!(r2.path, staged);

        fs::remove_file(&staged).unwrap();
        let r3 = resolve_orlm_binary_from(None, None, &data, &pre).unwrap();
        assert_eq!(r3.source, OrlmSource::Preinstalled);
        assert_eq!(r3.path, pre);

        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn missing_or_non_executable_returns_orlm_runner_missing_fail_closed() {
        let data = tmp_dir("missing");
        let pre = data.join("opt/orlm");
        // Write a non-executable preinstalled file -> skipped!
        fs::create_dir_all(pre.parent().unwrap()).unwrap();
        fs::write(&pre, b"no-exec").unwrap();
        fs::set_permissions(&pre, fs::Permissions::from_mode(0o644)).unwrap();

        let err = resolve_orlm_binary_from(None, None, &data, &pre).unwrap_err();
        assert_eq!(err.reason, REASON_ORLM_RUNNER_MISSING);
        assert_eq!(err.searched.len(), 2);

        // Explicit env override to missing file fails closed (no fallback to staged).
        write_exec(&staged_orlm_path(&data), b"staged-ok");
        let ghost = data.join("ghost/orlm");
        let err2 = resolve_orlm_binary_from(Some(&ghost), None, &data, &pre).unwrap_err();
        assert_eq!(err2.reason, REASON_ORLM_RUNNER_MISSING);
        assert_eq!(err2.searched, vec![ghost]);

        let _ = fs::remove_dir_all(&data);
    }

    #[test]
    fn stage_is_idempotent_and_sidecar_checksum_enforced() {
        let data = tmp_dir("stage");
        let src = write_exec(&data.join("src/orlm"), b"orlm-v1-payload");
        let staged = stage_orlm_from(&src, &data).unwrap();
        assert_eq!(staged.source, OrlmSource::Staged);
        assert_eq!(staged.sha256.len(), 64);

        let ino = fs::metadata(&staged.path).unwrap().ino();
        let again = stage_orlm_from(&src, &data).unwrap();
        assert_eq!(fs::metadata(&again.path).unwrap().ino(), ino);

        // Sidecar matches -> resolves cleanly.
        let resolved = resolve_orlm_binary_from(None, None, &data, &data.join("none")).unwrap();
        assert_eq!(resolved.sha256, staged.sha256);

        // Corrupt sidecar -> OrlmChecksumMismatch (fail-closed!).
        fs::write(
            staged_sha256_path(&data),
            format!("{}  orlm\n", "0".repeat(64)),
        )
        .unwrap();
        let err = resolve_orlm_binary_from(None, None, &data, &data.join("none")).unwrap_err();
        assert_eq!(err.reason, REASON_ORLM_CHECKSUM_MISMATCH);

        // Explicit expected sha mismatch -> OrlmChecksumMismatch.
        let err2 =
            resolve_orlm_binary_from(Some(&src), Some(&"f".repeat(64)), &data, &data.join("none"))
                .unwrap_err();
        assert_eq!(err2.reason, REASON_ORLM_CHECKSUM_MISMATCH);

        let _ = fs::remove_dir_all(&data);
    }
}
