//! DirFs: the `NFSFileSystem` wrapper for the embedded workspace NFS plane
//! (TODO **T-anyhome** / **T7.4**, decisions **Q36** / **Q66**), adapted
//! from nfsserve examples/mirrorfs.rs @ c00c361 (BSD-3-Clause, see NOTICE).
#![forbid(unsafe_code)]

use std::ops::Bound;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use nfsserve::fs_util::{exists_no_traverse, metadata_to_fattr3, path_setattr};
use nfsserve::nfs::{fattr3, fileid3, filename3, ftype3, nfspath3, nfsstat3, sattr3};
use nfsserve::vfs::{DirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities};

use crate::anyhome_fd::{read_exact_at, sync_writes_enabled, write_all_at, OpenFdPool};
use crate::anyhome_vfs::{
    ensure_dir_within_canon_root, ensure_within_canon_root, validate_filename, CreateFSObject,
    FSMap, RefreshResult,
};

/// Upper bound on bytes returned by a single NFS READ RPC (prevents a single
/// `count = u32::MAX` request from allocating 4 GiB and OOM-killing the server).
const MAX_NFS_READ: usize = 1024 * 1024;

pub(crate) struct DirFs {
    fsmap: tokio::sync::Mutex<FSMap>,
    fds: Arc<OpenFdPool>,
}

impl DirFs {
    pub(crate) fn new(root: PathBuf) -> DirFs {
        DirFs {
            fsmap: tokio::sync::Mutex::new(FSMap::new(root)),
            fds: Arc::new(OpenFdPool::new()),
        }
    }
}

#[async_trait]
impl NFSFileSystem for DirFs {
    fn root_dir(&self) -> fileid3 {
        0
    }
    fn capabilities(&self) -> VFSCapabilities {
        VFSCapabilities::ReadWrite
    }

    async fn lookup(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        let valid_name = validate_filename(filename)?;
        let mut fsmap = self.fsmap.lock().await;
        let dirent = fsmap.find_entry(dirid)?;
        let mut path = fsmap.sym_to_path(&dirent.name).await;
        ensure_dir_within_canon_root(&fsmap.canon_root, &path)?;
        if let Ok(id) = fsmap.find_child(dirid, filename).await {
            if fsmap.id_to_path.contains_key(&id) {
                return Ok(id);
            }
        }
        // Negative-lookup fast path: refresh the parent dir only if the name exists.
        path.push(valid_name);
        if !exists_no_traverse(&path) {
            return Err(nfsstat3::NFS3ERR_NOENT);
        }
        if let RefreshResult::Delete = fsmap.refresh_entry(dirid).await? {
            return Err(nfsstat3::NFS3ERR_NOENT);
        }
        let _ = fsmap.refresh_dir_list(dirid).await;
        fsmap.find_child(dirid, filename).await
    }

    async fn getattr(&self, id: fileid3) -> Result<fattr3, nfsstat3> {
        let mut fsmap = self.fsmap.lock().await;
        if let RefreshResult::Delete = fsmap.refresh_entry(id).await? {
            return Err(nfsstat3::NFS3ERR_NOENT);
        }
        let ent = fsmap.find_entry(id)?;
        Ok(ent.fsmeta)
    }

    async fn read(
        &self,
        id: fileid3,
        offset: u64,
        count: u32,
    ) -> Result<(Vec<u8>, bool), nfsstat3> {
        let fsmap = self.fsmap.lock().await;
        let ent = fsmap.find_entry(id)?;
        let canon_root = fsmap.canon_root.clone();
        let path = fsmap.sym_to_path(&ent.name).await;
        drop(fsmap);
        let fds = Arc::clone(&self.fds);
        tokio::task::spawn_blocking(move || {
            let f = fds.get_or_open(id, &canon_root, &path, false)?;
            let len = f.metadata().map_err(|_| nfsstat3::NFS3ERR_NOENT)?.len();
            let capped = (count as usize).min(MAX_NFS_READ) as u64;
            let start = offset.min(len);
            let end = offset.saturating_add(capped).min(len);
            let eof = end >= len;
            let to_read = end.saturating_sub(start) as usize;
            if to_read == 0 {
                return Ok((Vec::new(), eof));
            }
            let mut buf = vec![0u8; to_read];
            read_exact_at(&f, start, &mut buf)?;
            Ok((buf, eof))
        })
        .await
        .map_err(|_| nfsstat3::NFS3ERR_IO)?
    }

    async fn readdir(
        &self,
        dirid: fileid3,
        start_after: fileid3,
        max_entries: usize,
    ) -> Result<ReadDirResult, nfsstat3> {
        let mut fsmap = self.fsmap.lock().await;
        fsmap.refresh_entry(dirid).await?;
        fsmap.refresh_dir_list(dirid).await?;
        let entry = fsmap.find_entry(dirid)?;
        if !matches!(entry.fsmeta.ftype, ftype3::NF3DIR) {
            return Err(nfsstat3::NFS3ERR_NOTDIR);
        }
        let dir_path = fsmap.sym_to_path(&entry.name).await;
        ensure_dir_within_canon_root(&fsmap.canon_root, &dir_path)?;
        let children = entry.children.ok_or(nfsstat3::NFS3ERR_IO)?;
        let mut ret = ReadDirResult {
            entries: Vec::new(),
            end: false,
        };
        let range_start = if start_after > 0 {
            Bound::Excluded(start_after)
        } else {
            Bound::Unbounded
        };
        let remaining_length = children.range((range_start, Bound::Unbounded)).count();
        for i in children.range((range_start, Bound::Unbounded)) {
            let fileid = *i;
            let fileent = fsmap.find_entry(fileid)?;
            let name = fsmap.sym_to_fname(&fileent.name).await;
            ret.entries.push(DirEntry {
                fileid,
                name: name.as_bytes().into(),
                attr: fileent.fsmeta,
            });
            if ret.entries.len() >= max_entries {
                break;
            }
        }
        if ret.entries.len() == remaining_length {
            ret.end = true;
        }
        Ok(ret)
    }

    async fn setattr(&self, id: fileid3, setattr: sattr3) -> Result<fattr3, nfsstat3> {
        let mut fsmap = self.fsmap.lock().await;
        let entry = fsmap.find_entry(id)?;
        let path = fsmap.sym_to_path(&entry.name).await;
        ensure_within_canon_root(&fsmap.canon_root, &path)?;
        self.fds.evict(id);
        path_setattr(&path, &setattr).await?;
        let metadata = path.symlink_metadata().or(Err(nfsstat3::NFS3ERR_IO))?;
        if let Ok(entry) = fsmap.find_entry_mut(id) {
            entry.fsmeta = metadata_to_fattr3(id, &metadata);
        }
        Ok(metadata_to_fattr3(id, &metadata))
    }

    async fn write(&self, id: fileid3, offset: u64, data: &[u8]) -> Result<fattr3, nfsstat3> {
        let fsmap = self.fsmap.lock().await;
        let ent = fsmap.find_entry(id)?;
        let canon_root = fsmap.canon_root.clone();
        let path = fsmap.sym_to_path(&ent.name).await;
        drop(fsmap);
        let fds = Arc::clone(&self.fds);
        let payload = data.to_vec();
        tokio::task::spawn_blocking(move || {
            let f = fds.get_or_open(id, &canon_root, &path, true)?;
            write_all_at(&f, offset, &payload)?;
            if sync_writes_enabled() {
                let _ = f.sync_all();
            }
            let meta = f.metadata().map_err(|_| nfsstat3::NFS3ERR_IO)?;
            Ok(metadata_to_fattr3(id, &meta))
        })
        .await
        .map_err(|_| nfsstat3::NFS3ERR_IO)?
    }

    async fn create(
        &self,
        dirid: fileid3,
        filename: &filename3,
        setattr: sattr3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        let mut fsmap = self.fsmap.lock().await;
        fsmap
            .create_object(dirid, filename, &CreateFSObject::File(setattr))
            .await
    }

    async fn create_exclusive(
        &self,
        dirid: fileid3,
        filename: &filename3,
    ) -> Result<fileid3, nfsstat3> {
        let mut fsmap = self.fsmap.lock().await;
        Ok(fsmap
            .create_object(dirid, filename, &CreateFSObject::Exclusive)
            .await?
            .0)
    }

    async fn remove(&self, dirid: fileid3, filename: &filename3) -> Result<(), nfsstat3> {
        let valid_name = validate_filename(filename)?;
        let mut fsmap = self.fsmap.lock().await;
        let ent = fsmap.find_entry(dirid)?;
        let mut path = fsmap.sym_to_path(&ent.name).await;
        ensure_dir_within_canon_root(&fsmap.canon_root, &path)?;
        path.push(valid_name);
        if let Ok(meta) = path.symlink_metadata() {
            if meta.is_dir() {
                tokio::fs::remove_dir(&path)
                    .await
                    .map_err(|_| nfsstat3::NFS3ERR_IO)?;
            } else {
                tokio::fs::remove_file(&path)
                    .await
                    .map_err(|_| nfsstat3::NFS3ERR_IO)?;
            }
            let filesym = fsmap
                .intern
                .intern(valid_name.to_os_string())
                .map_err(|_| nfsstat3::NFS3ERR_IO)?;
            let mut sympath = ent.name.clone();
            sympath.push(filesym);
            if let Some(fileid) = fsmap.path_to_id.get(&sympath).copied() {
                self.fds.evict(fileid);
                fsmap.id_to_path.remove(&fileid);
                fsmap.path_to_id.remove(&sympath);
                if let Ok(dirent_mut) = fsmap.find_entry_mut(dirid) {
                    if let Some(ref mut fromch) = dirent_mut.children {
                        fromch.remove(&fileid);
                    }
                }
            }
            let _ = fsmap.refresh_entry(dirid).await;
        } else {
            return Err(nfsstat3::NFS3ERR_NOENT);
        }
        Ok(())
    }

    async fn rename(
        &self,
        from_dirid: fileid3,
        from_filename: &filename3,
        to_dirid: fileid3,
        to_filename: &filename3,
    ) -> Result<(), nfsstat3> {
        let valid_from = validate_filename(from_filename)?;
        let valid_to = validate_filename(to_filename)?;
        let mut fsmap = self.fsmap.lock().await;
        let from_dirent = fsmap.find_entry(from_dirid)?;
        let mut from_path = fsmap.sym_to_path(&from_dirent.name).await;
        ensure_dir_within_canon_root(&fsmap.canon_root, &from_path)?;
        from_path.push(valid_from);
        let to_dirent = fsmap.find_entry(to_dirid)?;
        let mut to_path = fsmap.sym_to_path(&to_dirent.name).await;
        ensure_dir_within_canon_root(&fsmap.canon_root, &to_path)?;
        to_path.push(valid_to);
        if !exists_no_traverse(&from_path) {
            return Err(nfsstat3::NFS3ERR_NOENT);
        }
        self.fds.clear();
        tokio::fs::rename(&from_path, &to_path)
            .await
            .map_err(|_| nfsstat3::NFS3ERR_IO)?;
        let oldsym = fsmap
            .intern
            .intern(valid_from.to_os_string())
            .map_err(|_| nfsstat3::NFS3ERR_IO)?;
        let newsym = fsmap
            .intern
            .intern(valid_to.to_os_string())
            .map_err(|_| nfsstat3::NFS3ERR_IO)?;
        let mut from_sympath = from_dirent.name.clone();
        from_sympath.push(oldsym);
        let mut to_sympath = to_dirent.name.clone();
        to_sympath.push(newsym);
        if let Some(fileid) = fsmap.path_to_id.get(&from_sympath).copied() {
            fsmap.rename_subtree(&from_sympath, &to_sympath);
            if to_dirid != from_dirid {
                if let Ok(from_dirent_mut) = fsmap.find_entry_mut(from_dirid) {
                    if let Some(ref mut fromch) = from_dirent_mut.children {
                        fromch.remove(&fileid);
                    }
                }
                if let Ok(to_dirent_mut) = fsmap.find_entry_mut(to_dirid) {
                    if let Some(ref mut toch) = to_dirent_mut.children {
                        toch.insert(fileid);
                    }
                }
            }
        }
        let _ = fsmap.refresh_entry(from_dirid).await;
        if to_dirid != from_dirid {
            let _ = fsmap.refresh_entry(to_dirid).await;
        }
        Ok(())
    }

    async fn mkdir(
        &self,
        dirid: fileid3,
        dirname: &filename3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        let mut fsmap = self.fsmap.lock().await;
        fsmap
            .create_object(dirid, dirname, &CreateFSObject::Directory)
            .await
    }

    async fn symlink(
        &self,
        dirid: fileid3,
        linkname: &filename3,
        symlink: &nfspath3,
        attr: &sattr3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        let mut fsmap = self.fsmap.lock().await;
        fsmap
            .create_object(
                dirid,
                linkname,
                &CreateFSObject::Symlink((*attr, symlink.clone())),
            )
            .await
    }

    async fn readlink(&self, id: fileid3) -> Result<nfspath3, nfsstat3> {
        let fsmap = self.fsmap.lock().await;
        let ent = fsmap.find_entry(id)?;
        let canon_root = fsmap.canon_root.clone();
        let path = fsmap.sym_to_path(&ent.name).await;
        drop(fsmap);
        if !ent.name.is_empty() {
            if let Some(parent) = path.parent() {
                ensure_dir_within_canon_root(&canon_root, parent)?;
            }
        }
        if path.is_symlink() {
            if let Ok(target) = path.read_link() {
                Ok(target.as_os_str().as_bytes().into())
            } else {
                Err(nfsstat3::NFS3ERR_IO)
            }
        } else {
            Err(nfsstat3::NFS3ERR_BADTYPE)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_root(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("init-pro-dirfs-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn name(s: &str) -> filename3 {
        s.as_bytes().into()
    }

    #[tokio::test]
    async fn lookup_missing_is_noent() {
        let fs = DirFs::new(tmp_root("noent"));
        let res = fs.lookup(fs.root_dir(), &name("missing")).await;
        assert!(matches!(res, Err(nfsstat3::NFS3ERR_NOENT)));
    }

    #[tokio::test]
    async fn mkdir_create_read_roundtrip() {
        let root = tmp_root("roundtrip");
        let fs = DirFs::new(root.clone());
        let (dirid, _) = fs.mkdir(fs.root_dir(), &name("workflow")).await.unwrap();
        let (fid, _) = fs
            .create(dirid, &name("a.txt"), sattr3::default())
            .await
            .unwrap();
        assert_eq!(fs.write(fid, 0, b"hello").await.unwrap().size, 5);
        let (bytes, eof) = fs.read(fid, 0, 1024).await.unwrap();
        assert_eq!(bytes, b"hello");
        assert!(eof && root.join("workflow/a.txt").exists());
    }

    #[tokio::test]
    async fn remove_invalidates_lookup() {
        let root = tmp_root("remove");
        let fs = DirFs::new(root.clone());
        let (dirid, _) = fs.mkdir(fs.root_dir(), &name("agent")).await.unwrap();
        let (fid, _) = fs
            .create(dirid, &name("b.txt"), sattr3::default())
            .await
            .unwrap();
        fs.remove(dirid, &name("b.txt")).await.unwrap();
        assert!(!root.join("agent/b.txt").exists());
        assert!(matches!(
            fs.lookup(dirid, &name("b.txt")).await,
            Err(nfsstat3::NFS3ERR_NOENT)
        ));
        assert!(matches!(
            fs.getattr(fid).await,
            Err(nfsstat3::NFS3ERR_NOENT)
        ));
    }

    #[tokio::test]
    async fn rejects_path_traversal_and_absolute_filenames() {
        let root = tmp_root("traversal");
        let fs = DirFs::new(root.clone());
        let bad_names = ["", ".", "..", "../etc", "/etc/passwd", "a/b", "a\0b"];
        for bad in bad_names {
            let n = name(bad);
            assert!(
                matches!(
                    fs.lookup(fs.root_dir(), &n).await,
                    Err(nfsstat3::NFS3ERR_INVAL)
                ),
                "lookup must reject {bad:?}"
            );
            assert!(
                matches!(
                    fs.create(fs.root_dir(), &n, sattr3::default()).await,
                    Err(nfsstat3::NFS3ERR_INVAL)
                ),
                "create must reject {bad:?}"
            );
            assert!(
                matches!(
                    fs.mkdir(fs.root_dir(), &n).await,
                    Err(nfsstat3::NFS3ERR_INVAL)
                ),
                "mkdir must reject {bad:?}"
            );
            assert!(
                matches!(
                    fs.remove(fs.root_dir(), &n).await,
                    Err(nfsstat3::NFS3ERR_INVAL)
                ),
                "remove must reject {bad:?}"
            );
            assert!(
                matches!(
                    fs.rename(fs.root_dir(), &n, fs.root_dir(), &name("ok"))
                        .await,
                    Err(nfsstat3::NFS3ERR_INVAL)
                ),
                "rename(from) must reject {bad:?}"
            );
            assert!(
                matches!(
                    fs.rename(fs.root_dir(), &name("ok"), fs.root_dir(), &n)
                        .await,
                    Err(nfsstat3::NFS3ERR_INVAL)
                ),
                "rename(to) must reject {bad:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn rejects_read_write_setattr_through_symlink_to_host_file() {
        let root = tmp_root("symlink-escape");
        let outside =
            std::env::temp_dir().join(format!("init-pro-dirfs-outside-{}.txt", std::process::id()));
        std::fs::write(&outside, b"host-secret").unwrap();
        let fs = DirFs::new(root.clone());
        let target: nfspath3 = outside.to_string_lossy().as_bytes().into();
        let (lid, _) = fs
            .symlink(fs.root_dir(), &name("escape"), &target, &sattr3::default())
            .await
            .unwrap();
        assert!(matches!(
            fs.read(lid, 0, 128).await,
            Err(nfsstat3::NFS3ERR_BADTYPE)
        ));
        assert!(matches!(
            fs.write(lid, 0, b"pwn").await,
            Err(nfsstat3::NFS3ERR_BADTYPE)
        ));
        assert!(matches!(
            fs.setattr(lid, sattr3::default()).await,
            Err(nfsstat3::NFS3ERR_BADTYPE)
        ));
        // readlink continues to return the link target as POSIX expects.
        assert_eq!(
            fs.readlink(lid).await.unwrap().as_ref(),
            outside.to_string_lossy().as_bytes()
        );
        assert_eq!(std::fs::read(&outside).unwrap(), b"host-secret");
        let _ = std::fs::remove_file(&outside);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn read_handles_u64_max_offset_and_caps_count() {
        let root = tmp_root("read-overflow");
        let fs = DirFs::new(root.clone());
        let (fid, _) = fs
            .create(fs.root_dir(), &name("small.txt"), sattr3::default())
            .await
            .unwrap();
        fs.write(fid, 0, b"abc").await.unwrap();
        let (bytes, eof) = fs.read(fid, u64::MAX, u32::MAX).await.unwrap();
        assert!(bytes.is_empty());
        assert!(eof);
        let (bytes, eof) = fs.read(fid, 1, u32::MAX).await.unwrap();
        assert_eq!(bytes, b"bc");
        assert!(eof);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn rename_directory_updates_cached_descendant_paths() {
        let root = tmp_root("rename-dir");
        let fs = DirFs::new(root.clone());
        let (d1, _) = fs.mkdir(fs.root_dir(), &name("dir-a")).await.unwrap();
        let (fid, _) = fs
            .create(d1, &name("child.txt"), sattr3::default())
            .await
            .unwrap();
        fs.write(fid, 0, b"payload").await.unwrap();
        fs.rename(fs.root_dir(), &name("dir-a"), fs.root_dir(), &name("dir-b"))
            .await
            .unwrap();
        let (bytes, eof) = fs.read(fid, 0, 64).await.unwrap();
        assert_eq!(bytes, b"payload");
        assert!(eof);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn rejects_remove_rename_lookup_create_through_symlink_dir() {
        let root = tmp_root("symlink-dir-escape");
        let outside_dir =
            std::env::temp_dir().join(format!("init-pro-dirfs-outside-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&outside_dir);
        std::fs::create_dir_all(&outside_dir).unwrap();
        let victim = outside_dir.join("victim.txt");
        std::fs::write(&victim, b"do-not-touch").unwrap();

        let fs = DirFs::new(root.clone());
        let target: nfspath3 = outside_dir.to_string_lossy().as_bytes().into();
        let (lid, _) = fs
            .symlink(fs.root_dir(), &name("escape"), &target, &sattr3::default())
            .await
            .unwrap();
        let (payload_id, _) = fs
            .create(fs.root_dir(), &name("payload.txt"), sattr3::default())
            .await
            .unwrap();
        fs.write(payload_id, 0, b"evil").await.unwrap();

        assert!(matches!(
            fs.lookup(lid, &name("victim.txt")).await,
            Err(nfsstat3::NFS3ERR_NOTDIR)
        ));
        assert!(matches!(
            fs.remove(lid, &name("victim.txt")).await,
            Err(nfsstat3::NFS3ERR_NOTDIR)
        ));
        assert!(matches!(
            fs.rename(
                fs.root_dir(),
                &name("payload.txt"),
                lid,
                &name("backdoor.txt")
            )
            .await,
            Err(nfsstat3::NFS3ERR_NOTDIR)
        ));
        assert!(matches!(
            fs.rename(lid, &name("victim.txt"), fs.root_dir(), &name("exfil.txt"))
                .await,
            Err(nfsstat3::NFS3ERR_NOTDIR)
        ));
        assert!(matches!(
            fs.create(lid, &name("new.txt"), sattr3::default()).await,
            Err(nfsstat3::NFS3ERR_NOTDIR)
        ));

        assert_eq!(std::fs::read(&victim).unwrap(), b"do-not-touch");
        assert!(!outside_dir.join("backdoor.txt").exists());
        assert!(!root.join("exfil.txt").exists());
        let _ = std::fs::remove_dir_all(&outside_dir);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn root_fileid_never_collides_with_first_child() {
        let root = tmp_root("fileid-unique");
        let fs = DirFs::new(root.clone());
        let root_attr = fs.getattr(fs.root_dir()).await.unwrap();
        let (child_id, child_attr) = fs
            .create(fs.root_dir(), &name("first.txt"), sattr3::default())
            .await
            .unwrap();
        assert_eq!(root_attr.fileid, fs.root_dir());
        assert_ne!(
            root_attr.fileid, child_attr.fileid,
            "root fileid must never collide with first child fileid"
        );
        assert_eq!(child_id, child_attr.fileid);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    #[ignore]
    async fn bench_anyhome_dirfs_write() {
        let root = std::env::temp_dir().join(format!(
            "k3as-perf-anyhome-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let fs = DirFs::new(root.clone());
        let (fid, _) = fs
            .create(fs.root_dir(), &name("bench.bin"), sattr3::default())
            .await
            .unwrap();
        let chunk = vec![0x5Au8; 32 * 1024];
        let chunks = 128usize;
        let t0 = std::time::Instant::now();
        for i in 0..chunks {
            fs.write(fid, (i * chunk.len()) as u64, &chunk)
                .await
                .unwrap();
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let mb_s = ((chunks * chunk.len()) as f64 / (1024.0 * 1024.0)) / (elapsed_ms / 1000.0);
        println!(
            "BENCH_JSON: {{\"bench\":\"anyhome_nfs_write\",\"chunks\":{},\"chunk_bytes\":{},\"elapsed_ms\":{:.3},\"mb_per_sec\":{:.2}}}",
            chunks, chunk.len(), elapsed_ms, mb_s
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
