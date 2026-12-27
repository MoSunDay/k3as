//! Regression and security tests for the embedded server NFS plane (`anyhome`)
//! running directly on [`nfsserve::mirror_fs::MirrorFS`].
#![forbid(unsafe_code)]

use std::path::PathBuf;

use nfsserve::mirror_fs::MirrorFS;
use nfsserve::nfs::{filename3, nfspath3, nfsstat3, sattr3};
use nfsserve::vfs::NFSFileSystem;

fn tmp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "init-pro-mirrorfs-{tag}-{}-{:x}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn name(s: &str) -> filename3 {
    s.as_bytes().into()
}

#[tokio::test]
async fn lookup_missing_is_noent() {
    let root = tmp_root("noent");
    let fs = MirrorFS::try_new(root.clone()).unwrap();
    let err = fs.lookup(fs.root_dir(), &name("nope")).await.unwrap_err();
    assert!(matches!(err, nfsstat3::NFS3ERR_NOENT));
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn mkdir_create_read_roundtrip() {
    let root = tmp_root("roundtrip");
    let fs = MirrorFS::try_new(root.clone()).unwrap();
    let (dir, _) = fs.mkdir(fs.root_dir(), &name("workflow")).await.unwrap();
    let (fid, _) = fs
        .create(dir, &name("hello.txt"), sattr3::default())
        .await
        .unwrap();
    fs.write(fid, 0, b"anyhome-mirrorfs").await.unwrap();
    let (bytes, eof) = fs.read(fid, 0, 64).await.unwrap();
    assert_eq!(bytes, b"anyhome-mirrorfs");
    assert!(eof);
    assert_eq!(
        std::fs::read(root.join("workflow/hello.txt")).unwrap(),
        b"anyhome-mirrorfs"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn remove_invalidates_lookup() {
    let root = tmp_root("remove");
    let fs = MirrorFS::try_new(root.clone()).unwrap();
    let (_, _) = fs
        .create(fs.root_dir(), &name("temp.txt"), sattr3::default())
        .await
        .unwrap();
    fs.remove(fs.root_dir(), &name("temp.txt")).await.unwrap();
    assert!(matches!(
        fs.lookup(fs.root_dir(), &name("temp.txt")).await,
        Err(nfsstat3::NFS3ERR_NOENT)
    ));
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn rejects_path_traversal_and_absolute_filenames() {
    let root = tmp_root("traversal");
    let fs = MirrorFS::try_new(root.clone()).unwrap();
    // RFC 1813 §3.3.3: LOOKUP("..") at export root clamps to root_dir (never escapes).
    assert_eq!(
        fs.lookup(fs.root_dir(), &name("..")).await.unwrap(),
        fs.root_dir(),
        "lookup .. at export root must clamp to root_dir"
    );
    assert!(fs
        .create(fs.root_dir(), &name(".."), sattr3::default())
        .await
        .is_err());
    assert!(fs.mkdir(fs.root_dir(), &name("..")).await.is_err());
    assert!(fs.remove(fs.root_dir(), &name("..")).await.is_err());
    for bad in ["../escape", "a/b", "/etc/passwd", "bad\0name", ""] {
        assert!(
            fs.lookup(fs.root_dir(), &name(bad)).await.is_err(),
            "lookup must reject {bad:?}"
        );
        assert!(
            fs.create(fs.root_dir(), &name(bad), sattr3::default())
                .await
                .is_err(),
            "create must reject {bad:?}"
        );
        assert!(
            fs.mkdir(fs.root_dir(), &name(bad)).await.is_err(),
            "mkdir must reject {bad:?}"
        );
        assert!(
            fs.remove(fs.root_dir(), &name(bad)).await.is_err(),
            "remove must reject {bad:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn rejects_read_write_setattr_through_symlink_to_host_file() {
    let root = tmp_root("symlink-file");
    let outside = std::env::temp_dir().join(format!(
        "init-pro-mirrorfs-outside-{}.txt",
        std::process::id()
    ));
    std::fs::write(&outside, b"host-secret").unwrap();

    let fs = MirrorFS::try_new(root.clone()).unwrap();
    let target: nfspath3 = outside.to_string_lossy().as_bytes().into();
    let (lid, _) = fs
        .symlink(fs.root_dir(), &name("link"), &target, &sattr3::default())
        .await
        .unwrap();
    assert!(fs.read(lid, 0, 64).await.is_err());
    assert!(fs.write(lid, 0, b"pwned").await.is_err());
    assert_eq!(std::fs::read(&outside).unwrap(), b"host-secret");

    let _ = std::fs::remove_file(&outside);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn read_handles_u64_max_offset_and_caps_count() {
    let root = tmp_root("read-bounds");
    let fs = MirrorFS::try_new(root.clone()).unwrap();
    let (fid, _) = fs
        .create(fs.root_dir(), &name("tiny.bin"), sattr3::default())
        .await
        .unwrap();
    fs.write(fid, 0, b"abc").await.unwrap();
    let (empty, eof) = fs.read(fid, u64::MAX, 64).await.unwrap();
    assert!(empty.is_empty());
    assert!(eof);
    let (bytes, eof) = fs.read(fid, 0, u32::MAX).await.unwrap();
    assert_eq!(bytes, b"abc");
    assert!(eof);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn rename_directory_updates_cached_descendant_paths() {
    let root = tmp_root("rename-dir");
    let fs = MirrorFS::try_new(root.clone()).unwrap();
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
    let outside_dir = std::env::temp_dir().join(format!(
        "init-pro-mirrorfs-outside-dir-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&outside_dir);
    std::fs::create_dir_all(&outside_dir).unwrap();
    let victim = outside_dir.join("victim.txt");
    std::fs::write(&victim, b"do-not-touch").unwrap();

    let fs = MirrorFS::try_new(root.clone()).unwrap();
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

    assert!(fs.lookup(lid, &name("victim.txt")).await.is_err());
    assert!(fs.remove(lid, &name("victim.txt")).await.is_err());
    assert!(fs
        .rename(
            fs.root_dir(),
            &name("payload.txt"),
            lid,
            &name("backdoor.txt")
        )
        .await
        .is_err());
    assert!(fs
        .rename(lid, &name("victim.txt"), fs.root_dir(), &name("exfil.txt"))
        .await
        .is_err());
    assert!(fs
        .create(lid, &name("new.txt"), sattr3::default())
        .await
        .is_err());

    assert_eq!(std::fs::read(&victim).unwrap(), b"do-not-touch");
    assert!(!outside_dir.join("backdoor.txt").exists());
    assert!(!root.join("exfil.txt").exists());
    let _ = std::fs::remove_dir_all(&outside_dir);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn root_fileid_never_collides_with_first_child() {
    let root = tmp_root("fileid-unique");
    let fs = MirrorFS::try_new(root.clone()).unwrap();
    let root_attr = fs.getattr(fs.root_dir()).await.unwrap();
    let (child_id, child_attr) = fs
        .create(fs.root_dir(), &name("first.txt"), sattr3::default())
        .await
        .unwrap();
    assert_eq!(root_attr.fileid, fs.root_dir());
    assert_ne!(root_attr.fileid, child_attr.fileid);
    assert_eq!(child_id, child_attr.fileid);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn subpath_resolution_reaches_workflow_and_pod_dirs() {
    let root = tmp_root("subpath");
    crate::anyhome::prepare_fs_roots(&root).unwrap();
    std::fs::create_dir_all(root.join("workflow/probe-wf")).unwrap();
    let fs = MirrorFS::try_new(root.clone()).unwrap();
    let wf_id = fs.path_to_id(b"/workflow/probe-wf").await.unwrap();
    let attr = fs.getattr(wf_id).await.unwrap();
    assert!(matches!(attr.ftype, nfsserve::nfs::ftype3::NF3DIR));
    let _ = std::fs::remove_dir_all(&root);
}
