//! Capability-sandboxed filesystem operations and cross-platform metadata/I/O helpers.

use std::collections::VecDeque;
#[cfg(not(unix))]
use std::collections::hash_map::DefaultHasher;
use std::ffi::OsString;
use std::fs::{self, File, Metadata};
#[cfg(not(unix))]
use std::hash::{Hash, Hasher};
use std::io;
#[cfg(not(unix))]
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::types::{Errno, FileType, fstflags};

/// Maximum symlink indirections allowed per path lookup before returning [`Errno::Loop`].
const MAX_SYMLINK_HOPS: usize = 40;

/// Result of resolving a guest path within a capability-sandboxed directory root.
#[derive(Clone, Debug)]
pub(crate) struct ResolvedPath {
    /// Host path verified to reside inside the preopened directory's canonical root.
    pub path: PathBuf,
    /// `true` when the final path component itself is an existing symbolic link that was not followed.
    pub is_existing_symlink: bool,
}

/// WASI `filestat` metadata (64 bytes in linear memory).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct FileStat {
    pub dev: u64,
    pub ino: u64,
    pub filetype: u8,
    pub nlink: u64,
    pub size: u64,
    pub atim: u64,
    pub mtim: u64,
    pub ctim: u64,
}

impl FileStat {
    /// Serializes this `filestat` into its 64-byte little-endian WASI Preview 1 representation.
    pub(crate) fn to_le_bytes(self) -> [u8; 64] {
        let mut buf = [0u8; 64];
        buf[0..8].copy_from_slice(&self.dev.to_le_bytes());
        buf[8..16].copy_from_slice(&self.ino.to_le_bytes());
        buf[16] = self.filetype;
        buf[24..32].copy_from_slice(&self.nlink.to_le_bytes());
        buf[32..40].copy_from_slice(&self.size.to_le_bytes());
        buf[40..48].copy_from_slice(&self.atim.to_le_bytes());
        buf[48..56].copy_from_slice(&self.mtim.to_le_bytes());
        buf[56..64].copy_from_slice(&self.ctim.to_le_bytes());
        buf
    }
}

/// A single directory entry collected for `fd_readdir`.
#[derive(Clone, Debug)]
pub(crate) struct DirEntryInfo {
    pub name: Vec<u8>,
    pub filetype: FileType,
    pub ino: u64,
}

enum PathStep {
    Parent,
    Segment(OsString),
}

/// Resolves `guest_path` relative to `base_canon`, strictly confined within `root_canon`.
///
/// Rejects:
/// - empty paths (`ENOENT`) and embedded NUL bytes (`EINVAL`),
/// - absolute paths (`/`, `\`, Windows drive prefixes) (`ENOTCAPABLE`),
/// - `..` traversal escaping `root_canon` (`ENOTCAPABLE`),
/// - intermediate or followed symlinks escaping `root_canon` (`ENOTCAPABLE`),
/// - symlink loops exceeding [`MAX_SYMLINK_HOPS`] (`ELOOP`).
pub(crate) fn resolve_sandboxed_path(
    root_canon: &Path,
    base_canon: &Path,
    guest_path: &str,
    follow_final_symlink: bool,
    allow_missing_final: bool,
) -> Result<ResolvedPath, Errno> {
    if guest_path.is_empty() {
        return Err(Errno::NoEnt);
    }
    if guest_path.as_bytes().contains(&0) {
        return Err(Errno::Inval);
    }
    // Reject POSIX and Windows absolute paths immediately.
    if guest_path.starts_with('/') || guest_path.starts_with('\\') {
        return Err(Errno::NotCapable);
    }
    if matches!(
        Path::new(guest_path).components().next(),
        Some(Component::Prefix(_) | Component::RootDir)
    ) {
        return Err(Errno::NotCapable);
    }

    // Re-verify base directory sits inside the canonical preopen root.
    let mut current = fs::canonicalize(base_canon).map_err(io_err_to_errno)?;
    if !current.starts_with(root_canon) {
        return Err(Errno::NotCapable);
    }

    let trailing_slash = guest_path.ends_with('/');
    let initial_depth = current
        .strip_prefix(root_canon)
        .map_err(|_| Errno::NotCapable)?
        .components()
        .count() as isize;

    // Parse `/`-delimited guest path segments and perform an eager lexical escape check
    // so `nonexistent/../../secret` returns `ENOTCAPABLE` rather than `ENOENT`.
    let mut queue = VecDeque::new();
    let mut lexical_depth = initial_depth;
    for raw_seg in guest_path.split('/') {
        if raw_seg.is_empty() || raw_seg == "." {
            continue;
        }
        if raw_seg == ".." {
            lexical_depth -= 1;
            if lexical_depth < 0 {
                return Err(Errno::NotCapable);
            }
            queue.push_back(PathStep::Parent);
            continue;
        }
        // Reject Windows path separators or drive prefixes hidden inside a segment.
        if raw_seg.contains('\\') {
            return Err(Errno::NotCapable);
        }
        let mut comps = Path::new(raw_seg).components();
        match (comps.next(), comps.next()) {
            (Some(Component::Normal(os)), None) => {
                lexical_depth += 1;
                queue.push_back(PathStep::Segment(os.to_os_string()));
            }
            _ => return Err(Errno::NotCapable),
        }
    }

    let mut symlink_hops = MAX_SYMLINK_HOPS;

    while let Some(step) = queue.pop_front() {
        let is_last = queue.is_empty();
        match step {
            PathStep::Parent => {
                if current == root_canon {
                    return Err(Errno::NotCapable);
                }
                if !current.pop() || !current.starts_with(root_canon) {
                    return Err(Errno::NotCapable);
                }
            }
            PathStep::Segment(seg) => {
                let candidate = current.join(&seg);
                match fs::symlink_metadata(&candidate) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        if is_last && !follow_final_symlink && !trailing_slash {
                            verify_parent_inside_root(&candidate, root_canon)?;
                            return Ok(ResolvedPath {
                                path: candidate,
                                is_existing_symlink: true,
                            });
                        }
                        if symlink_hops == 0 {
                            return Err(Errno::Loop);
                        }
                        symlink_hops -= 1;

                        let target = fs::read_link(&candidate).map_err(io_err_to_errno)?;
                        if target.is_absolute() {
                            if let Ok(rel_inside) = target.strip_prefix(root_canon) {
                                current = root_canon.to_path_buf();
                                push_relative_steps_front(&mut queue, rel_inside)?;
                            } else if let Ok(canon) = fs::canonicalize(&candidate) {
                                if !canon.starts_with(root_canon) {
                                    return Err(Errno::NotCapable);
                                }
                                if (!is_last || trailing_slash) && !canon.is_dir() {
                                    return Err(Errno::NotDir);
                                }
                                current = canon;
                            } else {
                                // Dangling or unreadable absolute symlink pointing outside root.
                                return Err(Errno::NotCapable);
                            }
                        } else {
                            push_relative_steps_front(&mut queue, &target)?;
                        }
                    }
                    Ok(meta) => {
                        if (!is_last || trailing_slash) && !meta.is_dir() {
                            return Err(Errno::NotDir);
                        }
                        let canon = fs::canonicalize(&candidate).map_err(io_err_to_errno)?;
                        if !canon.starts_with(root_canon) {
                            return Err(Errno::NotCapable);
                        }
                        current = canon;
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        if is_last && allow_missing_final {
                            verify_parent_inside_root(&candidate, root_canon)?;
                            return Ok(ResolvedPath {
                                path: candidate,
                                is_existing_symlink: false,
                            });
                        }
                        return Err(Errno::NoEnt);
                    }
                    Err(e) => return Err(io_err_to_errno(e)),
                }
            }
        }
    }

    // Final defense-in-depth canonical verification.
    let canon = fs::canonicalize(&current).map_err(io_err_to_errno)?;
    if !canon.starts_with(root_canon) {
        return Err(Errno::NotCapable);
    }
    if trailing_slash && !canon.is_dir() {
        return Err(Errno::NotDir);
    }
    Ok(ResolvedPath {
        path: canon,
        is_existing_symlink: false,
    })
}

/// Checks whether an existing symlink at `symlink_path` targets a location outside `root_canon`.
pub(crate) fn symlink_escapes_root(root_canon: &Path, symlink_path: &Path) -> bool {
    let Ok(parent) = symlink_path
        .parent()
        .ok_or(())
        .and_then(|p| fs::canonicalize(p).map_err(|_| ()))
    else {
        return true;
    };
    let Some(name) = symlink_path.file_name().and_then(|s| s.to_str()) else {
        return true;
    };
    matches!(
        resolve_sandboxed_path(root_canon, &parent, name, true, false),
        Err(Errno::NotCapable)
    )
}

fn push_relative_steps_front(queue: &mut VecDeque<PathStep>, rel: &Path) -> Result<(), Errno> {
    let mut steps = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => steps.push(PathStep::Parent),
            Component::Normal(os) => steps.push(PathStep::Segment(os.to_os_string())),
            Component::RootDir | Component::Prefix(_) => return Err(Errno::NotCapable),
        }
    }
    for step in steps.into_iter().rev() {
        queue.push_front(step);
    }
    Ok(())
}

fn verify_parent_inside_root(candidate: &Path, root_canon: &Path) -> Result<(), Errno> {
    let parent = candidate.parent().ok_or(Errno::NotCapable)?;
    let parent_canon = fs::canonicalize(parent).map_err(io_err_to_errno)?;
    if !parent_canon.starts_with(root_canon) {
        return Err(Errno::NotCapable);
    }
    Ok(())
}

/// Maps a [`std::io::Error`] into a WASI [`Errno`].
pub(crate) fn io_err_to_errno(err: io::Error) -> Errno {
    match err.kind() {
        io::ErrorKind::NotFound => Errno::NoEnt,
        io::ErrorKind::PermissionDenied => Errno::Acces,
        io::ErrorKind::AlreadyExists => Errno::Exist,
        io::ErrorKind::WouldBlock => Errno::Again,
        io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => Errno::Inval,
        io::ErrorKind::TimedOut => Errno::TimedOut,
        io::ErrorKind::Interrupted => Errno::Intr,
        io::ErrorKind::Unsupported => Errno::NotSup,
        io::ErrorKind::BrokenPipe => Errno::Pipe,
        io::ErrorKind::IsADirectory => Errno::IsDir,
        io::ErrorKind::NotADirectory => Errno::NotDir,
        io::ErrorKind::DirectoryNotEmpty => Errno::NotEmpty,
        io::ErrorKind::ReadOnlyFilesystem => Errno::Rofs,
        io::ErrorKind::StaleNetworkFileHandle => Errno::Stale,
        io::ErrorKind::StorageFull => Errno::NoSpc,
        io::ErrorKind::NotSeekable => Errno::SPipe,
        io::ErrorKind::FileTooLarge => Errno::FBig,
        io::ErrorKind::ResourceBusy => Errno::Busy,
        io::ErrorKind::TooManyLinks => Errno::MLink,
        io::ErrorKind::InvalidFilename => Errno::NameTooLong,
        io::ErrorKind::OutOfMemory => Errno::NoMem,
        _ => Errno::Io,
    }
}

/// Converts [`Metadata`] into a WASI [`FileStat`].
pub(crate) fn metadata_to_filestat(meta: &Metadata, path_hint: Option<&Path>) -> FileStat {
    let filetype = metadata_filetype(meta) as u8;
    let size = if meta.is_dir() { 0 } else { meta.len() };
    let atim = meta.accessed().ok().map(system_time_to_ns).unwrap_or(0);
    let mtim = meta.modified().ok().map(system_time_to_ns).unwrap_or(0);
    let ctim = meta.created().ok().map(system_time_to_ns).unwrap_or(mtim);

    #[cfg(unix)]
    let (dev, ino, nlink) = {
        use std::os::unix::fs::MetadataExt;
        let _ = path_hint;
        (meta.dev(), meta.ino(), meta.nlink())
    };

    #[cfg(not(unix))]
    let (dev, ino, nlink) = {
        let synthetic_ino = path_hint.map(hash_path).unwrap_or(1);
        (0u64, synthetic_ino, 1u64)
    };

    FileStat {
        dev,
        ino,
        filetype,
        nlink,
        size,
        atim,
        mtim,
        ctim,
    }
}

/// Extracts the WASI [`FileType`] from [`Metadata`].
pub(crate) fn metadata_filetype(meta: &Metadata) -> FileType {
    fs_filetype_to_wasi(meta.file_type())
}

fn fs_filetype_to_wasi(ft: fs::FileType) -> FileType {
    if ft.is_symlink() {
        FileType::SymbolicLink
    } else if ft.is_dir() {
        FileType::Directory
    } else if ft.is_file() {
        FileType::RegularFile
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            if ft.is_char_device() {
                return FileType::CharacterDevice;
            }
            if ft.is_block_device() {
                return FileType::BlockDevice;
            }
            if ft.is_socket() {
                return FileType::SocketStream;
            }
        }
        FileType::Unknown
    }
}

/// Collects deterministic directory entries (`.`, `..`, followed by name-sorted children).
pub(crate) fn collect_dir_entries(dir_path: &Path) -> Result<Vec<DirEntryInfo>, Errno> {
    let dir_meta = fs::metadata(dir_path).map_err(io_err_to_errno)?;
    let dir_stat = metadata_to_filestat(&dir_meta, Some(dir_path));

    let mut entries = Vec::new();
    entries.push(DirEntryInfo {
        name: b".".to_vec(),
        filetype: FileType::Directory,
        ino: dir_stat.ino,
    });
    entries.push(DirEntryInfo {
        name: b"..".to_vec(),
        filetype: FileType::Directory,
        ino: dir_stat.ino,
    });

    let mut children = Vec::new();
    for entry in fs::read_dir(dir_path).map_err(io_err_to_errno)? {
        let entry = entry.map_err(io_err_to_errno)?;
        let name = os_str_to_bytes(&entry.file_name());
        let filetype = entry
            .file_type()
            .map(fs_filetype_to_wasi)
            .unwrap_or(FileType::Unknown);
        #[cfg(unix)]
        let ino = {
            use std::os::unix::fs::DirEntryExt;
            entry.ino()
        };
        #[cfg(not(unix))]
        let ino = hash_path(&entry.path());

        children.push(DirEntryInfo {
            name,
            filetype,
            ino,
        });
    }

    children.sort_by(|a, b| a.name.cmp(&b.name));
    entries.extend(children);
    Ok(entries)
}

/// Cross-platform positional read without modifying the file's seek offset.
pub(crate) fn file_pread(file: &mut File, buf: &mut [u8], offset: u64) -> Result<usize, Errno> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_at(buf, offset).map_err(io_err_to_errno)
    }

    #[cfg(not(unix))]
    {
        let saved = file.stream_position().map_err(io_err_to_errno)?;
        file.seek(SeekFrom::Start(offset))
            .map_err(io_err_to_errno)?;
        let res = file.read(buf);
        let _ = file.seek(SeekFrom::Start(saved));
        res.map_err(io_err_to_errno)
    }
}

/// Cross-platform positional write without modifying the file's seek offset.
pub(crate) fn file_pwrite(file: &mut File, buf: &[u8], offset: u64) -> Result<usize, Errno> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.write_at(buf, offset).map_err(io_err_to_errno)
    }

    #[cfg(not(unix))]
    {
        let saved = file.stream_position().map_err(io_err_to_errno)?;
        file.seek(SeekFrom::Start(offset))
            .map_err(io_err_to_errno)?;
        let res = file.write(buf);
        let _ = file.seek(SeekFrom::Start(saved));
        res.map_err(io_err_to_errno)
    }
}

/// Applies WASI `fstflags` timestamps to an open [`File`].
pub(crate) fn apply_file_times(
    file: &File,
    atim_ns: u64,
    mtim_ns: u64,
    flags: u16,
    now_realtime_ns: u64,
) -> Result<(), Errno> {
    if (flags & fstflags::ATIM != 0 && flags & fstflags::ATIM_NOW != 0)
        || (flags & fstflags::MTIM != 0 && flags & fstflags::MTIM_NOW != 0)
    {
        return Err(Errno::Inval);
    }
    let known = fstflags::ATIM | fstflags::ATIM_NOW | fstflags::MTIM | fstflags::MTIM_NOW;
    if flags & !known != 0 {
        return Err(Errno::Inval);
    }

    let mut times = fs::FileTimes::new();
    let mut changed = false;

    if flags & fstflags::ATIM != 0 {
        times = times.set_accessed(ns_to_system_time(atim_ns));
        changed = true;
    } else if flags & fstflags::ATIM_NOW != 0 {
        times = times.set_accessed(ns_to_system_time(now_realtime_ns));
        changed = true;
    }

    if flags & fstflags::MTIM != 0 {
        times = times.set_modified(ns_to_system_time(mtim_ns));
        changed = true;
    } else if flags & fstflags::MTIM_NOW != 0 {
        times = times.set_modified(ns_to_system_time(now_realtime_ns));
        changed = true;
    }

    if changed {
        file.set_times(times).map_err(io_err_to_errno)?;
    }
    Ok(())
}

fn system_time_to_ns(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn ns_to_system_time(ns: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_nanos(ns)
}

fn os_str_to_bytes(s: &std::ffi::OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        s.as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        s.to_string_lossy().as_bytes().to_vec()
    }
}

#[cfg(not(unix))]
fn hash_path(path: &Path) -> u64 {
    let mut hasher = DefaultHasher::new();
    path.hash(&mut hasher);
    let h = hasher.finish();
    if h == 0 { 1 } else { h }
}
