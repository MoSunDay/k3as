//! Internal control protocol between the init-pro daemon and the built-in
//! engine process (TODO **T4.11**, decision **Q48**).
//!
//! One frame is `u32 LE length | u8 kind | payload`. `kind = 1` is JSON
//! ([`Request`]/[`Event`]); kinds 2/3/4 are raw stdout/stderr/stdin bytes,
//! so non-UTF-8 container output never pays base64. This is an internal
//! byte channel, not an apiserver wire format (Q10 governs those only).

#![forbid(unsafe_code)]

use std::io::{self, Read, Write};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// Kind byte of a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameKind {
    Json = 1,
    Stdout = 2,
    Stderr = 3,
    Stdin = 4,
    /// Tagged exec-process stdout (isolates exec output from container logs).
    ExecStdout = 5,
    /// Tagged exec-process stderr (isolates exec output from container logs).
    ExecStderr = 6,
}

impl FrameKind {
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Json),
            2 => Some(Self::Stdout),
            3 => Some(Self::Stderr),
            4 => Some(Self::Stdin),
            5 => Some(Self::ExecStdout),
            6 => Some(Self::ExecStderr),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: FrameKind,
    pub payload: Vec<u8>,
}

/// Defensive cap: a corrupt length must not allocate gigabytes.
pub const MAX_FRAME: u32 = 16 * 1024 * 1024;

pub fn write_frame<W: Write>(w: &mut W, kind: FrameKind, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_FRAME as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "frame exceeds MAX_FRAME",
        ));
    }
    w.write_all(&(payload.len() as u32).to_le_bytes())?;
    w.write_all(&[kind.as_u8()])?;
    w.write_all(payload)?;
    w.flush()
}

/// Reads one frame. `Ok(None)` is a clean EOF before any byte.
pub fn read_frame<R: Read>(r: &mut R) -> io::Result<Option<Frame>> {
    let mut head = [0u8; 5];
    match r.read_exact(&mut head[..1]) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    r.read_exact(&mut head[1..])?;
    let len = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame length {len} exceeds MAX_FRAME"),
        ));
    }
    let kind = FrameKind::from_u8(head[4]).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unknown frame kind {}", head[4]),
        )
    })?;
    let mut payload = vec![0u8; len as usize];
    r.read_exact(&mut payload)?;
    Ok(Some(Frame { kind, payload }))
}

pub fn encode_json<T: Serialize>(value: &T) -> Result<Vec<u8>, serde_json::Error> {
    serde_json::to_vec(value)
}

pub fn decode_json<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, serde_json::Error> {
    serde_json::from_slice(bytes)
}

/// One bind mount inside the container.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountSpec {
    pub source: String,
    /// Absolute container path.
    pub target: String,
    #[serde(default)]
    pub readonly: bool,
}

/// Overlayfs view mounted over `rootfs` by the engine child (T4.13 M3,
/// Q53): unpacked image layers are shared read-only lowers, writes land
/// in the per-container upper dir.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlaySpec {
    /// Bottom-up lower dirs (image layer order; kernel wants topmost
    /// first, the child reverses).
    pub lower: Vec<String>,
    pub upper: String,
    pub work: String,
}

/// Docker's default capability set (14 caps) as a bit mask; mirror of
/// `nsrun::caps::DEFAULT_CAPS` (Q63 D2 lock-step note — nsrun cannot
/// depend on this crate, so the two constants are kept identical by
/// test).
pub const DEFAULT_CAPS: u64 = (1 << 0)   // CHOWN
    | (1 << 1)   // DAC_OVERRIDE
    | (1 << 3)   // FOWNER
    | (1 << 4)   // FSETID
    | (1 << 5)   // KILL
    | (1 << 6)   // SETGID
    | (1 << 7)   // SETUID
    | (1 << 8)   // SETPCAP
    | (1 << 10)  // NET_BIND_SERVICE
    | (1 << 13)  // NET_RAW
    | (1 << 18)  // SYS_CHROOT
    | (1 << 27)  // MKNOD
    | (1 << 29)  // AUDIT_WRITE
    | (1 << 31); // SETFCAP

/// What to run. Mirrors the CRI fields the kubelet already carries, minus
/// the P2+ fields (labels, log path, CNI result).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerSpec {
    pub id: String,
    pub rootfs: String,
    pub argv: Vec<String>,
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default)]
    pub hostname: Option<String>,
    #[serde(default = "default_cwd")]
    pub cwd: String,
    #[serde(default)]
    pub uid: u32,
    #[serde(default)]
    pub gid: u32,
    #[serde(default)]
    pub mounts: Vec<MountSpec>,
    /// Fresh net namespace; P2 joins the CNI sandbox netns instead.
    #[serde(default)]
    pub new_net: bool,
    /// Join this `/proc/<pid>/ns/net` path instead of creating a fresh
    /// netns (T4.12, Q49): the pod sandbox engine owns the netns, member
    /// containers point at its pause pid. Mutually exclusive with
    /// `new_net`.
    #[serde(default)]
    pub netns: Option<String>,
    /// Per-container overlayfs view (T4.13 M3, Q53): `rootfs` names the
    /// mountpoint; the engine child mounts `overlay` with these dirs
    /// before entering the rootfs. `lower` is bottom-up (image layer
    /// order). None keeps `rootfs` a plain directory.
    #[serde(default)]
    pub overlay: Option<OverlaySpec>,
    /// T4.15 (Q60): run with the literal HOST root. The child keeps the
    /// private NEWNS copy of the host mount table as `/` — NO
    /// pivot_root/chroot, no overlay, and no image actions anywhere
    /// upstream; only a fresh `/proc` for the new PID namespace is
    /// mounted. Mutually exclusive with `new_net`/`netns`/`overlay`
    /// (Q60: no NEWNET even for the sandbox). `rootfs` must be the
    /// literal `"/"` (metadata only).
    #[serde(default)]
    pub host_root: bool,
    /// Pause mode (T4.12, Q49): the engine child parks forever as PID 1
    /// holding the namespaces — the pod sandbox. Signals keep default
    /// dispositions so the engine parent reaps `128+WTERMSIG`.
    #[serde(default)]
    pub pause: bool,
    /// Kubelet-side CRI log file the engine appends text lines to
    /// (T4.12, Q50). None keeps stdout/stderr on the socket only.
    #[serde(default)]
    pub log_path: Option<String>,
    /// When `false`, container stdout/stderr are written only to `log_path`
    /// and not echoed as socket frames (eliminates wasted IPC copy when the
    /// daemon reads CRI logs from disk). Defaults to `true` for legacy wire
    /// parity and sandbox stderr streaming.
    #[serde(default = "default_true")]
    pub stream_stdio: bool,
    #[serde(default = "default_true")]
    pub no_new_privs: bool,
    /// Capability bounding-set mask applied by the engine child
    /// (T4.11/T7.7). Default is Docker's classic 14-cap set — the same
    /// mask as `nsrun::caps::DEFAULT_CAPS` (kept in lock-step; nsrun
    /// cannot depend on this crate). The Q63 sandbox sends an explicit
    /// `0` for an empty capability set.
    #[serde(default = "default_caps")]
    pub caps: u64,
    #[serde(default)]
    pub cgroup_name: Option<String>,
    #[serde(default)]
    pub memory_max: Option<u64>,
    #[serde(default)]
    pub cpu_max: Option<String>,
    #[serde(default)]
    pub pids_max: Option<u64>,
}

impl ContainerSpec {
    pub fn new(id: impl Into<String>, rootfs: impl Into<String>, argv: Vec<String>) -> Self {
        Self {
            id: id.into(),
            rootfs: rootfs.into(),
            argv,
            env: Vec::new(),
            hostname: None,
            cwd: default_cwd(),
            uid: 0,
            gid: 0,
            mounts: Vec::new(),
            new_net: false,
            netns: None,
            overlay: None,
            host_root: false,
            pause: false,
            log_path: None,
            stream_stdio: true,
            no_new_privs: true,
            caps: DEFAULT_CAPS,
            cgroup_name: None,
            memory_max: None,
            cpu_max: None,
            pids_max: None,
        }
    }
}

fn default_cwd() -> String {
    "/".to_string()
}

const fn default_true() -> bool {
    true
}

const fn default_caps() -> u64 {
    DEFAULT_CAPS
}

// One request per session: the extra stack bytes are cheaper than a Box.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Ping,
    Run {
        spec: ContainerSpec,
    },
    /// Deliver a signal to the running container (T4.12, Q49). `id` must
    /// name the container this engine owns.
    Signal {
        id: String,
        signo: i32,
    },
    /// Exec a process inside the running container (T4.12, Q50): one
    /// connection, one in-flight exec, output rides kinds 2/3 on the same
    /// connection delimited by `ExecStarted`/`ExecExited`.
    Exec {
        id: String,
        argv: Vec<String>,
        #[serde(default)]
        env: Vec<String>,
        #[serde(default = "default_cwd")]
        workdir: String,
    },
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// Probe reply (T4.12, Q51). `pid` is Some on a pause/sandbox engine
    /// (the pause child's pid) and None on a plain engine; the field is
    /// omitted on the wire when None so old peers keep `{"event":"pong"}`.
    Pong {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pid: Option<u32>,
    },
    Started {
        id: String,
        pid: u32,
    },
    Exited {
        id: String,
        code: i32,
    },
    /// The exec relay is live (Q50): `pid` is the container-ns pid.
    ExecStarted {
        exec_id: String,
        pid: u32,
    },
    /// The exec relay finished; `code` follows the 128+signal convention.
    ExecExited {
        exec_id: String,
        code: i32,
    },
    Error {
        message: String,
    },
    Bye,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_root_is_opt_in_and_defaults_false_on_old_wire() {
        let spec = ContainerSpec::new("c1", "/r", vec!["/bin/true".into()]);
        assert!(!spec.host_root);
        // The field is `#[serde(default)]`: peers that never send it (the
        // whole pre-T4.15 fleet) keep parsing byte-identically.
        let raw = br#"{"id":"c1","rootfs":"/r","argv":["/bin/true"]}"#;
        assert!(!decode_json::<ContainerSpec>(raw).unwrap().host_root);
        let raw = br#"{"id":"c1","rootfs":"/","argv":["/bin/true"],"host_root":true}"#;
        assert!(decode_json::<ContainerSpec>(raw).unwrap().host_root);
    }

    use std::io::Cursor;

    #[test]
    fn frame_round_trip_raw_and_json() {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, FrameKind::Stdout, b"hello\0world").unwrap();
        let mut cur = Cursor::new(bytes);
        let f = read_frame(&mut cur).unwrap().unwrap();
        assert_eq!(f.kind, FrameKind::Stdout);
        assert_eq!(f.payload, b"hello\0world");
        assert!(read_frame(&mut cur).unwrap().is_none());
    }

    #[test]
    fn request_round_trip() {
        let req = Request::Run {
            spec: ContainerSpec::new("c1", "/srv/rootfs", vec!["/bin/echo".into()]),
        };
        let raw = encode_json(&req).unwrap();
        assert_eq!(decode_json::<Request>(&raw).unwrap(), req);
    }

    #[test]
    fn defaults_survive_old_payloads() {
        let raw = br#"{"op":"run","spec":{"id":"c1","rootfs":"/r","argv":["/bin/true"]}}"#;
        let Request::Run { spec } = decode_json::<Request>(raw).unwrap() else {
            panic!("expected run");
        };
        assert_eq!(spec.cwd, "/");
        assert!(spec.no_new_privs);
        assert_eq!(spec.caps, DEFAULT_CAPS);
        assert!(spec.mounts.is_empty());
        assert!(spec.netns.is_none());
        assert!(spec.overlay.is_none());
        assert!(!spec.pause);
        assert!(spec.log_path.is_none());
    }

    #[test]
    fn caps_default_to_docker_set_and_zero_round_trips() {
        // Old peers that never send `caps` keep Docker's classic set.
        assert_eq!(DEFAULT_CAPS.count_ones(), 14);
        let raw = br#"{"id":"c1","rootfs":"/r","argv":["/bin/true"]}"#;
        assert_eq!(
            decode_json::<ContainerSpec>(raw).unwrap().caps,
            DEFAULT_CAPS
        );
        // The Q63 sandbox sends an explicit 0 (empty capability set).
        let raw = br#"{"id":"c1","rootfs":"/r","argv":["/bin/true"],"caps":0}"#;
        let spec = decode_json::<ContainerSpec>(raw).unwrap();
        assert_eq!(spec.caps, 0);
        let raw = encode_json(&spec).unwrap();
        assert_eq!(decode_json::<ContainerSpec>(&raw).unwrap().caps, 0);
    }

    #[test]
    fn pong_keeps_the_old_wire_shape_without_a_pid() {
        let raw = encode_json(&Event::Pong { pid: None }).unwrap();
        assert_eq!(raw, br#"{"event":"pong"}"#);
        assert_eq!(
            decode_json::<Event>(&raw).unwrap(),
            Event::Pong { pid: None }
        );
        let with_pid = br#"{"event":"pong","pid":7}"#;
        assert_eq!(
            decode_json::<Event>(with_pid).unwrap(),
            Event::Pong { pid: Some(7) }
        );
    }

    #[test]
    fn signal_and_exec_round_trip() {
        let req = Request::Signal {
            id: "c1".into(),
            signo: 15,
        };
        let raw = encode_json(&req).unwrap();
        assert_eq!(decode_json::<Request>(&raw).unwrap(), req);
        let req = Request::Exec {
            id: "c1".into(),
            argv: vec!["/bin/sh".into(), "-c".into(), "true".into()],
            env: Vec::new(),
            workdir: "/".into(),
        };
        let raw = encode_json(&req).unwrap();
        assert_eq!(decode_json::<Request>(&raw).unwrap(), req);
        // Old peers that omit env/workdir still parse with defaults.
        let raw = br#"{"op":"exec","id":"c1","argv":["ls"]}"#;
        assert_eq!(
            decode_json::<Request>(raw).unwrap(),
            Request::Exec {
                id: "c1".into(),
                argv: vec!["ls".into()],
                env: Vec::new(),
                workdir: "/".into(),
            }
        );
    }

    #[test]
    fn oversized_frame_is_rejected() {
        let mut bytes = (MAX_FRAME + 1).to_le_bytes().to_vec();
        bytes.push(FrameKind::Json.as_u8());
        assert!(read_frame(&mut Cursor::new(bytes)).is_err());
    }

    #[test]
    fn truncated_frame_is_an_error() {
        let mut bytes = 8u32.to_le_bytes().to_vec();
        bytes.push(FrameKind::Json.as_u8());
        bytes.extend_from_slice(b"abc");
        assert!(read_frame(&mut Cursor::new(bytes)).is_err());
    }

    #[test]
    fn exec_frame_kinds_and_stream_stdio_default_round_trip() {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, FrameKind::ExecStdout, b"exec-out").unwrap();
        write_frame(&mut bytes, FrameKind::ExecStderr, b"exec-err").unwrap();
        let mut cur = Cursor::new(bytes);
        let f1 = read_frame(&mut cur).unwrap().unwrap();
        let f2 = read_frame(&mut cur).unwrap().unwrap();
        assert_eq!(f1.kind, FrameKind::ExecStdout);
        assert_eq!(f1.payload, b"exec-out");
        assert_eq!(f2.kind, FrameKind::ExecStderr);
        assert_eq!(f2.payload, b"exec-err");

        let legacy = br#"{"id":"c1","rootfs":"/r","argv":["/bin/true"]}"#;
        assert!(decode_json::<ContainerSpec>(legacy).unwrap().stream_stdio);
        let muted = br#"{"id":"c1","rootfs":"/r","argv":["/bin/true"],"stream_stdio":false}"#;
        assert!(!decode_json::<ContainerSpec>(muted).unwrap().stream_stdio);
    }
}
