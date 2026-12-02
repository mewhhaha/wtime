//! C compiler discovery, environment probes, and fingerprints.

use super::Res;
use crate::sha256::Sha256;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

#[cfg(unix)]
type FileStamp = (u64, u64, u64, i64, i64, i64, i64);
#[cfg(not(unix))]
type FileStamp = (u64, u64, u32);

fn file_stamp(canon: &Path) -> Res<FileStamp> {
    let meta = fs::metadata(canon).map_err(|e| format!("stat {}: {e}", canon.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok((
            meta.dev(),
            meta.ino(),
            meta.len(),
            meta.mtime(),
            meta.mtime_nsec(),
            meta.ctime(),
            meta.ctime_nsec(),
        ))
    }
    #[cfg(not(unix))]
    {
        let (secs, nanos) = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or((0, 0), |d| (d.as_secs(), d.subsec_nanos()));
        Ok((meta.len(), secs, nanos))
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn is_bare_prog_name(s: &str) -> bool {
    !s.is_empty()
        && !s.contains(std::path::MAIN_SEPARATOR)
        && !s.contains('/')
        && s != "."
        && s != ".."
}

pub(crate) fn find_in_path(name: &str) -> Option<PathBuf> {
    if !is_bare_prog_name(name) {
        return None;
    }
    let path_var = crate::build::sanitized_path_env()?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Inspects an ELF64 Linux x86-64 shared library for `NT_GNU_PROPERTY_TYPE_0` carrying
/// `GNU_PROPERTY_X86_FEATURE_1_SHSTK` (used by both the link-level CET probe and post-link DSO check).
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) fn elf64_has_x86_shstk_property(elf: &[u8]) -> bool {
    if elf.len() < 64 || &elf[0..4] != b"\x7fELF" || elf[4] != 2 || elf[5] != 1 {
        return false;
    }
    let e_machine = u16::from_le_bytes(elf[18..20].try_into().unwrap());
    if e_machine != 62 {
        return false;
    }
    let Ok(e_phoff) = usize::try_from(u64::from_le_bytes(elf[32..40].try_into().unwrap())) else {
        return false;
    };
    let e_phentsize = usize::from(u16::from_le_bytes(elf[54..56].try_into().unwrap()));
    if e_phentsize < 56 {
        return false;
    }
    let e_phnum = usize::from(u16::from_le_bytes(elf[56..58].try_into().unwrap()));
    const PT_NOTE: u32 = 4;
    const PT_GNU_PROPERTY: u32 = 0x6474_e553;
    const NT_GNU_PROPERTY_TYPE_0: u32 = 5;
    const GNU_PROPERTY_X86_FEATURE_1_AND: u32 = 0xc000_0002;
    const GNU_PROPERTY_X86_FEATURE_1_SHSTK: u32 = 1 << 1;
    let align_up = |v: usize, a: usize| v.checked_add(a - 1).map(|x| x & !(a - 1));
    for i in 0..e_phnum {
        let Some(off) = i
            .checked_mul(e_phentsize)
            .and_then(|d| e_phoff.checked_add(d))
        else {
            break;
        };
        let Some(ph_end) = off.checked_add(56) else {
            break;
        };
        if ph_end > elf.len() {
            break;
        }
        let p_type = u32::from_le_bytes(elf[off..off + 4].try_into().unwrap());
        if p_type != PT_NOTE && p_type != PT_GNU_PROPERTY {
            continue;
        }
        let Ok(p_offset) = usize::try_from(u64::from_le_bytes(
            elf[off + 8..off + 16].try_into().unwrap(),
        )) else {
            continue;
        };
        let Ok(p_filesz) = usize::try_from(u64::from_le_bytes(
            elf[off + 32..off + 40].try_into().unwrap(),
        )) else {
            continue;
        };
        let Ok(p_align) = usize::try_from(u64::from_le_bytes(
            elf[off + 48..off + 56].try_into().unwrap(),
        )) else {
            continue;
        };
        let note_align = if p_type == PT_GNU_PROPERTY || p_align >= 8 {
            8
        } else {
            4
        };
        let mut cur = p_offset;
        let end = p_offset.saturating_add(p_filesz).min(elf.len());
        while let Some(name_start) = cur.checked_add(12) {
            if name_start > end {
                break;
            }
            let Ok(namesz) =
                usize::try_from(u32::from_le_bytes(elf[cur..cur + 4].try_into().unwrap()))
            else {
                break;
            };
            let Ok(descsz) = usize::try_from(u32::from_le_bytes(
                elf[cur + 4..cur + 8].try_into().unwrap(),
            )) else {
                break;
            };
            let ntype = u32::from_le_bytes(elf[cur + 8..cur + 12].try_into().unwrap());
            let Some(name_end) = name_start.checked_add(namesz) else {
                break;
            };
            let Some(desc_start) = align_up(name_end, note_align) else {
                break;
            };
            let Some(desc_end) = desc_start.checked_add(descsz) else {
                break;
            };
            if desc_end > end {
                break;
            }
            if ntype == NT_GNU_PROPERTY_TYPE_0 && &elf[name_start..name_end] == b"GNU\0" {
                let mut p = desc_start;
                while let Some(data_start) = p.checked_add(8) {
                    if data_start > desc_end {
                        break;
                    }
                    let pr_type = u32::from_le_bytes(elf[p..p + 4].try_into().unwrap());
                    let Ok(pr_datasz) =
                        usize::try_from(u32::from_le_bytes(elf[p + 4..p + 8].try_into().unwrap()))
                    else {
                        break;
                    };
                    let Some(data_end) = data_start.checked_add(pr_datasz) else {
                        break;
                    };
                    if data_end > desc_end {
                        break;
                    }
                    if pr_type == GNU_PROPERTY_X86_FEATURE_1_AND && pr_datasz == 4 {
                        let bits =
                            u32::from_le_bytes(elf[data_start..data_start + 4].try_into().unwrap());
                        if (bits & GNU_PROPERTY_X86_FEATURE_1_SHSTK) != 0 {
                            return true;
                        }
                    }
                    let Some(next_p) = align_up(data_end, 8) else {
                        break;
                    };
                    p = next_p;
                }
            }
            let Some(next_cur) = align_up(desc_end, note_align) else {
                break;
            };
            cur = next_cur;
        }
    }
    false
}

type WatchedFile = (PathBuf, PathBuf, FileStamp);

const SYS_HEADER_PROBE_C: &[u8] = b"#if defined(__linux__) && !defined(_GNU_SOURCE)\n\
#define _GNU_SOURCE\n\
#endif\n\
#include <stdint.h>\n\
#include <stddef.h>\n\
#include <stdlib.h>\n\
#include <string.h>\n\
#include <math.h>\n\
#if defined(__linux__)\n\
#include <pthread.h>\n\
#endif\n";

const LINK_PROBE_C: &[u8] = b"#if defined(__linux__) && !defined(_GNU_SOURCE)\n\
#define _GNU_SOURCE\n\
#endif\n\
#include <math.h>\n\
#include <stdlib.h>\n\
#include <string.h>\n\
#if defined(__linux__)\n\
#include <pthread.h>\n\
#endif\n\
int wt_cet_probe(size_t n) {\n\
    void *p = malloc(n ? n : 1);\n\
    if (!p) return 0;\n\
    memset(p, 0, 1);\n\
    int r = memcmp(p, p, 1);\n\
    free(p);\n\
    volatile float x = (float)n + 0.5f;\n\
    r += (int)truncf(x);\n\
#if defined(__linux__)\n\
    pthread_attr_t a;\n\
    if (pthread_getattr_np(pthread_self(), &a) == 0) pthread_attr_destroy(&a);\n\
#endif\n\
    return r;\n\
}\n";

pub(super) fn hash_field(h: &mut Sha256, tag: &str, bytes: &[u8]) {
    h.update(tag.as_bytes());
    h.update(&(bytes.len() as u64).to_le_bytes());
    h.update(bytes);
}

fn stamp_len(stamp: FileStamp) -> u64 {
    #[cfg(unix)]
    {
        stamp.2
    }
    #[cfg(not(unix))]
    {
        stamp.0
    }
}

fn hash_stamp(h: &mut Sha256, stamp: FileStamp) {
    #[cfg(unix)]
    {
        h.update(&stamp.0.to_le_bytes());
        h.update(&stamp.1.to_le_bytes());
        h.update(&stamp.2.to_le_bytes());
        h.update(&stamp.3.to_le_bytes());
        h.update(&stamp.4.to_le_bytes());
        h.update(&stamp.5.to_le_bytes());
        h.update(&stamp.6.to_le_bytes());
    }
    #[cfg(not(unix))]
    {
        h.update(&stamp.0.to_le_bytes());
        h.update(&stamp.1.to_le_bytes());
        h.update(&stamp.2.to_le_bytes());
    }
}

/// Resolves an auxiliary toolchain program via `cc -print-prog-name=<prog>` (with `PATH` fallback
/// when `allow_path_fallback` is true). Fails closed on non-zero exit or relative non-bare paths;
/// only returns `Ok(None)` when the driver reports an unfound bare name and `!allow_path_fallback`.
fn resolve_driver_prog(
    cc_path: &Path,
    prog: &str,
    allow_path_fallback: bool,
    deadline: Option<Instant>,
) -> Res<Option<WatchedFile>> {
    let mut cmd = clean_cc_command(cc_path);
    cmd.arg(format!("-print-prog-name={prog}"));
    let out = crate::build::run_cmd_capture_with_deadline(
        cmd,
        &format!("{} -print-prog-name={prog}", cc_path.display()),
        deadline,
    )?;
    if !out.status.success() {
        return Err(format!(
            "{} -print-prog-name={prog} failed ({}): {}",
            cc_path.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let printed = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let candidate = if printed.is_empty() {
        return Err(format!(
            "{} -print-prog-name={prog} returned empty output",
            cc_path.display()
        ));
    } else if is_bare_prog_name(&printed) {
        if allow_path_fallback {
            find_in_path(&printed).or_else(|| find_in_path(prog))
        } else {
            return Ok(None);
        }
    } else {
        let p = PathBuf::from(&printed);
        if !p.is_absolute() || !is_executable_file(&p) {
            return Err(format!(
                "{} -print-prog-name={prog} returned non-absolute or non-executable path {printed:?}",
                cc_path.display()
            ));
        }
        Some(p)
    };
    let Some(cand) = candidate else {
        return Ok(None);
    };
    let canon = fs::canonicalize(&cand)
        .map_err(|e| format!("canonicalizing {prog} {}: {e}", cand.display()))?;
    let stamp = file_stamp(&canon)?;
    Ok(Some((cand, canon, stamp)))
}

/// Resolves the actual linker binary invoked by the C compiler driver (`ld.lld` when `-fuse-ld=lld`
/// is used, otherwise `ld` via `cc -print-prog-name=<linker>` with `PATH` fallback).
fn resolve_driver_linker(
    cc_path: &Path,
    has_lld: bool,
    deadline: Option<Instant>,
) -> Res<WatchedFile> {
    let prog = if has_lld { "ld.lld" } else { "ld" };
    resolve_driver_prog(cc_path, prog, true, deadline)?.ok_or_else(|| {
        format!(
            "could not resolve driver linker {prog} for C compiler {}",
            cc_path.display()
        )
    })
}

/// Inspects `elf_path` on Linux using checked seek-based ELF64 program-header parsing (zero fixed
/// prefix cap), distinguishing non-ELF scripts (`Ok(None)`), static ELF binaries (`Ok(None)`),
/// dynamic ELF binaries (`Ok(Some(interp_path))`), and malformed/unreadable/unsupported dynamic ELFs (`Err`).
#[cfg(target_os = "linux")]
fn elf64_pt_interp(elf_path: &Path) -> Res<Option<PathBuf>> {
    let mut f =
        fs::File::open(elf_path).map_err(|e| format!("opening {}: {e}", elf_path.display()))?;
    let file_len = f
        .metadata()
        .map_err(|e| format!("stat {}: {e}", elf_path.display()))?
        .len();
    if file_len < 4 {
        return Ok(None);
    }
    let mut magic = [0u8; 4];
    std::io::Read::read_exact(&mut f, &mut magic)
        .map_err(|e| format!("reading {}: {e}", elf_path.display()))?;
    if &magic != b"\x7fELF" {
        return Ok(None);
    }
    if file_len < 64 {
        return Err(format!(
            "{}: truncated ELF header ({file_len} bytes)",
            elf_path.display()
        ));
    }
    std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(0))
        .map_err(|e| format!("seeking {}: {e}", elf_path.display()))?;
    let mut ehdr = [0u8; 64];
    std::io::Read::read_exact(&mut f, &mut ehdr)
        .map_err(|e| format!("reading ELF header {}: {e}", elf_path.display()))?;
    if ehdr[4] != 2 || ehdr[5] != 1 {
        return Err(format!(
            "{}: unsupported ELF class/endianness ({}, {}) for shared-library tracking",
            elf_path.display(),
            ehdr[4],
            ehdr[5]
        ));
    }
    let e_phoff = u64::from_le_bytes(ehdr[32..40].try_into().unwrap());
    let e_phentsize = u64::from(u16::from_le_bytes(ehdr[54..56].try_into().unwrap()));
    let e_phnum = u64::from(u16::from_le_bytes(ehdr[56..58].try_into().unwrap()));
    if e_phnum == 0 {
        return Ok(None);
    }
    if e_phentsize < 56 || e_phnum > 4096 {
        return Err(format!(
            "{}: invalid ELF program header table (phentsize={e_phentsize}, phnum={e_phnum})",
            elf_path.display()
        ));
    }
    let ph_table_bytes = e_phentsize
        .checked_mul(e_phnum)
        .ok_or_else(|| format!("{}: ELF program header size overflow", elf_path.display()))?;
    let ph_end = e_phoff
        .checked_add(ph_table_bytes)
        .ok_or_else(|| format!("{}: ELF program header offset overflow", elf_path.display()))?;
    if ph_end > file_len {
        return Err(format!(
            "{}: ELF program headers exceed file size",
            elf_path.display()
        ));
    }
    std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(e_phoff))
        .map_err(|e| format!("seeking phdrs in {}: {e}", elf_path.display()))?;
    let mut phdrs = vec![0u8; usize::try_from(ph_table_bytes).map_err(|_| "phdr size overflow")?];
    std::io::Read::read_exact(&mut f, &mut phdrs)
        .map_err(|e| format!("reading phdrs in {}: {e}", elf_path.display()))?;
    const PT_DYNAMIC: u32 = 2;
    const PT_INTERP: u32 = 3;
    let stride = usize::try_from(e_phentsize).map_err(|_| "phentsize overflow")?;
    let mut has_dynamic = false;
    let mut interp_span: Option<(u64, u64)> = None;
    for i in 0..usize::try_from(e_phnum).map_err(|_| "phnum overflow")? {
        let off = i * stride;
        let p_type = u32::from_le_bytes(phdrs[off..off + 4].try_into().unwrap());
        if p_type == PT_DYNAMIC {
            has_dynamic = true;
        } else if p_type == PT_INTERP {
            let p_offset = u64::from_le_bytes(phdrs[off + 8..off + 16].try_into().unwrap());
            let p_filesz = u64::from_le_bytes(phdrs[off + 32..off + 40].try_into().unwrap());
            interp_span = Some((p_offset, p_filesz));
        }
    }
    let Some((p_offset, p_filesz)) = interp_span else {
        if has_dynamic {
            return Err(format!(
                "{}: dynamic ELF has PT_DYNAMIC but no PT_INTERP",
                elf_path.display()
            ));
        }
        return Ok(None);
    };
    if p_filesz == 0
        || p_filesz > 4096
        || p_offset.checked_add(p_filesz).is_none_or(|e| e > file_len)
    {
        return Err(format!(
            "{}: invalid PT_INTERP span ({p_offset}, {p_filesz})",
            elf_path.display()
        ));
    }
    std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(p_offset))
        .map_err(|e| format!("seeking PT_INTERP in {}: {e}", elf_path.display()))?;
    let mut raw = vec![0u8; usize::try_from(p_filesz).map_err(|_| "PT_INTERP size overflow")?];
    std::io::Read::read_exact(&mut f, &mut raw)
        .map_err(|e| format!("reading PT_INTERP in {}: {e}", elf_path.display()))?;
    let trimmed = raw.split(|&b| b == 0).next().unwrap_or(&raw);
    let s = std::str::from_utf8(trimmed)
        .map_err(|_| format!("{}: non-UTF-8 PT_INTERP path", elf_path.display()))?;
    let p = PathBuf::from(s);
    if !p.is_absolute() || !is_executable_file(&p) {
        return Err(format!(
            "{}: PT_INTERP {s:?} is not an absolute executable",
            elf_path.display()
        ));
    }
    Ok(Some(p))
}

/// Resolves all transitive dynamic shared libraries of `elf_path` using its own ELF64 `PT_INTERP`
/// dynamic linker (`<interp> --list <elf>`, which never executes the target binary) under a clean
/// sanitized environment, failing closed on any unresolved/non-absolute library line and also
/// watching `/etc/ld.so.cache` when present.
fn probe_dynamic_shared_libs(elf_path: &Path, deadline: Option<Instant>) -> Res<Vec<WatchedFile>> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (elf_path, deadline);
        Ok(Vec::new())
    }
    #[cfg(target_os = "linux")]
    {
        let Some(interp) = elf64_pt_interp(elf_path)? else {
            return Ok(Vec::new());
        };
        let mut cmd = clean_cc_command(&interp);
        cmd.arg("--list").arg(elf_path);
        let out = crate::build::run_cmd_capture_with_deadline(
            cmd,
            &format!("{} --list {}", interp.display(), elf_path.display()),
            deadline,
        )?;
        if !out.status.success() {
            return Err(format!(
                "{} --list {} failed: {}",
                interp.display(),
                elf_path.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let mut libs = Vec::new();
        let interp_canon = fs::canonicalize(&interp)
            .map_err(|e| format!("canonicalizing dynamic linker {}: {e}", interp.display()))?;
        let interp_stamp = file_stamp(&interp_canon)?;
        libs.push((interp, interp_canon, interp_stamp));
        for raw_line in String::from_utf8_lossy(&out.stdout).lines() {
            let line = raw_line.trim();
            if line.is_empty()
                || line.starts_with("linux-vdso.")
                || line.starts_with("linux-gate.")
                || line == "statically linked"
                || (line.starts_with("(0x")
                    && line.ends_with(')')
                    && line.len() > 4
                    && line[3..line.len() - 1]
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit()))
            {
                continue;
            }
            let rhs = if let Some((_, after)) = line.split_once(" => ") {
                after.trim()
            } else {
                line
            };
            let path_part = match rhs.rfind(" (0x") {
                Some(idx) => rhs[..idx].trim(),
                None => rhs.trim(),
            };
            let p = Path::new(path_part);
            if path_part == "not found" || !p.is_absolute() || !p.is_file() {
                return Err(format!(
                    "unresolved or non-absolute shared library for {}: {line}",
                    elf_path.display()
                ));
            }
            let canon = fs::canonicalize(p)
                .map_err(|e| format!("canonicalizing shared library {}: {e}", p.display()))?;
            let stamp = file_stamp(&canon)?;
            libs.push((p.to_path_buf(), canon, stamp));
        }
        libs.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        libs.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);
        Ok(libs)
    }
}

fn hash_shared_lib_sample(h: &mut Sha256, canon: &Path, stamp: FileStamp) -> Res<()> {
    let path_bytes = canon.as_os_str().as_encoded_bytes();
    h.update(&(path_bytes.len() as u64).to_le_bytes());
    h.update(path_bytes);
    hash_stamp(h, stamp);
    let mut f = fs::File::open(canon).map_err(|e| format!("opening {}: {e}", canon.display()))?;
    let total_len = f
        .metadata()
        .map_err(|e| format!("stat {}: {e}", canon.display()))?
        .len();
    if total_len != stamp_len(stamp) {
        return Err(format!(
            "shared library {} changed size during fingerprint ({} -> {total_len})",
            canon.display(),
            stamp_len(stamp)
        ));
    }
    let mut head = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(&mut f, 65536), &mut head)
        .map_err(|e| format!("reading head of {}: {e}", canon.display()))?;
    h.update(&(head.len() as u64).to_le_bytes());
    h.update(&head);
    if total_len > 65536 {
        std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(total_len - 65536))
            .map_err(|e| format!("seeking tail of {}: {e}", canon.display()))?;
        let mut tail = Vec::new();
        std::io::Read::read_to_end(&mut std::io::Read::take(&mut f, 65536), &mut tail)
            .map_err(|e| format!("reading tail of {}: {e}", canon.display()))?;
        h.update(&(tail.len() as u64).to_le_bytes());
        h.update(&tail);
    } else {
        h.update(&0u64.to_le_bytes());
    }
    Ok(())
}

fn hash_shared_lib_set(h: &mut Sha256, libs: &[WatchedFile]) -> Res<()> {
    let mut unique: Vec<(&Path, FileStamp)> = Vec::new();
    for (_, canon, stamp) in libs {
        if unique
            .last()
            .is_none_or(|(prev, _)| *prev != canon.as_path())
        {
            unique.push((canon.as_path(), *stamp));
        }
    }
    h.update(&(unique.len() as u64).to_le_bytes());
    for (canon, stamp) in unique {
        hash_shared_lib_sample(h, canon, stamp)?;
    }
    Ok(())
}

fn hash_compiler_binaries(
    cc_path: &Path,
    canon_cc: &Path,
    canon_cc1: Option<&Path>,
    canon_as: Option<&Path>,
    shared_libs: &[WatchedFile],
) -> Res<String> {
    let mut h = Sha256::new();
    h.update(b"cc-bin-v2\0");
    let argv0 = cc_path
        .file_name()
        .map_or(&[][..], |n| n.as_encoded_bytes());
    h.update(&(argv0.len() as u64).to_le_bytes());
    h.update(argv0);
    let cc_bytes =
        fs::read(canon_cc).map_err(|e| format!("reading {}: {e}", canon_cc.display()))?;
    h.update(&(cc_bytes.len() as u64).to_le_bytes());
    h.update(&cc_bytes);
    for opt_bin in [canon_cc1, canon_as] {
        if let Some(p) = opt_bin {
            let bytes = fs::read(p).map_err(|e| format!("reading {}: {e}", p.display()))?;
            h.update(&[1u8]);
            h.update(&(bytes.len() as u64).to_le_bytes());
            h.update(&bytes);
        } else {
            h.update(&[0u8]);
        }
    }
    hash_shared_lib_set(&mut h, shared_libs)?;
    Ok(h.hex())
}

fn hash_linker_binaries(
    linker_path: &Path,
    canon_linker: &Path,
    canon_collect2: Option<&Path>,
    shared_libs: &[WatchedFile],
) -> Res<String> {
    let mut h = Sha256::new();
    h.update(b"ld-bin-v2\0");
    let argv0 = linker_path
        .file_name()
        .map_or(&[][..], |n| n.as_encoded_bytes());
    h.update(&(argv0.len() as u64).to_le_bytes());
    h.update(argv0);
    let ld_bytes =
        fs::read(canon_linker).map_err(|e| format!("reading {}: {e}", canon_linker.display()))?;
    h.update(&(ld_bytes.len() as u64).to_le_bytes());
    h.update(&ld_bytes);
    if let Some(p) = canon_collect2 {
        let bytes = fs::read(p).map_err(|e| format!("reading {}: {e}", p.display()))?;
        h.update(&[1u8]);
        h.update(&(bytes.len() as u64).to_le_bytes());
        h.update(&bytes);
    } else {
        h.update(&[0u8]);
    }
    hash_shared_lib_set(&mut h, shared_libs)?;
    Ok(h.hex())
}

fn parse_ld_trace_files(stdout: &[u8], stderr: &[u8]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for buf in [stdout, stderr] {
        for raw_line in String::from_utf8_lossy(buf).lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            let cand = if let Some(rest) = line.strip_prefix('(')
                && let Some((inner, _)) = rest.split_once(')')
            {
                // GNU ld archive member: `(/path/to/archive.a)member.o`
                inner.trim()
            } else if let Some((_, rest)) = line.rsplit_once(" (")
                && let Some(inner) = rest.strip_suffix(')')
            {
                // GNU ld `-lfoo (/path/to/libfoo.so)`
                inner.trim()
            } else if line.starts_with('/')
                && line.ends_with(')')
                && let Some((arch, _)) = line.split_once('(')
            {
                // ld.lld archive member: `/path/to/archive.a(member.o)`
                arch.trim()
            } else {
                line
            };
            let p = Path::new(cand);
            if p.is_absolute() && p.is_file() {
                out.push(p.to_path_buf());
            }
        }
    }
    out
}

fn hash_watched_files(domain: &[u8], files: &mut Vec<WatchedFile>) -> Res<String> {
    files.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    files.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);
    let mut h = Sha256::new();
    h.update(domain);
    let mut last_canon: Option<&Path> = None;
    for (_, canon, _) in files.iter() {
        if last_canon == Some(canon.as_path()) {
            continue;
        }
        last_canon = Some(canon.as_path());
        let path_bytes = canon.as_os_str().as_encoded_bytes();
        h.update(&(path_bytes.len() as u64).to_le_bytes());
        h.update(path_bytes);
        let bytes = fs::read(canon).map_err(|e| format!("reading {}: {e}", canon.display()))?;
        h.update(&(bytes.len() as u64).to_le_bytes());
        h.update(&bytes);
    }
    Ok(h.hex())
}

fn verify_watched_files(watched: &[WatchedFile]) -> bool {
    watched.iter().all(|(orig, canon, stamp)| {
        fs::canonicalize(orig).ok().as_ref() == Some(canon)
            && file_stamp(canon).is_ok_and(|s| s == *stamp)
    })
}

fn extract_linemarker_path(line: &str) -> Option<String> {
    let rest = line.strip_prefix("# ")?;
    let (num, after_num) = rest.split_once(' ')?;
    if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut chars = after_num.strip_prefix('"')?.chars();
    let mut path = String::new();
    while let Some(c) = chars.next() {
        if c == '"' {
            return Some(path);
        }
        if c == '\\' {
            let esc = chars.next()?;
            path.push(esc);
        } else {
            path.push(c);
        }
    }
    None
}

/// Formats the C compiler target CPU / architecture flag for `target_cpu`.
/// On AArch64, Clang and GCC select CPU names (including `native` and `generic`) via `-mcpu=`,
/// whereas explicit `armv*` ISA strings use `-march=`. On x86 and other targets `-march=` handles
/// both CPU names and ISA levels.
pub(super) fn cc_target_cpu_flag(target_cpu: &str) -> String {
    #[cfg(target_arch = "aarch64")]
    {
        if target_cpu.starts_with("armv") {
            format!("-march={target_cpu}")
        } else {
            format!("-mcpu={target_cpu}")
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        format!("-march={target_cpu}")
    }
}

/// Probes ALL transitive system headers included by `WTIME_AOT_RT_H` via `cc -H -E` (combining
/// `-H` stderr with `# <num> "/..."` pre-include linemarkers from `-E` stdout so GCC's implicit
/// `/usr/include/stdc-predef.h` is always covered, zero Makefile escaping) across BOTH `-O2` and
/// `-O0` with `-fPIC` and the target CPU flag, failing closed on any unresolvable or non-absolute header.
fn probe_sys_headers(
    cc_path: &Path,
    target_cpu: &str,
    probe_dir: Option<&Path>,
    deadline: Option<Instant>,
) -> Res<(String, Vec<WatchedFile>)> {
    let cpu_flag = cc_target_cpu_flag(target_cpu);
    let (mut hdr_file, hdr_path) = crate::build::create_private_temp_file(probe_dir, "hdrs", ".c")?;
    let _rm_hdr = crate::build::RemoveFileOnDrop(hdr_path.clone());
    std::io::Write::write_all(&mut hdr_file, SYS_HEADER_PROBE_C)
        .map_err(|e| format!("{}: {e}", hdr_path.display()))?;
    drop(hdr_file);
    let canon_src =
        fs::canonicalize(&hdr_path).map_err(|e| format!("{}: {e}", hdr_path.display()))?;
    let mut watched = Vec::new();
    let mut record_header = |path_str: &str, opt_flag: &str| -> Res<()> {
        let dep = PathBuf::from(path_str);
        if !dep.is_absolute() || !dep.is_file() {
            return Err(format!(
                "{} {opt_flag} -H/-E reported non-absolute or missing header: {path_str:?}",
                cc_path.display()
            ));
        }
        let canon = fs::canonicalize(&dep)
            .map_err(|e| format!("canonicalizing system header {}: {e}", dep.display()))?;
        if canon == canon_src {
            return Ok(());
        }
        let stamp = file_stamp(&canon)?;
        watched.push((dep, canon, stamp));
        Ok(())
    };
    for opt_flag in ["-O2", "-O0"] {
        let mut cmd = clean_cc_command(cc_path);
        cmd.args([opt_flag, "-fPIC", &cpu_flag, "-H", "-E", "-x", "c"])
            .arg(&hdr_path);
        let out = crate::build::run_cmd_capture_with_deadline(
            cmd,
            &format!("{} {opt_flag} -H -E system headers", cc_path.display()),
            deadline,
        )?;
        if !out.status.success() {
            return Err(format!(
                "{} {opt_flag} -H -E system header probe failed: {}",
                cc_path.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        for raw_line in String::from_utf8_lossy(&out.stderr).lines() {
            let trimmed = raw_line.trim_end_matches('\r');
            let rest = trimmed.trim_start_matches('.');
            if rest.len() < trimmed.len()
                && let Some(path_str) = rest.strip_prefix(' ')
            {
                record_header(path_str, opt_flag)?;
            }
        }
        for raw_line in String::from_utf8_lossy(&out.stdout).lines() {
            if let Some(path_str) = extract_linemarker_path(raw_line.trim_end_matches('\r'))
                && path_str.starts_with('/')
            {
                record_header(&path_str, opt_flag)?;
            }
        }
    }
    #[cfg(unix)]
    if watched.is_empty() {
        return Err(format!(
            "{} -H -E returned no system headers",
            cc_path.display()
        ));
    }
    let digest = hash_watched_files(b"sys-headers-v3\0", &mut watched)?;
    Ok((digest, watched))
}

/// Probes link-level CET shadow-stack support (`-shared -fPIC -fcf-protection=return` verified on
/// the emitted ELF64 DSO) AND traces all linker-opened CRT/startup/library inputs via `-Wl,-t`
/// using a realistic probe referencing `libc`, `libm` (`truncf`), and `pthread` symbols.
fn probe_link_env_and_cet(
    cc_path: &Path,
    has_lld: bool,
    probe_dir: Option<&Path>,
    deadline: Option<Instant>,
) -> Res<(bool, String, Vec<WatchedFile>)> {
    let (mut c_file, c_path) = crate::build::create_private_temp_file(probe_dir, "cet", ".c")?;
    let _rm_c = crate::build::RemoveFileOnDrop(c_path.clone());
    std::io::Write::write_all(&mut c_file, LINK_PROBE_C)
        .map_err(|e| format!("{}: {e}", c_path.display()))?;
    drop(c_file);

    struct LinkProbeOut {
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        so_bytes: Vec<u8>,
        canon_obj: PathBuf,
    }
    let compile_and_link = |with_cet: bool| -> Res<Option<LinkProbeOut>> {
        let (o_file, o_path) = crate::build::create_private_temp_file(probe_dir, "cet", ".o")?;
        drop(o_file);
        let _rm_o = crate::build::RemoveFileOnDrop(o_path.clone());
        let canon_o =
            fs::canonicalize(&o_path).map_err(|e| format!("{}: {e}", o_path.display()))?;
        let mut c_cmd = clean_cc_command(cc_path);
        c_cmd.args(["-c", "-O0", "-fPIC"]);
        if with_cet {
            c_cmd.arg("-fcf-protection=return");
        }
        c_cmd.arg(&c_path).arg("-o").arg(&o_path);
        let c_out = crate::build::run_cmd_capture_with_deadline(
            c_cmd,
            &format!("{} probe compile", cc_path.display()),
            deadline,
        )?;
        if !c_out.status.success() {
            return Ok(None);
        }
        let (so_file, so_path) = crate::build::create_private_temp_file(probe_dir, "cet", ".so")?;
        drop(so_file);
        let _rm_so = crate::build::RemoveFileOnDrop(so_path.clone());
        let mut l_cmd = clean_cc_command(cc_path);
        l_cmd.args(["-shared", "-fPIC", "-Wl,-t"]);
        if with_cet {
            l_cmd.arg("-fcf-protection=return");
        }
        if has_lld {
            l_cmd.arg("-fuse-ld=lld");
        }
        l_cmd.arg(&o_path).arg("-o").arg(&so_path);
        #[cfg(target_os = "linux")]
        l_cmd.arg("-pthread");
        #[cfg(unix)]
        l_cmd.arg("-lm");
        let l_out = crate::build::run_cmd_capture_with_deadline(
            l_cmd,
            &format!("{} probe link", cc_path.display()),
            deadline,
        )?;
        if !l_out.status.success() {
            return Ok(None);
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let so_bytes = fs::read(&so_path).map_err(|e| format!("{}: {e}", so_path.display()))?;
        Ok(Some(LinkProbeOut {
            stdout: l_out.stdout,
            stderr: l_out.stderr,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            so_bytes,
            canon_obj: canon_o,
        }))
    };

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    let (has_cet_return, probe_out) = if let Some(out) = compile_and_link(true)?
        && elf64_has_x86_shstk_property(&out.so_bytes)
    {
        (true, out)
    } else {
        let out = compile_and_link(false)?
            .ok_or_else(|| format!("{} -shared probe link failed", cc_path.display()))?;
        (false, out)
    };
    #[cfg(all(not(target_os = "linux"), target_arch = "x86_64"))]
    let (has_cet_return, probe_out) = if let Some(out) = compile_and_link(true)? {
        (true, out)
    } else {
        let out = compile_and_link(false)?
            .ok_or_else(|| format!("{} -shared probe link failed", cc_path.display()))?;
        (false, out)
    };
    #[cfg(not(target_arch = "x86_64"))]
    let (has_cet_return, probe_out) = {
        let out = compile_and_link(false)?
            .ok_or_else(|| format!("{} -shared probe link failed", cc_path.display()))?;
        (false, out)
    };
    let LinkProbeOut {
        stdout,
        stderr,
        canon_obj: canon_o,
        ..
    } = probe_out;

    let canon_probe_dir = probe_dir.and_then(|d| fs::canonicalize(d).ok());
    let mut watched = Vec::new();
    for path in parse_ld_trace_files(&stdout, &stderr) {
        let canon = fs::canonicalize(&path)
            .map_err(|e| format!("canonicalizing link input {}: {e}", path.display()))?;
        if canon == canon_o {
            continue;
        }
        if let Some(ref pd) = canon_probe_dir
            && canon.starts_with(pd)
        {
            continue;
        }
        let stamp = file_stamp(&canon)?;
        watched.push((path, canon, stamp));
    }
    #[cfg(target_os = "linux")]
    if watched.is_empty() {
        return Err(format!(
            "{} -Wl,-t returned no link inputs",
            cc_path.display()
        ));
    }
    let digest = hash_watched_files(b"link-env-v3\0", &mut watched)?;
    Ok((has_cet_return, digest, watched))
}

/// Probed host C compiler, backend (`cc1`), assembler (`as`), driver-selected linker + `collect2`,
/// dynamic shared libraries (`libLLVM`/`libclang-cpp`/`liblld*`), transitive system headers
/// (`-O2` + `-O0`), and linker-opened CRT/library environment.
#[derive(Clone, Debug)]
pub struct CcInfo {
    pub cc_name: &'static str,
    pub cc_path: PathBuf,
    pub canon_cc: PathBuf,
    pub stamp: FileStamp,
    pub cc1_file: Option<WatchedFile>,
    pub as_file: Option<WatchedFile>,
    pub collect2_file: Option<WatchedFile>,
    pub lld_key: Option<WatchedFile>,
    pub linker_path: PathBuf,
    pub canon_linker: PathBuf,
    pub linker_stamp: FileStamp,
    pub cc_sha256: String,
    pub linker_sha256: String,
    pub sys_headers_sha256: String,
    pub link_env_sha256: String,
    pub watched_files: Vec<WatchedFile>,
    pub version: String,
    pub has_lld: bool,
    pub has_cet_return: bool,
    pub has_stack_clash: bool,
}

/// Re-resolves C compiler precedence (`clang`, `cc`, `gcc`), canonical compiler/backend/assembler
/// (`cc1`, `as`), dynamic shared libraries, `ld.lld`, actual driver-selected linker + `collect2`,
/// and all watched system header / CRT link inputs to catch in-place upgrades, symlink repointing,
/// or higher-precedence compiler appearance mid-build.
pub fn verify_cc_unchanged(info: &CcInfo, deadline: Option<Instant>) -> Res<()> {
    for cand in ["clang", "cc", "gcc"] {
        if cand == info.cc_name {
            break;
        }
        if let Some(higher) = find_in_path(cand) {
            let mut ver_cmd = clean_cc_command(&higher);
            ver_cmd.arg("--version");
            let higher_out = crate::build::run_cmd_capture_with_deadline(
                ver_cmd,
                &format!("{cand} --version"),
                deadline,
            )?;
            if higher_out.status.success() {
                return Err(format!(
                    "higher-precedence C compiler {cand} ({}) appeared on PATH during build (previously selected {}); refusing to publish stale provenance",
                    higher.display(),
                    info.cc_name
                ));
            }
        }
    }
    let found = find_in_path(info.cc_name).ok_or_else(|| {
        format!(
            "C compiler {} disappeared from PATH during build",
            info.cc_name
        )
    })?;
    let post_canon =
        fs::canonicalize(&found).map_err(|e| format!("canonicalizing {}: {e}", found.display()))?;
    let post_stamp = file_stamp(&post_canon)?;
    let post_cc1 = resolve_driver_prog(&found, "cc1", false, deadline)?;
    let post_as = resolve_driver_prog(&found, "as", true, deadline)?;
    let mut post_cc_libs = probe_dynamic_shared_libs(&post_canon, deadline)?;
    if let Some((_, ref c1, _)) = post_cc1 {
        post_cc_libs.extend(probe_dynamic_shared_libs(c1, deadline)?);
    }
    if let Some((_, ref a, _)) = post_as {
        post_cc_libs.extend(probe_dynamic_shared_libs(a, deadline)?);
    }
    post_cc_libs.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    post_cc_libs.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);
    let post_cc_sha = hash_compiler_binaries(
        &found,
        &post_canon,
        post_cc1.as_ref().map(|(_, c, _)| c.as_path()),
        post_as.as_ref().map(|(_, c, _)| c.as_path()),
        &post_cc_libs,
    )?;
    if found != info.cc_path
        || post_canon != info.canon_cc
        || post_stamp != info.stamp
        || post_cc1 != info.cc1_file
        || post_as != info.as_file
        || post_cc_sha != info.cc_sha256
    {
        return Err(format!(
            "C compiler {} changed during build ({} -> {}); refusing to publish stale provenance",
            info.cc_name,
            info.canon_cc.display(),
            post_canon.display()
        ));
    }
    let post_lld_key = find_in_path("ld.lld")
        .and_then(|p| fs::canonicalize(&p).ok().map(|c| (p, c)))
        .and_then(|(p, c)| file_stamp(&c).ok().map(|s| (p, c, s)));
    if post_lld_key != info.lld_key {
        return Err(
            "linker ld.lld changed on PATH during build; refusing to publish stale provenance"
                .into(),
        );
    }
    let (post_linker_path, post_canon_linker, post_linker_stamp) =
        resolve_driver_linker(&found, info.has_lld, deadline)?;
    let post_collect2 = resolve_driver_prog(&found, "collect2", false, deadline)?;
    let mut post_ld_libs = probe_dynamic_shared_libs(&post_canon_linker, deadline)?;
    if let Some((_, ref c2, _)) = post_collect2 {
        post_ld_libs.extend(probe_dynamic_shared_libs(c2, deadline)?);
    }
    post_ld_libs.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    post_ld_libs.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);
    let post_linker_sha = hash_linker_binaries(
        &post_linker_path,
        &post_canon_linker,
        post_collect2.as_ref().map(|(_, c, _)| c.as_path()),
        &post_ld_libs,
    )?;
    if post_linker_path != info.linker_path
        || post_canon_linker != info.canon_linker
        || post_linker_stamp != info.linker_stamp
        || post_collect2 != info.collect2_file
        || post_linker_sha != info.linker_sha256
    {
        return Err(format!(
            "driver-selected linker changed during build ({} -> {}); refusing to publish stale provenance",
            info.canon_linker.display(),
            post_canon_linker.display()
        ));
    }
    if !verify_watched_files(&info.watched_files) {
        return Err(
            "system headers, shared toolchain libraries, or C link inputs changed during build; refusing to publish stale provenance".into(),
        );
    }
    Ok(())
}

/// Configures a C compiler / linker command with a minimal clean environment (stripping ambient
/// `CFLAGS`, `CPATH`, `C_INCLUDE_PATH`, `COMPILER_PATH`, `LIBRARY_PATH`, `LD_PRELOAD`, etc., and
/// passing the exact same absolute-only sanitized `PATH` used by `find_in_path`).
pub(super) fn clean_cc_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear();
    if let Some(path) = crate::build::sanitized_path_env() {
        cmd.env("PATH", path);
    }
    for var in ["HOME", "TMPDIR"] {
        if let Some(val) = std::env::var_os(var) {
            cmd.env(var, val);
        }
    }
    cmd
}

type CcCacheKey = (
    &'static str,
    PathBuf,
    PathBuf,
    FileStamp,
    Option<WatchedFile>,
    Option<WatchedFile>,
    Option<WatchedFile>,
    String,
);
type CcTargetKey = (PathBuf, PathBuf, FileStamp, String, String);

/// Probes the host C compiler (respecting `deadline`) and memoizes by resolved compiler path,
/// canonical binary + stamp, linker/assembler paths + stamps, target CPU, and watched
/// toolchain/header/CRT stamps so repeated builds avoid duplicate spawns while detecting live upgrades.
pub fn detect_cc_with_deadline(
    target_cpu: &str,
    probe_root: Option<&Path>,
    deadline: Option<Instant>,
) -> Res<CcInfo> {
    static CACHE: OnceLock<Mutex<HashMap<CcCacheKey, CcInfo>>> = OnceLock::new();
    let lld_key = find_in_path("ld.lld")
        .and_then(|p| fs::canonicalize(&p).ok().map(|c| (p, c)))
        .and_then(|(p, c)| file_stamp(&c).ok().map(|s| (p, c, s)));
    let ld_key = find_in_path("ld")
        .and_then(|p| fs::canonicalize(&p).ok().map(|c| (p, c)))
        .and_then(|(p, c)| file_stamp(&c).ok().map(|s| (p, c, s)));
    let as_key = find_in_path("as")
        .and_then(|p| fs::canonicalize(&p).ok().map(|c| (p, c)))
        .and_then(|(p, c)| file_stamp(&c).ok().map(|s| (p, c, s)));
    let private_probe_dir = match probe_root {
        Some(root) => Some(crate::build::ensure_private_dir(&root.join("cc-probe"))?),
        None => None,
    };
    let probe_dir = private_probe_dir.as_deref();
    for cc in ["clang", "cc", "gcc"] {
        let Some(found) = find_in_path(cc) else {
            continue;
        };
        let Ok(canon_cc) = fs::canonicalize(&found) else {
            continue;
        };
        let Ok(stamp) = file_stamp(&canon_cc) else {
            continue;
        };
        let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let key = (
            cc,
            found.clone(),
            canon_cc.clone(),
            stamp,
            lld_key.clone(),
            ld_key.clone(),
            as_key.clone(),
            target_cpu.to_string(),
        );
        if let Some(hit) = cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&key)
            .cloned()
            && fs::canonicalize(&hit.linker_path).ok().as_ref() == Some(&hit.canon_linker)
            && file_stamp(&hit.canon_linker).is_ok_and(|s| s == hit.linker_stamp)
            && verify_watched_files(&hit.watched_files)
        {
            return Ok(hit);
        }
        // Invoke uncanonicalized `found` so multicall drivers preserve `argv[0]`, while stamping
        // and hashing `canon_cc` (+ `cc1`, `as`, and dynamic shared libs).
        let mut ver_cmd = clean_cc_command(&found);
        ver_cmd.arg("--version");
        let out = crate::build::run_cmd_capture_with_deadline(
            ver_cmd,
            &format!("{cc} --version"),
            deadline,
        )?;
        if !out.status.success() {
            continue;
        }
        let version = String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .unwrap_or(cc)
            .trim()
            .to_string();
        let has_lld = if let Some((ref lld_prog, _, _)) = lld_key {
            let mut lld_cmd = clean_cc_command(lld_prog);
            lld_cmd.arg("--version");
            crate::build::run_cmd_capture_with_deadline(lld_cmd, "ld.lld --version", deadline)
                .map(|o| o.status.success())?
        } else {
            false
        };
        let (linker_path, canon_linker, linker_stamp) =
            resolve_driver_linker(&found, has_lld, deadline)?;
        let cc1_file = resolve_driver_prog(&found, "cc1", false, deadline)?;
        let as_file = resolve_driver_prog(&found, "as", true, deadline)?;
        let collect2_file = resolve_driver_prog(&found, "collect2", false, deadline)?;
        let mut cc_libs = probe_dynamic_shared_libs(&canon_cc, deadline)?;
        if let Some((_, ref c1, _)) = cc1_file {
            cc_libs.extend(probe_dynamic_shared_libs(c1, deadline)?);
        }
        if let Some((_, ref a, _)) = as_file {
            cc_libs.extend(probe_dynamic_shared_libs(a, deadline)?);
        }
        cc_libs.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        cc_libs.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);

        let mut ld_libs = probe_dynamic_shared_libs(&canon_linker, deadline)?;
        if let Some((_, ref c2, _)) = collect2_file {
            ld_libs.extend(probe_dynamic_shared_libs(c2, deadline)?);
        }
        ld_libs.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        ld_libs.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);

        let (sys_headers_sha256, header_files) =
            probe_sys_headers(&found, target_cpu, probe_dir, deadline)?;
        let (has_cet_return, link_env_sha256, link_files) =
            probe_link_env_and_cet(&found, has_lld, probe_dir, deadline)?;
        if let Some(dl) = deadline
            && Instant::now() >= dl
        {
            return Err("C compiler/linker probe exceeded build time limit".into());
        }
        let cc_sha256 = hash_compiler_binaries(
            &found,
            &canon_cc,
            cc1_file.as_ref().map(|(_, c, _)| c.as_path()),
            as_file.as_ref().map(|(_, c, _)| c.as_path()),
            &cc_libs,
        )?;
        let linker_sha256 = hash_linker_binaries(
            &linker_path,
            &canon_linker,
            collect2_file.as_ref().map(|(_, c, _)| c.as_path()),
            &ld_libs,
        )?;
        let has_stack_clash = {
            let mut sc_cmd = clean_cc_command(&found);
            sc_cmd.args([
                "-x",
                "c",
                "-c",
                "-fstack-clash-protection",
                "-o",
                "/dev/null",
                "-",
            ]);
            crate::build::run_cmd_capture_with_deadline(
                sc_cmd,
                &format!("{cc} -fstack-clash-protection"),
                deadline,
            )
            .map(|o| o.status.success())?
        };
        let mut watched_files = header_files;
        watched_files.extend(link_files);
        watched_files.extend(cc_libs);
        watched_files.extend(ld_libs);
        #[cfg(target_os = "linux")]
        {
            let ld_cache = Path::new("/etc/ld.so.cache");
            if ld_cache.is_file()
                && let Ok(canon) = fs::canonicalize(ld_cache)
                && let Ok(st) = file_stamp(&canon)
            {
                watched_files.push((ld_cache.to_path_buf(), canon, st));
            }
        }
        if let Some(ref f) = cc1_file {
            watched_files.push(f.clone());
        }
        if let Some(ref f) = as_file {
            watched_files.push(f.clone());
        }
        if let Some(ref f) = collect2_file {
            watched_files.push(f.clone());
        }
        watched_files.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        watched_files.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);
        let info = CcInfo {
            cc_name: cc,
            cc_path: found,
            canon_cc,
            stamp,
            cc1_file,
            as_file,
            collect2_file,
            lld_key: lld_key.clone(),
            linker_path,
            canon_linker,
            linker_stamp,
            cc_sha256,
            linker_sha256,
            sys_headers_sha256,
            link_env_sha256,
            watched_files,
            version,
            has_lld,
            has_cet_return,
            has_stack_clash,
        };
        cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key, info.clone());
        return Ok(info);
    }
    Err("no C compiler found (install clang or gcc)".into())
}

/// Returns a deterministic 64-hex SHA-256 fingerprint of the effective C target CPU & ISA feature
/// macros enabled by `cc -march=<target_cpu>`, memoized by `(cc_path, canon_cc, stamp, cc_sha256,
/// target_cpu)` (invalidating immediately on `cc1` or `libLLVM`/`libclang-cpp` upgrades) and
/// bounded by `deadline`.
pub fn cc_target_fingerprint_with_deadline(
    info: &CcInfo,
    target_cpu: &str,
    deadline: Option<Instant>,
) -> Res<String> {
    static CACHE: OnceLock<Mutex<HashMap<CcTargetKey, String>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let key = (
        info.cc_path.clone(),
        info.canon_cc.clone(),
        info.stamp,
        info.cc_sha256.clone(),
        target_cpu.to_string(),
    );
    if let Some(hit) = cache
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&key)
        .cloned()
    {
        return Ok(hit);
    }
    let cpu_flag = cc_target_cpu_flag(target_cpu);
    let mut cmd = clean_cc_command(&info.cc_path);
    cmd.args([&cpu_flag, "-dM", "-E", "-x", "c", "-"]);
    let out = crate::build::run_cmd_capture_with_deadline(
        cmd,
        &format!("probing {} {cpu_flag}", info.cc_path.display()),
        deadline,
    )?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "{} {cpu_flag} probe failed: {stderr}",
            info.cc_path.display()
        ));
    }
    let mut lines: Vec<&str> = std::str::from_utf8(&out.stdout)
        .unwrap_or("")
        .lines()
        .filter(|l| l.starts_with("#define __"))
        .collect();
    lines.sort_unstable();
    let mut h = Sha256::new();
    h.update(b"cc-target-v1");
    h.update(target_cpu.as_bytes());
    for l in lines {
        h.update(l.as_bytes());
        h.update(b"\n");
    }
    let digest = h.hex();
    cache
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(key, digest.clone());
    Ok(digest)
}
