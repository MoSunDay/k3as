//! Server-side kubeconfig writer (`--write-kubeconfig` / `<data-dir>/server/kubeconfig.yaml`).
//!
//! Writes a standard Kubernetes v1 kubeconfig with `0600` permissions so
//! `init-pro kubectl --kubeconfig <path>` (or `KUBECONFIG=...`) works out of
//! the box against both cleartext h2c and `--tls-san` + `--token-file` servers.
#![forbid(unsafe_code)]

use std::io::{self, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

/// Default server kubeconfig path under `<data-dir>`.
pub(crate) fn default_kubeconfig_path(data_dir: &Path) -> PathBuf {
    data_dir.join("server").join("kubeconfig.yaml")
}

/// Convert a bind `SocketAddr` into a dialable client URL (wildcards map to loopback).
pub(crate) fn client_server_url(addr: SocketAddr, use_tls: bool) -> String {
    let scheme = if use_tls { "https" } else { "http" };
    let host = match addr.ip() {
        IpAddr::V4(v4) if v4.is_unspecified() => "127.0.0.1".to_string(),
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) if v6.is_unspecified() => "[::1]".to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    };
    format!("{scheme}://{host}:{}", addr.port())
}

/// Extract the first static bearer token from a k3s/k8s token CSV file (`token,user,uid,...`).
pub(crate) fn first_token_from_csv(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let token = trimmed.split(',').next()?.trim();
        if !token.is_empty() {
            return Some(token.to_string());
        }
    }
    None
}

/// Pure YAML renderer for the generated kubeconfig.
pub(crate) fn render_kubeconfig_yaml(
    server_url: &str,
    ca_path: Option<&Path>,
    token: Option<&str>,
) -> String {
    let mut out = String::new();
    out.push_str("apiVersion: v1\n");
    out.push_str("kind: Config\n");
    out.push_str("clusters:\n");
    out.push_str("- name: default\n");
    out.push_str("  cluster:\n");
    if let Some(ca) = ca_path {
        out.push_str(&format!("    certificate-authority: {}\n", ca.display()));
    }
    out.push_str(&format!("    server: {server_url}\n"));
    out.push_str("contexts:\n");
    out.push_str("- name: default\n");
    out.push_str("  context:\n");
    out.push_str("    cluster: default\n");
    out.push_str("    user: default\n");
    out.push_str("current-context: default\n");
    out.push_str("users:\n");
    out.push_str("- name: default\n");
    out.push_str("  user:");
    if let Some(tok) = token.filter(|t| !t.is_empty()) {
        out.push_str(&format!("\n    token: {tok}\n"));
    } else {
        out.push_str(" {}\n");
    }
    out
}

/// Write the kubeconfig to `dest` with `0600` permissions (creating parent dirs).
pub(crate) fn write_server_kubeconfig(
    dest: &Path,
    addr: SocketAddr,
    ca_path: Option<&Path>,
    token_file: Option<&Path>,
) -> io::Result<()> {
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let url = client_server_url(addr, ca_path.is_some());
    let token = token_file.and_then(first_token_from_csv);
    let yaml = render_kubeconfig_yaml(&url, ca_path, token.as_deref());

    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(dest)?;
        f.write_all(yaml.as_bytes())?;
        f.sync_all()?;
        std::fs::set_permissions(dest, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(dest, yaml)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_bind_maps_to_loopback_client_url() {
        assert_eq!(
            client_server_url("0.0.0.0:6443".parse().unwrap(), false),
            "http://127.0.0.1:6443"
        );
        assert_eq!(
            client_server_url("192.0.2.10:6443".parse().unwrap(), true),
            "https://192.0.2.10:6443"
        );
    }

    #[test]
    fn writes_0600_kubeconfig_with_ca_and_token() {
        let dir = std::env::temp_dir().join(format!(
            "k3as-kc-write-{}-{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let tok_file = dir.join("tokens.csv");
        std::fs::write(&tok_file, "# comment\nmy-test-tok,admin,1,system:masters\n").unwrap();
        let ca_file = dir.join("ca.crt");
        std::fs::write(&ca_file, "FAKE-CA").unwrap();
        let out = dir.join("kubeconfig.yaml");

        write_server_kubeconfig(
            &out,
            "0.0.0.0:6443".parse().unwrap(),
            Some(&ca_file),
            Some(&tok_file),
        )
        .unwrap();

        let body = std::fs::read_to_string(&out).unwrap();
        assert!(body.contains("server: https://127.0.0.1:6443"));
        assert!(body.contains(&format!("certificate-authority: {}", ca_file.display())));
        assert!(body.contains("token: my-test-tok"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&out).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
