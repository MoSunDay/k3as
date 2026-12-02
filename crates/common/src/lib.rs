#![forbid(unsafe_code)]

//! Shared domain primitives used by every layer. Kept dependency-free so heavy
//! layers can depend on it without pulling the world.

pub mod b64;
pub mod embed;
pub mod gpu;
pub mod quantity;
pub mod time;
pub mod workspace;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn version() -> &'static str {
    VERSION
}

pub use embed::EmbeddedAsset;
pub use quantity::parse_quantity;
pub use workspace::{
    agent_workspace_path, anyhome_mount_volume_name, parse_anyhome_mode, parse_anyhome_mounts,
    parse_workspace_nfs_url, pod_workspace_path, valid_export_path, workflow_workspace_path,
    workspace_nfs_url, AnyhomeMode, ANYHOME_ANNOTATION, ANYHOME_MOUNTS_ANNOTATION, ANYHOME_VOLUME,
    MOUNT_TARGET, POD_WORKSPACE_ROOT, WORKSPACE_ANNOTATION,
};
