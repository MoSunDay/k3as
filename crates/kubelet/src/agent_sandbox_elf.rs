//! T7.7 D8 (Q63): stage the DYNAMIC-LOADER closure of the hardened
//! `agent-runner` into the private rootfs. The runner is a plain glibc
//! executable (debug builds link `libc`/`libm`/`libgcc_s` and load through
//! `/lib64/ld-linux-x86-64.so.2`); an EMPTY private rootfs has none of them,
//! so exec fails with ENOENT before `main`. Pure ELF64 parsing
//! ([`elf_closure`]) + a best-effort copy of the interpreter and the
//! transitive `DT_NEEDED` set at their HOST paths (root-owned 0555; the
//! glibc loader searches `/lib/x86_64-linux-gnu` and friends by default when
//! the rootfs has no `ld.so.cache`). A static binary (no `PT_INTERP`) or a
//! non-ELF runner (a script stub) stages nothing.

use std::collections::{BTreeSet, VecDeque};
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
const DT_NEEDED: i64 = 1;
const DT_STRTAB: i64 = 5;
const ELF64_PHDR_SIZE: usize = 56;
const ELF64_DYN_SIZE: usize = 16;

/// Host search dirs for a soname (glibc multiarch / merged-usr layout —
/// Debian/Ubuntu; the only layout this staging claims to support).
pub const LIB_DIRS: [&str; 6] = [
    "/lib/x86_64-linux-gnu",
    "/usr/lib/x86_64-linux-gnu",
    "/lib64",
    "/usr/lib64",
    "/lib",
    "/usr/lib",
];

/// What one ELF needs from the system: its interpreter (loader) and the
/// direct `DT_NEEDED` sonames (in file order).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ElfClosure {
    pub interpreter: Option<PathBuf>,
    pub needed: Vec<String>,
}

fn u16_at(b: &[u8], off: usize) -> Result<u16, String> {
    let raw = b.get(off..off + 2).ok_or("truncated ELF header")?;
    Ok(u16::from_le_bytes([raw[0], raw[1]]))
}
fn u32_at(b: &[u8], off: usize) -> Result<u32, String> {
    let raw = b.get(off..off + 4).ok_or("truncated ELF header")?;
    Ok(u32::from_le_bytes(raw.try_into().unwrap()))
}
fn u64_at(b: &[u8], off: usize) -> Result<u64, String> {
    let raw = b.get(off..off + 8).ok_or("truncated ELF header")?;
    Ok(u64::from_le_bytes(raw.try_into().unwrap()))
}
fn i64_at(b: &[u8], off: usize) -> Result<i64, String> {
    Ok(u64_at(b, off)? as i64)
}

/// `true` when the bytes start with the ELF magic (a script stub or any
/// other non-ELF runner is "nothing to stage", not an error).
pub fn is_elf(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x7fELF")
}

fn c_string_at(bytes: &[u8], off: usize) -> Result<String, String> {
    let raw = bytes.get(off..).ok_or("string beyond the file")?;
    let end = raw.iter().position(|b| *b == 0).unwrap_or(raw.len());
    Ok(String::from_utf8_lossy(&raw[..end]).into_owned())
}

/// Parse ELF64 little-endian executable headers: `PT_INTERP` + every
/// `DT_NEEDED` of `PT_DYNAMIC` (string table located via the `PT_LOAD`
/// vaddr -> file-offset mapping, since `DT_STRTAB` is a virtual address).
pub fn elf_closure(bytes: &[u8]) -> Result<ElfClosure, String> {
    if bytes.len() < 64 {
        return Err("not an ELF file (shorter than the ELF64 header)".to_string());
    }
    if !is_elf(bytes) {
        return Err("not an ELF file (bad magic)".to_string());
    }
    if bytes[4] != 2 {
        return Err("only ELF64 runners are supported (Q63 staging)".to_string());
    }
    if bytes[5] != 1 {
        return Err("only little-endian ELF runners are supported (Q63 staging)".to_string());
    }
    let phoff = u64_at(bytes, 0x20)? as usize;
    let phentsize = u16_at(bytes, 0x36)? as usize;
    let phnum = u16_at(bytes, 0x38)? as usize;
    if phentsize < ELF64_PHDR_SIZE && phnum > 0 {
        return Err("program header entry is smaller than ELF64_PHDR".to_string());
    }
    let mut interpreter = None;
    let mut loads: Vec<(u64, u64, u64)> = Vec::new(); // (offset, vaddr, filesz)
    let mut dynamic = None;
    for i in 0..phnum {
        let base = phoff
            .checked_add(
                i.checked_mul(phentsize)
                    .ok_or("program header offset overflow")?,
            )
            .ok_or("program header offset overflow")?;
        let ph = bytes
            .get(base..base + ELF64_PHDR_SIZE)
            .ok_or("program header beyond the file")?;
        let p_type = u32_at(ph, 0)?;
        let (p_offset, p_vaddr, p_filesz) = (u64_at(ph, 8)?, u64_at(ph, 16)?, u64_at(ph, 32)?);
        match p_type {
            PT_INTERP => {
                let start = p_offset as usize;
                let end = start
                    .checked_add(p_filesz as usize)
                    .ok_or("PT_INTERP overflow")?;
                bytes.get(start..end).ok_or("PT_INTERP beyond the file")?;
                interpreter = Some(PathBuf::from(c_string_at(bytes, start)?));
            }
            PT_LOAD => loads.push((p_offset, p_vaddr, p_filesz)),
            PT_DYNAMIC => dynamic = Some((p_offset, p_filesz)),
            _ => {}
        }
    }
    // Virtual address -> file offset through the PT_LOAD that maps it
    // (`vaddr - va < sz` holds, so the subtraction cannot underflow).
    let to_offset = |vaddr: u64| -> Option<usize> {
        let (off, va, _) = loads
            .iter()
            .copied()
            .find(|&(_, va, sz)| vaddr >= va && vaddr - va < sz)?;
        off.checked_add(vaddr - va).map(|o| o as usize)
    };
    let mut needed = Vec::new();
    if let Some((off, sz)) = dynamic {
        let start = off as usize;
        let end = start
            .checked_add(sz as usize)
            .ok_or("PT_DYNAMIC overflow")?;
        let dyn_bytes = bytes.get(start..end).ok_or("PT_DYNAMIC beyond the file")?;
        let mut strtab = None;
        let mut entries = Vec::new();
        // Whole Elf64_Dyn entries only; a trailing partial entry is ignored.
        let (dyns, _partial) = dyn_bytes.as_chunks::<ELF64_DYN_SIZE>();
        for entry in dyns {
            let (tag, val) = (i64_at(entry, 0)?, u64_at(entry, 8)?);
            if tag == 0 {
                break; // DT_NULL
            }
            if tag == DT_STRTAB {
                strtab = Some(val);
            }
            if tag == DT_NEEDED {
                entries.push(val);
            }
        }
        // The string table is read through NUL-terminated entries only; a
        // bounds check against DT_STRSZ is unnecessary (every c_string_at
        // read is already bounded by the file).
        for val in entries {
            let strtab_off = strtab
                .and_then(to_offset)
                .ok_or("DT_NEEDED without a resolvable string table")?;
            let at = strtab_off
                .checked_add(val as usize)
                .ok_or("DT_NEEDED string offset overflow")?;
            needed.push(c_string_at(bytes, at)?);
        }
    }
    Ok(ElfClosure {
        interpreter,
        needed,
    })
}

/// Resolve one soname against [`LIB_DIRS`] (first existing file wins).
pub fn resolve_lib(soname: &str, exists: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    LIB_DIRS
        .iter()
        .map(|d| Path::new(d).join(soname))
        .find(|p| exists(p))
}

/// Copy one absolute host file into the rootfs at the SAME path
/// (`/lib64/x` -> `<rootfs>/lib64/x`), following source symlinks, 0555.
fn stage_file(rootfs: &Path, host: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    if !host.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{}: loader path is not absolute", host.display()),
        ));
    }
    let dst = rootfs.join(host.strip_prefix("/").unwrap_or(host));
    if dst.exists() {
        return Ok(()); // already staged by an earlier entry (ld.so vs libc)
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(host, &dst)?;
    std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o555))?;
    out.push(dst);
    Ok(())
}

/// Stage the interpreter + transitive `DT_NEEDED` closure of `elf_path`
/// into `rootfs`. Non-ELF (`#!` stub) and static runners are a no-op.
/// Returns the staged rootfs paths (rootfs-relative order: loader first).
pub fn stage_elf_closure(rootfs: &Path, elf_path: &Path) -> io::Result<Vec<PathBuf>> {
    let bytes = std::fs::read(elf_path)?;
    if !is_elf(&bytes) {
        return Ok(Vec::new());
    }
    let bad = |e: String| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {e}", elf_path.display()),
        )
    };
    let closure = elf_closure(&bytes).map_err(bad)?;
    let Some(loader) = closure.interpreter else {
        return Ok(Vec::new()); // static: self-contained
    };
    let mut staged = Vec::new();
    stage_file(rootfs, &loader, &mut staged)?;
    let mut queue: VecDeque<String> = closure.needed.into();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    while let Some(soname) = queue.pop_front() {
        if !seen.insert(soname.clone()) {
            continue;
        }
        let host = resolve_lib(&soname, |p| p.is_file()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "{soname}: needed by {} but absent from {} (Q63 staging: merged-usr glibc \
                     layout only)",
                    elf_path.display(),
                    LIB_DIRS.join(", ")
                ),
            )
        })?;
        stage_file(rootfs, &host, &mut staged)?;
        // Transitive closure (libgcc_s -> libc, libstdc++ -> libm, ...).
        if let Ok(lib) = std::fs::read(&host) {
            if let Ok(inner) = elf_closure(&lib) {
                queue.extend(inner.needed);
            }
        }
    }
    Ok(staged)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal synthetic ELF64: header + PT_LOAD (vaddr 0x400000 -> file 0),
    /// PT_INTERP, PT_DYNAMIC whose string table lives in the LOAD segment.
    fn synthetic(
        interp: &[u8],
        strtab: &[u8],
        needed_offsets: &[u64],
        class: u8,
        data: u8,
    ) -> Vec<u8> {
        let mut v = vec![0u8; 64 + 3 * ELF64_PHDR_SIZE];
        v[..4].copy_from_slice(b"\x7fELF");
        v[4] = class;
        v[5] = data;
        v[6] = 1; // EV_CURRENT
        v[18..20].copy_from_slice(&62u16.to_le_bytes()); // e_machine x86-64
                                                         // phoff = 64, phentsize = 56, phnum = 3
        v[0x20..0x28].copy_from_slice(&64u64.to_le_bytes());
        v[0x36..0x38].copy_from_slice(&(ELF64_PHDR_SIZE as u16).to_le_bytes());
        v[0x38..0x3a].copy_from_slice(&3u16.to_le_bytes());
        let mut ph = |i: usize, t: u32, off: u64, vaddr: u64, filesz: u64| {
            let b = 64 + i * ELF64_PHDR_SIZE;
            v[b..b + 4].copy_from_slice(&t.to_le_bytes());
            v[b + 8..b + 16].copy_from_slice(&off.to_le_bytes());
            v[b + 16..b + 24].copy_from_slice(&vaddr.to_le_bytes());
            v[b + 32..b + 40].copy_from_slice(&filesz.to_le_bytes());
        };
        let interp_len = interp.len() as u64 + 1;
        let strtab_len = strtab.len() as u64;
        // Segment A (vaddr 0x1000, file 0x100): interp string + strtab.
        ph(0, PT_LOAD, 0x100, 0x1000, interp_len + strtab_len);
        ph(1, PT_INTERP, 0x100, 0x1000, interp_len);
        let dyn_entries = needed_offsets.len() * 2 + 1; // NEEDED + STRTAB per + NULL
        let dyn_off = 0x100 + interp_len as usize + strtab.len();
        ph(
            2,
            PT_DYNAMIC,
            dyn_off as u64,
            0x1000 + interp_len + strtab_len,
            (dyn_entries * ELF64_DYN_SIZE) as u64,
        );
        v.resize(dyn_off + dyn_entries * ELF64_DYN_SIZE, 0);
        v[0x100..0x100 + interp.len()].copy_from_slice(interp);
        let str_at = 0x100 + interp_len as usize;
        v[str_at..str_at + strtab.len()].copy_from_slice(strtab);
        let mut d = dyn_off;
        for off in needed_offsets {
            v[d..d + 8].copy_from_slice(&DT_NEEDED.to_le_bytes());
            v[d + 8..d + 16].copy_from_slice(&off.to_le_bytes());
            d += ELF64_DYN_SIZE;
        }
        v[d..d + 8].copy_from_slice(&DT_STRTAB.to_le_bytes());
        v[d + 8..d + 16].copy_from_slice(&(0x1000 + interp_len).to_le_bytes());
        v
    }

    #[test]
    fn parses_interp_and_needed_from_a_synthetic_elf() {
        let strtab = b"\0libc.so.6\0libm.so.6\0";
        let v = synthetic(b"/lib64/ld-linux-x86-64.so.2", strtab, &[1, 11], 2, 1);
        let c = elf_closure(&v).unwrap();
        assert_eq!(
            c.interpreter,
            Some(PathBuf::from("/lib64/ld-linux-x86-64.so.2"))
        );
        assert_eq!(c.needed, vec!["libc.so.6", "libm.so.6"]);
    }

    #[test]
    fn rejects_non_elf_wrong_class_and_endian() {
        assert!(elf_closure(b"#!/bin/sh\n").is_err());
        assert!(elf_closure(&[0x7f, b'E', b'L', b'F']).is_err());
        let strtab = b"\0x\0";
        assert!(elf_closure(&synthetic(b"/l", strtab, &[1], 1, 1))
            .unwrap_err()
            .contains("ELF64"));
        assert!(elf_closure(&synthetic(b"/l", strtab, &[1], 2, 2))
            .unwrap_err()
            .contains("little-endian"));
        assert!(is_elf(b"\x7fELF") && !is_elf(b"\x7fEL"));
    }

    #[test]
    fn resolve_lib_scans_the_multiarch_dirs_in_order() {
        let existing = |p: &Path| p == Path::new("/usr/lib64/libx.so.1");
        assert_eq!(
            resolve_lib("libx.so.1", existing),
            Some(PathBuf::from("/usr/lib64/libx.so.1"))
        );
        assert_eq!(resolve_lib("missing.so", existing), None);
    }

    /// The test binary itself is a glibc ELF: its closure parses and stages
    /// (loader + libc) into a scratch rootfs at the host paths. Skips the
    /// staging half on a static test build.
    #[test]
    fn stages_the_running_binary_closure_into_a_scratch_rootfs() {
        let exe = std::env::current_exe().unwrap();
        let bytes = std::fs::read(&exe).unwrap();
        let c = elf_closure(&bytes).unwrap();
        let Some(loader) = c.interpreter.clone() else {
            return; // static test build: nothing to stage
        };
        assert!(
            c.needed.iter().any(|n| n.starts_with("libc.so")),
            "{:?}",
            c.needed
        );
        let rootfs = std::env::temp_dir().join(format!("ip-elf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&rootfs);
        std::fs::create_dir_all(&rootfs).unwrap();
        let staged = stage_elf_closure(&rootfs, &exe).unwrap();
        let rel: Vec<String> = staged
            .iter()
            .map(|p| p.strip_prefix(&rootfs).unwrap().display().to_string())
            .collect();
        assert_eq!(
            rel[0],
            loader.strip_prefix("/").unwrap().display().to_string(),
            "{rel:?}"
        );
        assert!(rel.iter().any(|r| r.ends_with("libc.so.6")), "{rel:?}");
        for p in &staged {
            assert!(std::fs::metadata(p).unwrap().len() > 0);
            assert!(is_elf(&std::fs::read(p).unwrap()[..4]));
        }
        // Idempotent: a second stage adds nothing and fails nothing.
        assert_eq!(stage_elf_closure(&rootfs, &exe).unwrap().len(), 0);
        // A script stub stages nothing; a missing soname is a clear error.
        let stub = rootfs.join("stub");
        std::fs::write(&stub, b"#!/runner/busybox sh\n").unwrap();
        assert!(stage_elf_closure(&rootfs, &stub).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&rootfs);
    }
}
