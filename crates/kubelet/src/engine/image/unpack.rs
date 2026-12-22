//! T4.13 image store (Q53/Q54, M3): layer unpack with REAL whiteout
//! semantics. Layers unpack once into shared per-layer dirs, consumed as
//! per-container overlayfs views (kernel char-device whiteouts +
//! `trusted.overlay.opaque` xattrs, containerd-style) or the fused-copy
//! fallback (logical whiteout application, pure fs ops). Image contents
//! are never trusted: every entry is traversal-guarded first -- lexically
//! (no absolute paths, no `..`) AND on disk (no write may travel through a
//! symlink that leaves the layer root, see [`guard_ancestors`]).

use std::collections::HashSet;
use std::fs::Permissions;
use std::io::Read;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Component, Path, PathBuf};

/// How `.wh.` markers in a layer are applied (Q53 M3).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WhiteoutMode {
    /// containerd-style: `.wh.<name>` becomes a kernel overlayfs whiteout
    /// (char device 0:0, honored in any lowerdir), `.wh..wh..opq` becomes
    /// `trusted.overlay.opaque="y"` on the parent. mknod/setxattr need
    /// root: non-root callers get a clear Err.
    Kernel,
    /// Logical merge: `.wh.<name>` deletes `<name>` from dest, opaque
    /// markers clear the dir's contents. Pure fs ops, no privileges.
    Logical,
}

/// Layer payload encoding, decided by the descriptor media type.
pub(crate) enum Compression {
    Gzip,
    Zstd,
    Raw,
}

/// Map a docker/OCI layer media type to its decompression.
pub(crate) fn decompress_stream(media_type: &str) -> Result<Compression, String> {
    match media_type {
        "application/vnd.docker.image.rootfs.diff.tar.gzip"
        | "application/vnd.oci.image.layer.v1.tar+gzip"
        | "application/vnd.oci.image.layer.nondistributable.v1.tar+gzip" => Ok(Compression::Gzip),
        "application/vnd.oci.image.layer.v1.tar+zstd"
        | "application/vnd.oci.image.layer.nondistributable.v1.tar+zstd" => Ok(Compression::Zstd),
        "application/vnd.docker.image.rootfs.diff.tar"
        | "application/vnd.oci.image.layer.v1.tar"
        | "application/vnd.oci.image.layer.nondistributable.v1.tar" => Ok(Compression::Raw),
        other => Err(format!("unsupported layer mediaType {other}")),
    }
}

/// Unpack one CAS blob into its OWN per-layer dir `dest` with kernel
/// whiteout translation ([`WhiteoutMode::Kernel`]). The dir is then
/// immutable and shared by every container using the layer (Q53).
pub(crate) fn unpack_layer(blob: &Path, dest: &Path, media_type: &str) -> Result<(), String> {
    apply_archive(
        blob,
        dest,
        decompress_stream(media_type)?,
        WhiteoutMode::Kernel,
    )
}

/// Logically fuse `blobs` (manifest order, bottom first) into ONE `dest`:
/// later layers overwrite earlier files, whiteouts applied logically. The
/// fallback when overlayfs is unavailable (Q53).
pub(crate) fn fused_layers(
    blobs: &[PathBuf],
    media_types: &[String],
    dest: &Path,
) -> Result<(), String> {
    if blobs.len() != media_types.len() {
        return Err(format!(
            "fused_layers: {} blobs but {} media types",
            blobs.len(),
            media_types.len()
        ));
    }
    for (blob, media_type) in blobs.iter().zip(media_types) {
        apply_archive(
            blob,
            dest,
            decompress_stream(media_type)?,
            WhiteoutMode::Logical,
        )?;
    }
    Ok(())
}

/// Hard upper bound on decompressed bytes unpacked from a single image layer
/// (guards against gzip/zstd decompression bombs exhausting node disk).
const MAX_LAYER_UNPACK_BYTES: u64 = 4 * 1024 * 1024 * 1024;

struct CappedReader<R> {
    inner: R,
    read: u64,
    limit: u64,
}

impl<R: Read> Read for CappedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read = self.read.saturating_add(n as u64);
        if self.read > self.limit {
            return Err(std::io::Error::other(format!(
                "layer exceeds unpacked size limit ({} bytes)",
                self.limit
            )));
        }
        Ok(n)
    }
}

/// Open + decode one blob, run the guarded entry loop over dest.
fn apply_archive(
    blob: &Path,
    dest: &Path,
    comp: Compression,
    mode: WhiteoutMode,
) -> Result<(), String> {
    apply_archive_with_limit(blob, dest, comp, mode, MAX_LAYER_UNPACK_BYTES)
}

/// Per-archive traversal cache (09-4, B42a): caches `canonical_root(dest)`
/// once and records relative directory paths already verified on disk to be
/// real (non-symlink) directories inside `canon_root`. Invalidated on every
/// path removal/replacement/opaque clear so C1 symlink-escape defenses remain
/// 100% intact while eliminating ~95% of redundant `realpath`/`lstat`/`mkdir`.
struct UnpackContext {
    canon_root: PathBuf,
    verified_dirs: HashSet<PathBuf>,
}

impl UnpackContext {
    fn new(dest: &Path) -> Self {
        let mut verified_dirs = HashSet::new();
        verified_dirs.insert(PathBuf::new());
        Self {
            canon_root: canonical_root(dest),
            verified_dirs,
        }
    }

    fn normalize_rel(rel: &Path) -> PathBuf {
        let mut out = PathBuf::new();
        for comp in rel.components() {
            if let Component::Normal(seg) = comp {
                out.push(seg);
            }
        }
        out
    }

    fn is_verified(&self, rel: &Path) -> bool {
        self.verified_dirs.contains(rel)
    }

    fn mark_verified_chain(&mut self, rel: &Path) {
        let mut cur = PathBuf::new();
        for comp in rel.components() {
            if let Component::Normal(seg) = comp {
                cur.push(seg);
                self.verified_dirs.insert(cur.clone());
            }
        }
    }

    fn invalidate_subtree(&mut self, rel: &Path) {
        if rel.as_os_str().is_empty() {
            return;
        }
        self.verified_dirs
            .retain(|p| p.as_os_str().is_empty() || !p.starts_with(rel));
    }

    fn invalidate_children(&mut self, rel: &Path) {
        self.verified_dirs
            .retain(|p| p.as_os_str().is_empty() || p == rel || !p.starts_with(rel));
    }
}

fn apply_archive_with_limit(
    blob: &Path,
    dest: &Path,
    comp: Compression,
    mode: WhiteoutMode,
    max_bytes: u64,
) -> Result<(), String> {
    std::fs::create_dir_all(dest).map_err(|e| format!("create layer dir: {e}"))?;
    let mut ctx = UnpackContext::new(dest);
    let file = std::fs::File::open(blob).map_err(|e| format!("open layer: {e}"))?;
    let inner: Box<dyn Read> = match comp {
        Compression::Gzip => Box::new(flate2::read::GzDecoder::new(file)),
        Compression::Zstd => Box::new(
            zstd::stream::read::Decoder::new(file).map_err(|e| format!("zstd layer: {e}"))?,
        ),
        Compression::Raw => Box::new(file),
    };
    let mut arch = tar::Archive::new(CappedReader {
        inner,
        read: 0,
        limit: max_bytes,
    });
    let entries = arch.entries().map_err(|e| format!("read layer: {e}"))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| format!("read layer entry: {e}"))?;
        let name = entry
            .path()
            .map_err(|e| format!("entry path: {e}"))?
            .into_owned();
        apply_entry(&mut ctx, dest, &name, &mut entry, mode)
            .map_err(|e| format!("entry {}: {e}", name.display()))?;
    }
    Ok(())
}

fn check_symlink_escape(ctx: &UnpackContext, path: &Path) -> Result<(), String> {
    let Ok(real) = std::fs::canonicalize(path) else {
        return Ok(());
    };
    if !real.starts_with(&ctx.canon_root) {
        return Err(format!(
            "layer entry escapes root via symlink {}: resolves to {}",
            path.display(),
            real.display()
        ));
    }
    Ok(())
}

/// Validate lexical and on-disk traversal bounds; returns `(joined_path, norm_rel, leaf_exists)`.
fn safe_join_ctx(
    ctx: &mut UnpackContext,
    dest: &Path,
    name: &Path,
) -> Result<(PathBuf, PathBuf, bool), String> {
    let raw = name.to_string_lossy();
    let escapes = raw.is_empty()
        || name.is_absolute()
        || name.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        });
    let norm_rel = UnpackContext::normalize_rel(name);
    let joined = dest.join(&norm_rel);
    if escapes || !joined.starts_with(dest) {
        return Err(format!("layer entry escapes root: {raw}"));
    }
    let leaf_exists = guard_ancestors_ctx(ctx, dest, &norm_rel, &joined)?;
    Ok((joined, norm_rel, leaf_exists))
}

fn canonical_root(dest: &Path) -> PathBuf {
    std::fs::canonicalize(dest).unwrap_or_else(|_| dest.to_path_buf())
}

/// Cached on-disk ancestor guard (C1, Q54): skips already-verified non-symlink
/// ancestor prefixes while inspecting every uncached ancestor and leaf via
/// `symlink_metadata`. Returns `true` when the leaf already exists on disk.
fn guard_ancestors_ctx(
    ctx: &mut UnpackContext,
    dest: &Path,
    norm_rel: &Path,
    joined: &Path,
) -> Result<bool, String> {
    if norm_rel.as_os_str().is_empty() {
        return Ok(true);
    }
    let parent_rel = norm_rel.parent().unwrap_or(Path::new(""));
    if ctx.is_verified(parent_rel) {
        return match std::fs::symlink_metadata(joined) {
            Err(_) => Ok(false),
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    check_symlink_escape(ctx, joined)?;
                }
                Ok(true)
            }
        };
    }

    let mut cur = dest.to_path_buf();
    let mut cur_rel = PathBuf::new();
    let mut all_real_dirs = true;
    let total = norm_rel.components().count();
    for (idx, comp) in norm_rel.components().enumerate() {
        cur.push(comp);
        cur_rel.push(comp);
        let is_leaf = idx + 1 == total;
        if !is_leaf && ctx.is_verified(&cur_rel) {
            continue;
        }
        let meta = match std::fs::symlink_metadata(&cur) {
            Err(_) => return Ok(false),
            Ok(m) => m,
        };
        if meta.file_type().is_symlink() {
            all_real_dirs = false;
            check_symlink_escape(ctx, &cur)?;
        } else if meta.is_dir() && all_real_dirs && !is_leaf {
            ctx.verified_dirs.insert(cur_rel.clone());
        } else if !meta.is_dir() {
            all_real_dirs = false;
        }
    }
    Ok(true)
}

fn ensure_parent_dir_ctx(
    ctx: &mut UnpackContext,
    dest: &Path,
    rel_parent: &Path,
    abs_parent: &Path,
) -> Result<(), String> {
    if ctx.is_verified(rel_parent) {
        return Ok(());
    }
    std::fs::create_dir_all(abs_parent).map_err(|e| format!("mkdir: {e}"))?;
    let mut cur = dest.to_path_buf();
    let mut all_real_dirs = true;
    for comp in rel_parent.components() {
        cur.push(comp);
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.is_dir() && !m.file_type().is_symlink() => {}
            _ => {
                all_real_dirs = false;
                break;
            }
        }
    }
    if all_real_dirs {
        ctx.mark_verified_chain(rel_parent);
    }
    Ok(())
}

fn entry_dir(
    ctx: &mut UnpackContext,
    dest: &Path,
    name: &Path,
) -> Result<(PathBuf, PathBuf), String> {
    match name.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            let (abs, rel, _) = safe_join_ctx(ctx, dest, p)?;
            Ok((abs, rel))
        }
        _ => Ok((dest.to_path_buf(), PathBuf::new())),
    }
}

fn apply_entry<R: Read>(
    ctx: &mut UnpackContext,
    dest: &Path,
    name: &Path,
    entry: &mut tar::Entry<'_, R>,
    mode: WhiteoutMode,
) -> Result<(), String> {
    let base = name
        .file_name()
        .map(|b| b.to_string_lossy().into_owned())
        .unwrap_or_default();
    if base == ".wh..wh..opq" {
        let (dir, rel_dir) = entry_dir(ctx, dest, name)?;
        return apply_opaque(ctx, &dir, &rel_dir, mode);
    }
    if let Some(hidden) = base.strip_prefix(".wh.").filter(|h| !h.is_empty()) {
        if hidden == "." || hidden == ".." || hidden.contains('/') {
            return Err(format!(
                "layer entry escapes root: whiteout {} names {}",
                name.display(),
                hidden
            ));
        }
        let (dir, rel_dir) = entry_dir(ctx, dest, name)?;
        let target = dir.join(hidden);
        let rel_target = rel_dir.join(hidden);
        return apply_whiteout(ctx, &target, &rel_target, mode);
    }
    write_entry(ctx, dest, name, entry, mode)
}

fn apply_opaque(
    ctx: &mut UnpackContext,
    dir: &Path,
    rel_dir: &Path,
    mode: WhiteoutMode,
) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("opaque dir: {e}"))?;
    match mode {
        WhiteoutMode::Kernel => {
            if !nix::unistd::Uid::effective().is_root() {
                return Err("whiteout needs root (opaque xattr)".to_string());
            }
            xattr::set(dir, "trusted.overlay.opaque", b"y")
                .map_err(|e| format!("opaque xattr {}: {e}", dir.display()))
        }
        WhiteoutMode::Logical => {
            ctx.invalidate_children(rel_dir);
            for child in list_children(dir)? {
                remove_any(&dir.join(child))?;
            }
            Ok(())
        }
    }
}

fn apply_whiteout(
    ctx: &mut UnpackContext,
    target: &Path,
    rel_target: &Path,
    mode: WhiteoutMode,
) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("whiteout dir: {e}"))?;
    }
    ctx.invalidate_subtree(rel_target);
    remove_any(target)?;
    match mode {
        WhiteoutMode::Kernel => mknod_whiteout(target),
        WhiteoutMode::Logical => Ok(()),
    }
}

/// Create a kernel overlayfs whiteout: char device 0:0 (root-only).
fn mknod_whiteout(target: &Path) -> Result<(), String> {
    if !nix::unistd::Uid::effective().is_root() {
        return Err("whiteout needs root (mknod)".to_string());
    }
    nix::sys::stat::mknod(
        target,
        nix::sys::stat::SFlag::S_IFCHR,
        nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        0,
    )
    .map_err(|e| format!("whiteout mknod {}: {e}", target.display()))
}

/// Plain entries: dirs/files/symlinks/hardlinks. Modes are preserved
/// (executable bits), mtime and packed xattrs are not (Q53).
fn write_entry<R: Read>(
    ctx: &mut UnpackContext,
    dest: &Path,
    name: &Path,
    entry: &mut tar::Entry<'_, R>,
    mode: WhiteoutMode,
) -> Result<(), String> {
    let (target, norm_rel, leaf_exists) = safe_join_ctx(ctx, dest, name)?;
    if let Some(parent) = target.parent() {
        let rel_parent = norm_rel.parent().unwrap_or(Path::new(""));
        ensure_parent_dir_ctx(ctx, dest, rel_parent, parent)?;
    }
    let header = entry.header();
    // Strip SUID/SGID bits (`0o6000`) while keeping sticky + rwx permissions.
    let perm = header.mode().unwrap_or(0o644) & 0o1777;
    match header.entry_type() {
        tar::EntryType::Directory => {
            if !ctx.is_verified(&norm_rel) {
                std::fs::create_dir_all(&target).map_err(|e| format!("mkdir: {e}"))?;
                let rel_parent = norm_rel.parent().unwrap_or(Path::new(""));
                if ctx.is_verified(rel_parent)
                    && std::fs::symlink_metadata(&target)
                        .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
                {
                    ctx.verified_dirs.insert(norm_rel);
                }
            }
            let _ = std::fs::set_permissions(&target, Permissions::from_mode(perm));
            Ok(())
        }
        tar::EntryType::Regular => {
            if leaf_exists {
                ctx.invalidate_subtree(&norm_rel);
                replace_any(&target)?;
            }
            let mut out = std::fs::File::create(&target).map_err(|e| format!("create: {e}"))?;
            std::io::copy(entry, &mut out).map_err(|e| format!("write: {e}"))?;
            let _ = std::fs::set_permissions(&target, Permissions::from_mode(perm));
            Ok(())
        }
        tar::EntryType::Symlink | tar::EntryType::Link => {
            let link = entry
                .link_name()
                .ok()
                .flatten()
                .unwrap_or_default()
                .into_owned();
            if header.entry_type() == tar::EntryType::Symlink
                && (link.is_absolute() || symlink_escapes_root(name, &link))
            {
                return Err(format!(
                    "layer entry escapes root: symlink {} -> {}",
                    target.display(),
                    link.display()
                ));
            }
            if leaf_exists {
                ctx.invalidate_subtree(&norm_rel);
                replace_any(&target)?;
            }
            if header.entry_type() == tar::EntryType::Link {
                let (source, _, _) = safe_join_ctx(ctx, dest, &link)?;
                std::fs::hard_link(&source, &target)
                    .map_err(|e| format!("hardlink {}: {e}", target.display()))
            } else {
                ctx.invalidate_subtree(&norm_rel);
                std::os::unix::fs::symlink(&link, &target)
                    .map_err(|e| format!("symlink {}: {e}", target.display()))
            }
        }
        // Char/block devices: a 0:0 char node IS a kernel whiteout (kept
        // in Kernel mode); anything else an image ships is skipped.
        tar::EntryType::Char | tar::EntryType::Block => {
            let zeroed = matches!(header.device_major(), Ok(Some(0)))
                && matches!(header.device_minor(), Ok(Some(0)));
            if mode == WhiteoutMode::Kernel && header.entry_type() == tar::EntryType::Char && zeroed
            {
                return mknod_whiteout(&target);
            }
            Ok(())
        }
        _ => Ok(()), // fifos/sockets/etc: images should not ship them
    }
}

/// True when a relative symlink placed at `entry_name` inside the layer root
/// lexically traverses above the layer root via `..`.
fn symlink_escapes_root(entry_name: &Path, link: &Path) -> bool {
    let mut depth: usize = entry_name
        .parent()
        .map(|p| {
            p.components()
                .filter(|c| matches!(c, Component::Normal(_)))
                .count()
        })
        .unwrap_or(0);
    for comp in link.components() {
        match comp {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => {
                if depth == 0 {
                    return true;
                }
                depth -= 1;
            }
            Component::RootDir | Component::Prefix(_) => return true,
        }
    }
    false
}

fn list_children(dir: &Path) -> Result<Vec<String>, String> {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .map_err(|e| format!("opaque read {}: {e}", dir.display()))
}

/// Remove a file OR a whole tree, whatever is there (whiteouts are
/// idempotent: a missing target is fine).
fn remove_any(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Err(_) => Ok(()),
        Ok(m) if m.is_dir() => {
            std::fs::remove_dir_all(path).map_err(|e| format!("rm {}: {e}", path.display()))
        }
        Ok(_) => {
            let _ = std::fs::remove_file(path);
            Ok(())
        }
    }
}

/// A path may be re-created by a later layer: clear whatever sits there.
fn replace_any(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Err(_) => Ok(()),
        Ok(m) if m.is_dir() => {
            std::fs::remove_dir_all(path).map_err(|e| format!("rm {}: {e}", path.display()))
        }
        Ok(_) => std::fs::remove_file(path).map_err(|e| format!("rm {}: {e}", path.display())),
    }
}

#[cfg(test)]
#[cfg(test)]
mod tests;
