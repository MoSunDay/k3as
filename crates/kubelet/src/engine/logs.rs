//! Log path computation (T4.12, Q50): the engine appends CRI text lines
//! to `<log_directory>/<log_path>` — the exact file the kubelet's log
//! reader serves — so this stays in one place for both sides.

use std::path::{Path, PathBuf};

/// The container's CRI log file. `log_directory` comes from the sandbox
/// config (dated dir, T4.6), `log_path` must be a single relative filename so a
/// crafted container name can never escape `log_directory` onto host paths.
pub(crate) fn log_file(log_directory: &str, log_path: &str) -> Result<PathBuf, String> {
    if log_path.is_empty()
        || log_path == "."
        || log_path == ".."
        || log_path
            .bytes()
            .any(|b| b == b'/' || b == b'\\' || b == 0 || b < 0x20 || b == 0x7f)
    {
        return Err(format!(
            "rejected invalid container log_path {log_path:?}: must be a single relative filename"
        ));
    }
    Ok(PathBuf::from(log_directory).join(log_path))
}

/// Parents are created before start (the engine's LogWriter also creates
/// them; doing it here keeps `exec.rs`'s pre-runp mkdir parity).
pub(crate) fn ensure_parents(file: &Path) -> std::io::Result<()> {
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_the_cri_pair() {
        let f = log_file("/var/log/pods/uid/2026-11-17", "web.0.log").unwrap();
        assert_eq!(f, PathBuf::from("/var/log/pods/uid/2026-11-17/web.0.log"));
    }

    #[test]
    fn rejects_traversal_and_absolute_log_paths() {
        for bad in [
            "",
            ".",
            "..",
            "/etc/cron.d/evil.0.log",
            "../../pwn.0.log",
            "a/b.0.log",
        ] {
            assert!(
                log_file("/var/log/pods/uid/2026-11-17", bad).is_err(),
                "must reject {bad:?}"
            );
        }
    }
}
