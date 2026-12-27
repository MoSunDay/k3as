//! Shared verb flag parser for `kubectl get|apply|delete|describe|api-*`.
//!
//! Extracted from `lib.rs` to keep every file well within the 400/800-line
//! budget while supporting `-A`/`--all-namespaces`, `-l`/`--selector`,
//! `-o wide|json|yaml|name`, `-f FILE|-`, `--server`, and `--kubeconfig`.
#![forbid(unsafe_code)]

use crate::verbs::{parse_output, Output};
use crate::{default_server, default_server_is_explicit, DEFAULT_NAMESPACE};

/// Parsed flags shared by kubectl resource & discovery verbs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerbFlags {
    pub(crate) server: String,
    pub(crate) server_explicit: bool,
    pub(crate) namespace: String,
    pub(crate) all_namespaces: bool,
    pub(crate) watch: bool,
    pub(crate) timeout: Option<std::time::Duration>,
    pub(crate) selector: Option<String>,
    pub(crate) kubeconfig: Option<String>,
    pub(crate) output: Output,
    /// `apply -f FILE` (`-` reads stdin).
    pub(crate) file: Option<String>,
}

/// Parse the flags after the verb word plus bare positionals.
pub(crate) fn parse_verb_flags(
    args: &[String],
    allow_output: bool,
    allow_file: bool,
) -> Result<(VerbFlags, Vec<String>), String> {
    let mut flags = VerbFlags {
        server: default_server(),
        server_explicit: default_server_is_explicit(),
        namespace: DEFAULT_NAMESPACE.to_string(),
        all_namespaces: false,
        watch: false,
        timeout: None,
        selector: None,
        kubeconfig: None,
        output: Output::Table,
        file: None,
    };
    let mut positional: Vec<String> = Vec::new();

    let mut idx = 1usize; // args[0] is the verb word itself
    while idx < args.len() {
        let arg = args[idx].as_str();
        let (name, inline): (&str, Option<&str>) = match arg.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (arg, None),
        };
        if matches!(name, "-A" | "--all-namespaces") {
            if !allow_output {
                return Err(format!("flag {name} is only supported by \"kubectl get\""));
            }
            flags.all_namespaces = true;
            idx += 1;
            continue;
        }
        if matches!(name, "-w" | "--watch") {
            if !allow_output {
                return Err(format!("flag {name} is only supported by \"kubectl get\""));
            }
            flags.watch = true;
            idx += 1;
            continue;
        }
        let is_flag = matches!(
            name,
            "--server"
                | "--kubeconfig"
                | "--namespace"
                | "-n"
                | "-l"
                | "--selector"
                | "-o"
                | "--output"
                | "--timeout"
                | "-f"
                | "--filename"
        );
        if !is_flag {
            if name.starts_with('-') && name.len() > 1 {
                return Err(format!("unknown flag: {name}"));
            }
            positional.push(arg.to_string());
            idx += 1;
            continue;
        }
        if !allow_output && matches!(name, "-o" | "--output" | "-l" | "--selector" | "--timeout") {
            return Err(format!(
                "flag {name} is only supported by \"kubectl get\" in v1"
            ));
        }
        if !allow_file && matches!(name, "-f" | "--filename") {
            return Err(format!(
                "flag {name} is only supported by \"kubectl apply\" in v1"
            ));
        }
        let mut value = inline.map(str::to_string);
        if value.is_none() {
            idx += 1;
            value = args.get(idx).cloned();
        }
        let value = value.ok_or_else(|| format!("flag needs an argument: {name}"))?;
        match name {
            "--server" => {
                flags.server = value;
                flags.server_explicit = true;
            }
            "--kubeconfig" => flags.kubeconfig = Some(value),
            "--namespace" | "-n" => flags.namespace = value,
            "-l" | "--selector" => flags.selector = Some(value),
            "-o" | "--output" => flags.output = parse_output(&value)?,
            "--timeout" => flags.timeout = Some(crate::parse_timeout(&value)?),
            "-f" | "--filename" => flags.file = Some(value),
            _ => unreachable!("flag set is checked by is_flag above"),
        }
        idx += 1;
    }
    Ok((flags, positional))
}

/// Reorder leading global flags (`--kubeconfig`, `--server`/`-s`, `-n`/`--namespace`,
/// `-A`/`--all-namespaces`, `-l`/`--selector`, `-o`/`--output`) placed before the
/// subcommand verb so standard `kubectl --kubeconfig <path> get ...` works identically
/// to `kubectl get ... --kubeconfig <path>`.
pub(crate) fn reorder_leading_global_flags(args: &[String]) -> Vec<String> {
    let mut leading = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        if !a.starts_with('-') || a == "--" {
            break;
        }
        let takes_val = matches!(
            a,
            "--kubeconfig"
                | "--server"
                | "-s"
                | "-n"
                | "--namespace"
                | "-l"
                | "--selector"
                | "-o"
                | "--output"
        );
        let inline_val = a.starts_with("--kubeconfig=")
            || a.starts_with("--server=")
            || a.starts_with("-s=")
            || a.starts_with("--namespace=")
            || a.starts_with("-n=")
            || a.starts_with("--selector=")
            || a.starts_with("-l=")
            || a.starts_with("--output=")
            || a.starts_with("-o=");
        let bool_flag = matches!(a, "-A" | "--all-namespaces");
        if takes_val && i + 1 < args.len() {
            leading.push(args[i].clone());
            leading.push(args[i + 1].clone());
            i += 2;
        } else if inline_val || bool_flag {
            leading.push(args[i].clone());
            i += 1;
        } else {
            break;
        }
    }
    if leading.is_empty() || i >= args.len() {
        return args.to_vec();
    }
    let mut out = Vec::with_capacity(args.len());
    out.push(args[i].clone());
    out.extend(leading);
    out.extend_from_slice(&args[i + 1..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parses_all_namespaces_selector_wide_and_kubeconfig() {
        let (f, pos) = parse_verb_flags(
            &s(&[
                "get",
                "pods",
                "-A",
                "-l",
                "app=web",
                "-o",
                "wide",
                "--kubeconfig",
                "/tmp/kc.yaml",
            ]),
            true,
            false,
        )
        .unwrap();
        assert!(f.all_namespaces);
        assert_eq!(f.selector.as_deref(), Some("app=web"));
        assert_eq!(f.output, Output::Wide);
        assert_eq!(f.kubeconfig.as_deref(), Some("/tmp/kc.yaml"));
        assert_eq!(pos, ["pods"]);
    }

    #[test]
    fn parses_apply_stdin_dash() {
        let (f, pos) = parse_verb_flags(&s(&["apply", "-f", "-"]), false, true).unwrap();
        assert_eq!(f.file.as_deref(), Some("-"));
        assert!(pos.is_empty());
    }
}
