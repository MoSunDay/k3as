//! `argv[0]` multicall dispatch — k3s `bin/k3s` parity (TODO **T0.1**).
//!
//! k3s selects behavior from the invoked program name; init-pro does the same.
//! One binary is deployed under many names (symlinks / hard links / copies),
//! and the basename of `argv[0]` decides what to run.
#![forbid(unsafe_code)]

use std::path::Path;

/// Behavior selected from `argv[0]`'s basename.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    /// `init-pro` itself (top-level CLI driver).
    InitPro,
    Server,
    Agent,
    /// Bundled-peer aliases (external CLIs) — Phase 1 stubs.
    Kubectl,
    Ctr,
    Crictl,
    Containerd,
    Etcd,
    /// Embedded `flannel` CNI meta-plugin (T4.3 Scope A, Q34): invoked by
    /// containerd through the `<runtime>/aux/flannel` symlink; NOT a
    /// bundled-peer stub, it has a real in-repo implementation.
    Flannel,
    /// Internal built-in container engine (T4.11, Q48). The daemon re-execs
    /// this alias as a strictly single-threaded process; deliberately not a
    /// documented user verb and not a bundled-peer stub.
    Engine,
}

impl Action {
    /// Canonical name of an action (used for reexec + messages).
    pub const fn as_str(self) -> &'static str {
        match self {
            Action::InitPro => "init-pro",
            Action::Server => "server",
            Action::Agent => "agent",
            Action::Kubectl => "kubectl",
            Action::Ctr => "ctr",
            Action::Crictl => "crictl",
            Action::Containerd => "containerd",
            Action::Etcd => "etcd",
            Action::Flannel => "flannel",
            Action::Engine => "engine",
        }
    }

    /// True for bundled-peer CLI aliases (external CLIs). kubectl has had a
    /// real in-repo implementation since T3.1b but is still resolved — and
    /// classified — as a peer alias; the rest remain stubs. `flannel` is
    /// deliberately NOT external: containerd execs it through the staged
    /// symlink and it must reach the embedded CNI plugin, never the stub.
    pub const fn is_external(self) -> bool {
        matches!(
            self,
            Action::Kubectl | Action::Ctr | Action::Crictl | Action::Containerd | Action::Etcd
        )
    }
}

/// Alias table: `argv[0]` basename -> [`Action`].
///
/// Mirrors k3s's external-CLI set (`crictl`, `ctr`, `kubectl`) plus its own
/// `server`/`agent` verbs, and adds init-pro's internal names.
pub const ALIASES: &[(&str, Action)] = &[
    ("init-pro", Action::InitPro),
    ("init-pro-server", Action::Server),
    ("init-pro-agent", Action::Agent),
    ("k3as", Action::InitPro),
    ("k3as-server", Action::Server),
    ("k3as-agent", Action::Agent),
    ("server", Action::Server),
    ("agent", Action::Agent),
    ("kubectl", Action::Kubectl),
    ("ctr", Action::Ctr),
    ("crictl", Action::Crictl),
    ("containerd", Action::Containerd),
    ("etcd", Action::Etcd),
    // T4.3 Scope A (Q34): the flannel CNI meta-plugin ships as an alias of
    // this same binary (Q1); runtime::stage symlinks <runtime>/aux/flannel.
    ("flannel", Action::Flannel),
    // T4.11 (Q48): internal engine process, re-exec'd by the daemon. Not a
    // peer stub: it has a real in-repo implementation behind this alias.
    ("engine", Action::Engine),
];

/// Lowercased, extension-less basename of an `argv[0]`.
pub fn argv0_basename(argv0: &str) -> String {
    Path::new(argv0)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(argv0)
        .to_lowercase()
}

/// Resolve an `argv[0]` (or explicit alias name) to an [`Action`].
pub fn resolve(argv0: &str) -> Option<Action> {
    let name = argv0_basename(argv0);
    ALIASES.iter().find(|(a, _)| *a == name).map(|(_, a)| *a)
}

/// Does this raw arg vector ask for help? (`-h` / `--help` / `help`)
pub fn wants_help<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    args.into_iter()
        .any(|a| matches!(a.as_ref(), "-h" | "--help" | "help"))
}

/// Staged-peer lookup (T4.1, Q24): bundled runtime binaries live k3s-style
/// under `<data-dir>/agent/containerd/<name>`. The data dir resolves from
/// `INIT_PRO_DATA_DIR` (CLI `--data-dir` is not parsed on the peer path —
/// peers take raw passthrough args, mirroring k3s).
pub fn staged_peer_in(data_dir: &Path, name: &str) -> Option<std::path::PathBuf> {
    let p = data_dir.join("agent").join("containerd").join(name);
    p.is_file().then_some(p)
}

/// The data dir used to locate staged peers: env override, else default.
fn peer_data_dir() -> std::path::PathBuf {
    std::env::var_os("INIT_PRO_DATA_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/var/lib/init-pro"))
}

/// T4.12 (Q51): the agent records its boot engine selection under
/// `<data_dir>/run/engine/mode`; `builtin` means the node runs the
/// built-in engine and no containerd/CRI socket exists.
fn engine_mode_is_builtin(data_dir: &Path) -> bool {
    std::fs::read_to_string(data_dir.join("run").join("engine").join("mode"))
        .map(|m| m.trim() == "builtin")
        .unwrap_or(false)
}

/// The agent's containerd/CRI socket under a data dir (matches the layout
/// `runtime::AgentRuntimePaths` renders — T4.1/Q25; kept duplicated here so
/// the multicall crate stays dependency-free).
pub fn containerd_socket_path(data_dir: &Path) -> std::path::PathBuf {
    data_dir
        .join("run")
        .join("containerd")
        .join("containerd.sock")
}

/// Prepend `--runtime-endpoint unix://<sock>` for a staged `crictl` unless
/// the caller already supplied one (`--runtime-endpoint`, `-r` or the `=`
/// form) or asked for help. Pure; unit-tested.
pub fn crictl_endpoint_args(args: &[String], data_dir: &Path) -> Vec<String> {
    if wants_help(args.iter())
        || args
            .iter()
            .any(|a| a == "--runtime-endpoint" || a == "-r" || a.starts_with("--runtime-endpoint="))
    {
        return args.to_vec();
    }
    let mut out = vec![
        "--runtime-endpoint".to_string(),
        format!("unix://{}", containerd_socket_path(data_dir).display()),
    ];
    out.extend_from_slice(args);
    out
}

/// Prepend `--address <sock>` for a staged `ctr` unless the caller already
/// supplied one (`--address`, `-a` or the `=` form) or asked for help.
pub fn ctr_address_args(args: &[String], data_dir: &Path) -> Vec<String> {
    if wants_help(args.iter())
        || args
            .iter()
            .any(|a| a == "--address" || a == "-a" || a.starts_with("--address="))
    {
        return args.to_vec();
    }
    let mut out = vec![
        "--address".to_string(),
        containerd_socket_path(data_dir).display().to_string(),
    ];
    out.extend_from_slice(args);
    out
}

/// Handle a bundled-peer alias invocation.
///
/// `kubectl` left this path in T3.1b — it now has a real in-repo
/// implementation (`rollout status` over plain HTTP, Q21) and is dispatched
/// before the stub in `init-pro`'s main. `containerd`, `ctr` and `crictl`
/// re-exec the staged binary when present (T4.1, Q24/Q25); crictl/ctr get
/// the agent socket injected unless the caller supplies their own endpoint
/// (Q1 symlink deployment parity). The remaining aliases stay stubs until
/// the bundling pipeline (T0.2/T0.4) embeds them — they answer `--help`
/// with exit-success so the multicall contract holds, and reject anything
/// else with a clear not-yet-implemented error.
pub fn external_stub(action: Action, args: &[String]) -> std::process::ExitCode {
    if matches!(action, Action::Containerd | Action::Ctr | Action::Crictl) {
        let name = action.as_str();
        // T4.12 (Q51): a built-in-engine node has no containerd/CRI socket
        // at all — refuse with a pointer at kubectl instead of exec'ing a
        // peer that can only fail to connect (or hang on a dead socket).
        if engine_mode_is_builtin(&peer_data_dir()) {
            eprintln!(
                "init-pro {name}: this node runs the built-in engine (T4.12); \
                 there is no containerd/CRI socket. Use kubectl instead."
            );
            return std::process::ExitCode::from(2);
        }
        if let Some(bin) = staged_peer_in(&peer_data_dir(), name) {
            let data_dir = peer_data_dir();
            let exec_args = match action {
                Action::Crictl => crictl_endpoint_args(args, &data_dir),
                Action::Ctr => ctr_address_args(args, &data_dir),
                _ => args.to_vec(),
            };
            match exec_peer(&bin, &exec_args) {
                Ok(never) => match never {},
                Err(e) => {
                    eprintln!("init-pro: exec {} failed: {e}", bin.display());
                    return std::process::ExitCode::from(3);
                }
            }
        }
    }
    use std::process::ExitCode;
    debug_assert!(
        action.is_external(),
        "external_stub called for non-external {action:?}"
    );
    let name = action.as_str();
    if wants_help(args.iter()) {
        println!("init-pro {name} — bundled {name} stub (Phase 1)");
        println!();
        println!("This alias is reserved for the bundled {name} binary. The peer is");
        println!("embedded by the bundling pipeline (T0.2) and exposed with full CLI");
        println!("parity (T0.4). In Phase 1 it prints this help and exits.");
        println!();
        println!("Usage: {name} [args ...]");
        ExitCode::SUCCESS
    } else {
        eprintln!("init-pro: '{name}' is not implemented in Phase 1");
        eprintln!("  The bundled {name} arrives with T0.2; full CLI parity with T0.4.");
        ExitCode::from(2)
    }
}

/// Re-exec the current binary under a forced `argv[0]` (k3s `stageAndRun` parity).
///
/// On success this never returns (the process image is replaced). The
/// `Ok(Infallible)` is therefore unreachable; callers can treat the returned
/// error as a reexec failure.
#[cfg(unix)]
pub fn reexec_as(alias: &str, extra_args: &[String]) -> std::io::Result<std::convert::Infallible> {
    use std::os::unix::process::CommandExt;
    let exe = std::env::current_exe()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg0(alias);
    cmd.args(extra_args);
    // exec() returns Err(io::Error) only on failure; it never returns on success.
    Err(cmd.exec())
}

/// Exec an external staged binary with passthrough args (T4.1). On success
/// the process image is replaced and this never returns.
#[cfg(unix)]
fn exec_peer(bin: &Path, args: &[String]) -> std::io::Result<std::convert::Infallible> {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new(bin);
    cmd.args(args);
    Err(cmd.exec())
}

#[cfg(not(unix))]
fn exec_peer(_bin: &Path, _args: &[String]) -> std::io::Result<std::convert::Infallible> {
    Err(std::io::Error::other("peer exec is unix-only"))
}

#[cfg(not(unix))]
pub fn reexec_as(
    _alias: &str,
    _extra_args: &[String],
) -> std::io::Result<std::convert::Infallible> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "reexec is only supported on unix",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_all_documented_aliases() {
        for name in [
            "init-pro",
            "init-pro-server",
            "init-pro-agent",
            "server",
            "agent",
            "kubectl",
            "ctr",
            "crictl",
            "containerd",
            "etcd",
            "flannel",
        ] {
            assert!(
                resolve(name).is_some(),
                "{name} should resolve to an Action"
            );
        }
    }

    #[test]
    fn unknown_does_not_resolve() {
        assert!(resolve("definitely-not-an-alias").is_none());
        assert!(resolve("kubectl-old").is_none());
    }

    #[test]
    fn basename_strips_dirs_and_case() {
        assert_eq!(argv0_basename("/usr/local/bin/kubectl"), "kubectl");
        assert_eq!(argv0_basename("./server"), "server");
        assert_eq!(argv0_basename("/opt/init-pro/bin/ETCD"), "etcd");
        assert_eq!(argv0_basename("crictl"), "crictl");
    }

    #[test]
    fn symlink_resolution_is_canonical() {
        // `ln -sf init-pro kubectl` => argv[0]=".../kubectl" -> Kubectl
        assert_eq!(resolve("kubectl"), Some(Action::Kubectl));
        assert_eq!(resolve("server"), Some(Action::Server));
        assert_eq!(resolve("agent"), Some(Action::Agent));
        assert_eq!(resolve("init-pro-server"), Some(Action::Server));
        assert_eq!(resolve("init-pro-agent"), Some(Action::Agent));
        assert_eq!(resolve("init-pro"), Some(Action::InitPro));
    }

    #[test]
    fn alias_table_covers_all_actions() {
        let covered: Vec<Action> = ALIASES.iter().map(|(_, a)| *a).collect();
        let all = [
            Action::InitPro,
            Action::Server,
            Action::Agent,
            Action::Kubectl,
            Action::Ctr,
            Action::Crictl,
            Action::Containerd,
            Action::Etcd,
            Action::Flannel,
            Action::Engine,
        ];
        for a in all {
            assert!(covered.contains(&a), "{a:?} missing from ALIASES");
        }
    }

    #[test]
    fn wants_help_detects_all_forms() {
        assert!(wants_help(["--help".to_string()]));
        assert!(wants_help(["-h".to_string()]));
        assert!(wants_help(["server".to_string(), "help".to_string()]));
        assert!(!wants_help(["server".to_string()]));
    }

    #[test]
    fn external_flag_matches_alias_set() {
        assert!(Action::Kubectl.is_external());
        assert!(Action::Etcd.is_external());
        assert!(!Action::Server.is_external());
        assert!(!Action::InitPro.is_external());
        // flannel is an embedded plugin, not a bundled peer: dispatching it
        // to external_stub would print a "not yet vendored" banner instead
        // of running the CNI ADD/DEL machinery.
        assert!(!Action::Flannel.is_external());
        assert!(!Action::Engine.is_external());
    }

    #[test]
    fn as_str_returns_canonical_name_for_each_variant() {
        // Every variant must map to its canonical reexec name; a cross-wire
        // here would break reexec_as and the help banner.
        assert_eq!(Action::InitPro.as_str(), "init-pro");
        assert_eq!(Action::Server.as_str(), "server");
        assert_eq!(Action::Agent.as_str(), "agent");
        assert_eq!(Action::Kubectl.as_str(), "kubectl");
        assert_eq!(Action::Ctr.as_str(), "ctr");
        assert_eq!(Action::Crictl.as_str(), "crictl");
        assert_eq!(Action::Containerd.as_str(), "containerd");
        assert_eq!(Action::Etcd.as_str(), "etcd");
        assert_eq!(Action::Flannel.as_str(), "flannel");
        assert_eq!(Action::Engine.as_str(), "engine");
    }

    #[test]
    fn each_alias_maps_to_its_expected_action() {
        // Guard against a cross-wire typo in ALIASES (e.g. "ctr" -> Etcd),
        // which the prior is_some()-only test would have missed.
        for (name, expected) in ALIASES {
            assert_eq!(
                resolve(name),
                Some(*expected),
                "alias {name:?} must resolve to {expected:?}"
            );
        }
        // Explicit spot-checks for the previously under-asserted peers.
        assert_eq!(resolve("ctr"), Some(Action::Ctr));
        assert_eq!(resolve("crictl"), Some(Action::Crictl));
        assert_eq!(resolve("containerd"), Some(Action::Containerd));
        assert_eq!(resolve("etcd"), Some(Action::Etcd));
        assert_eq!(resolve("flannel"), Some(Action::Flannel));
        assert_eq!(resolve("engine"), Some(Action::Engine));
    }
}

#[cfg(test)]
mod staged_tests {
    use super::*;

    #[test]
    fn staged_peer_in_finds_only_agent_containerd_layout() {
        let dir = std::env::temp_dir().join(format!("mc-peer-{}", std::process::id()));
        let peer_dir = dir.join("agent").join("containerd");
        std::fs::create_dir_all(&peer_dir).unwrap();
        std::fs::write(peer_dir.join("containerd"), b"fake").unwrap();
        assert!(staged_peer_in(&dir, "containerd").is_some());
        assert!(staged_peer_in(&dir, "ctr").is_none()); // not staged
        assert!(staged_peer_in(&dir.join("missing"), "containerd").is_none());
        // T4.1: crictl stages beside containerd once the pin is fetched.
        std::fs::write(peer_dir.join("crictl"), b"fake").unwrap();
        assert!(staged_peer_in(&dir, "crictl").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod endpoint_args_tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn crictl_gets_endpoint_injected_by_default() {
        let out = crictl_endpoint_args(&s(&["ps"]), Path::new("/dd"));
        assert_eq!(
            out,
            s(&[
                "--runtime-endpoint",
                "unix:///dd/run/containerd/containerd.sock",
                "ps"
            ])
        );
    }

    #[test]
    fn crictl_explicit_endpoint_wins() {
        for user in [
            vec!["--runtime-endpoint", "unix:///other.sock", "ps"],
            vec!["-r", "unix:///other.sock", "ps"],
            vec!["--runtime-endpoint=unix:///other.sock", "ps"],
        ] {
            assert_eq!(crictl_endpoint_args(&s(&user), Path::new("/dd")), s(&user));
        }
    }

    #[test]
    fn crictl_help_passes_through_untouched() {
        assert_eq!(
            crictl_endpoint_args(&s(&["--help"]), Path::new("/dd")),
            s(&["--help"])
        );
    }

    #[test]
    fn ctr_gets_address_injected_by_default() {
        let out = ctr_address_args(&s(&["version"]), Path::new("/dd"));
        assert_eq!(
            out,
            s(&["--address", "/dd/run/containerd/containerd.sock", "version"])
        );
        assert_eq!(
            ctr_address_args(&s(&["-a", "/x.sock", "version"]), Path::new("/dd")),
            s(&["-a", "/x.sock", "version"])
        );
    }

    #[test]
    fn socket_path_matches_agent_layout() {
        // Layout twin of runtime::AgentRuntimePaths (Q25): if one moves, this
        // test reminds the mover to fix the other.
        assert_eq!(
            containerd_socket_path(Path::new("/dd")),
            Path::new("/dd/run/containerd/containerd.sock")
        );
    }
}
