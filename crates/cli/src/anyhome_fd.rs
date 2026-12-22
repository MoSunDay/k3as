//! Bounded open-FD pool + positional I/O (`pread`/`pwrite`) for `anyhome_dirfs` (TODO 05-2).
//!
//! Eliminates per-32KiB-RPC `open(2)` + `lseek(2)` + `canonicalize(root)` + forced
//! `fsync(2)` overhead while keeping symlink-escape checks 100% intact on every open
//! and evicting cached descriptors on `remove`, `rename`, and `setattr`.
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use nfsserve::nfs::{fileid3, nfsstat3};

use crate::anyhome_vfs::ensure_within_canon_root;

const MAX_CACHED_FDS: usize = 64;

struct CachedEntry {
    path: PathBuf,
    writable: bool,
    file: Arc<File>,
    last_use: u64,
}

pub(crate) struct OpenFdPool {
    inner: Mutex<PoolState>,
}

struct PoolState {
    clock: u64,
    map: HashMap<fileid3, CachedEntry>,
}

impl OpenFdPool {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(PoolState {
                clock: 0,
                map: HashMap::new(),
            }),
        }
    }

    /// Return a cached `Arc<File>` matching `(id, path, writable)` or open a fresh
    /// descriptor after verifying `ensure_within_canon_root`.
    pub(crate) fn get_or_open(
        &self,
        id: fileid3,
        canon_root: &Path,
        path: &Path,
        need_write: bool,
    ) -> Result<Arc<File>, nfsstat3> {
        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.clock = g.clock.wrapping_add(1);
            let tick = g.clock;
            if let Some(ent) = g.map.get_mut(&id) {
                if ent.path == path && (!need_write || ent.writable) {
                    ent.last_use = tick;
                    return Ok(Arc::clone(&ent.file));
                }
            }
        }
        // Cache miss: enforce full symlink & root containment check before open!
        ensure_within_canon_root(canon_root, path)?;
        let (file, writable) = if need_write {
            let f = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)
                .map_err(|_| nfsstat3::NFS3ERR_IO)?;
            (Arc::new(f), true)
        } else {
            // Try read+write first so a subsequent write reuses the FD; fall back to read-only.
            match OpenOptions::new().read(true).write(true).open(path) {
                Ok(f) => (Arc::new(f), true),
                Err(_) => {
                    let f = File::open(path).map_err(|_| nfsstat3::NFS3ERR_NOENT)?;
                    (Arc::new(f), false)
                }
            }
        };

        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.map.len() >= MAX_CACHED_FDS && !g.map.contains_key(&id) {
            if let Some(victim) = g
                .map
                .iter()
                .min_by_key(|(_, e)| e.last_use)
                .map(|(&k, _)| k)
            {
                g.map.remove(&victim);
            }
        }
        g.clock = g.clock.wrapping_add(1);
        let tick = g.clock;
        g.map.insert(
            id,
            CachedEntry {
                path: path.to_path_buf(),
                writable,
                file: Arc::clone(&file),
                last_use: tick,
            },
        );
        Ok(file)
    }

    pub(crate) fn evict(&self, id: fileid3) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .remove(&id);
    }

    pub(crate) fn clear(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .clear();
    }
}

/// Positional `write_all_at` loop over `FileExt::write_at` (`pwrite(2)`).
pub(crate) fn write_all_at(file: &File, mut offset: u64, mut buf: &[u8]) -> Result<(), nfsstat3> {
    while !buf.is_empty() {
        let n = file
            .write_at(buf, offset)
            .map_err(|_| nfsstat3::NFS3ERR_IO)?;
        if n == 0 {
            return Err(nfsstat3::NFS3ERR_IO);
        }
        buf = &buf[n..];
        offset = offset.saturating_add(n as u64);
    }
    Ok(())
}

/// Positional `read_exact_at` loop over `FileExt::read_at` (`pread(2)`).
pub(crate) fn read_exact_at(
    file: &File,
    mut offset: u64,
    mut buf: &mut [u8],
) -> Result<(), nfsstat3> {
    while !buf.is_empty() {
        let n = file
            .read_at(buf, offset)
            .map_err(|_| nfsstat3::NFS3ERR_IO)?;
        if n == 0 {
            return Err(nfsstat3::NFS3ERR_IO);
        }
        buf = &mut buf[n..];
        offset = offset.saturating_add(n as u64);
    }
    Ok(())
}

/// Optional durability knob: set `INIT_PRO_ANYHOME_SYNC_WRITES=1` to force
/// `fsync(2)` on every NFS WRITE RPC (default `false`, matching standard
/// Linux NFSv3 UNSTABLE buffered write throughput).
pub(crate) fn sync_writes_enabled() -> bool {
    static FLAG: OnceLock<bool> = OnceLock::new();
    *FLAG.get_or_init(|| {
        std::env::var("INIT_PRO_ANYHOME_SYNC_WRITES")
            .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
            .unwrap_or(false)
    })
}
