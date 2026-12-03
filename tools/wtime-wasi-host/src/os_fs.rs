//! OS handle-relative confined filesystem sandbox for `wtime-wasi-host`.
//!
//! Each preopened directory and every opened subdirectory retains an open OS directory
//! descriptor (`OwnedFd` on Unix).
//!
//! - **Linux**: resolves paths relative to the retained directory FD using
//!   `syscall(SYS_openat2, dirfd, rel_path, &open_how, size_of::<OpenHow>())` with
//!   `RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS` (plus `O_NOFOLLOW` when `!follow_symlinks`
//!   and `O_CLOEXEC`), falling back to component-by-component dirfd-stack traversal only if
//!   the kernel returns `ENOSYS`.
//! - **macOS** (and other Unix / Linux `ENOSYS` fallback): traverses paths component by
//!   component using a stack of open directory descriptors opened with
//!   `openat(..., O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)` and performs all final
//!   operations via `*at` syscalls (`openat`, `fstatat`, `utimensat`, `mkdirat`, `unlinkat`,
//!   `renameat`, `linkat`, `symlinkat`, `readlinkat`) with `O_NOFOLLOW` / `AT_SYMLINK_NOFOLLOW`,
//!   strictly rejecting `..` past root, absolute paths, and symlink escapes.
//! - **Windows**: retains an open Win32 directory handle (`CreateFileW` with
//!   `FILE_FLAG_BACKUP_SEMANTICS`) and its canonical extended-length path
//!   (`GetFinalPathNameByHandleW`), lexically normalizes guest paths (rejecting `..` escapes,
//!   drive prefixes, UNC paths, NUL bytes, DOS device names, and NTFS ADS), and walks
//!   component by component verifying `GetFinalPathNameByHandleW` stays strictly beneath root.
//! - **Other non-Unix**: minimal fallback so crates check cleanly on unsupported targets.

#[cfg(not(windows))]
use std::io;
#[cfg(unix)]
use std::io::SeekFrom;
#[cfg(not(any(unix, windows)))]
use std::io::SeekFrom;
#[cfg(not(windows))]
use std::io::{Read, Seek, Write};
#[cfg(not(windows))]
use std::path::Path;

#[cfg(unix)]
use crate::types::fdflags;
use crate::types::{Errno, FileType, fstflags};

/// Maximum symlink indirections allowed during component-by-component traversal.
#[cfg(unix)]
const MAX_SYMLINK_HOPS: usize = 40;

/// Maximum buffer size read from `readlinkat`.
#[cfg(unix)]
const MAX_READLINK_BYTES: usize = 64 * 1024;

/// WASI `filestat` metadata (64 bytes in linear memory).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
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

/// A single directory entry yielded by [`crate::DirReadCursor::read_batch`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirReadEntry {
    /// Entry filename (excluding `"."` and `".."`).
    pub name: String,
    /// WASI file type classification.
    pub filetype: FileType,
}

/// Options passed from WASI `path_open` to [`OsDir::open_path`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct OpenPathOptions {
    pub follow_symlinks: bool,
    pub want_dir: bool,
    pub open_read: bool,
    pub open_write: bool,
    pub want_creat: bool,
    pub want_excl: bool,
    pub want_trunc: bool,
    pub fdflags: u16,
}

/// Result of opening a path beneath an [`OsDir`].
pub(crate) enum OpenedPath {
    Dir(OsDir),
    File(OsFile),
}

// =========================================================================
// Shared guest-path validation helpers
// =========================================================================

#[cfg(not(windows))]
fn validate_guest_path_basic(guest_path: &str) -> Result<(), Errno> {
    if guest_path.is_empty() {
        return Err(Errno::NoEnt);
    }
    if guest_path.as_bytes().contains(&0) {
        return Err(Errno::Inval);
    }
    if guest_path.starts_with('/') || guest_path.starts_with('\\') {
        return Err(Errno::NotCapable);
    }
    Ok(())
}

/// Returns `true` if the first non-`.` component of `guest_path` is `..`, which always attempts
/// to traverse above the capability root directory FD.
#[cfg(unix)]
fn starts_with_parent_escape(guest_path: &str) -> bool {
    for seg in guest_path.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        return seg == "..";
    }
    false
}

/// Returns `true` if lexical normalization of `guest_path` ever dips below depth 0.
#[cfg(unix)]
fn path_lexically_escapes(guest_path: &str) -> bool {
    let mut depth: isize = 0;
    for seg in guest_path.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            depth -= 1;
            if depth < 0 {
                return true;
            }
        } else {
            depth += 1;
        }
    }
    false
}

pub(crate) fn validate_fstflags(flags: u16) -> Result<(), Errno> {
    if (flags & fstflags::ATIM != 0 && flags & fstflags::ATIM_NOW != 0)
        || (flags & fstflags::MTIM != 0 && flags & fstflags::MTIM_NOW != 0)
    {
        return Err(Errno::Inval);
    }
    let known = fstflags::ATIM | fstflags::ATIM_NOW | fstflags::MTIM | fstflags::MTIM_NOW;
    if (flags & !known) != 0 {
        return Err(Errno::Inval);
    }
    Ok(())
}

// =========================================================================
// Unix implementation: retained OwnedFd + Linux openat2 + component openat
// =========================================================================

#[cfg(unix)]
mod unix_impl {
    use super::*;

    use std::collections::VecDeque;
    use std::ffi::{CStr, CString};
    use std::fs::File;
    use std::mem::MaybeUninit;
    #[cfg(target_os = "linux")]
    use std::mem::size_of;
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    #[cfg(target_os = "linux")]
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }

    #[cfg(target_os = "linux")]
    const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
    #[cfg(target_os = "linux")]
    const RESOLVE_BENEATH: u64 = 0x08;

    #[inline]
    fn last_errno() -> i32 {
        io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO)
    }

    pub(crate) fn raw_os_errno_to_wasi(err: i32) -> Errno {
        #[allow(unreachable_patterns)]
        match err {
            libc::ENOENT => Errno::NoEnt,
            libc::EACCES => Errno::Acces,
            libc::EPERM => Errno::Perm,
            libc::EEXIST => Errno::Exist,
            libc::EAGAIN | libc::EWOULDBLOCK => Errno::Again,
            libc::EBADF => Errno::Badf,
            libc::EBUSY => Errno::Busy,
            libc::EINVAL => Errno::Inval,
            libc::EISDIR => Errno::IsDir,
            libc::ENOTDIR => Errno::NotDir,
            libc::ENOTEMPTY => Errno::NotEmpty,
            libc::ELOOP => Errno::Loop,
            libc::ENAMETOOLONG => Errno::NameTooLong,
            libc::ENOSPC => Errno::NoSpc,
            libc::EROFS => Errno::Rofs,
            libc::ESPIPE => Errno::SPipe,
            libc::EPIPE => Errno::Pipe,
            libc::EMFILE => Errno::MFile,
            libc::ENFILE => Errno::NFile,
            libc::ENOMEM => Errno::NoMem,
            libc::EMLINK => Errno::MLink,
            libc::EFBIG => Errno::FBig,
            libc::EXDEV => Errno::Xdev,
            libc::EINTR => Errno::Intr,
            libc::ENOTSUP | libc::EOPNOTSUPP => Errno::NotSup,
            libc::ENOSYS => Errno::NoSys,
            libc::EIO => Errno::Io,
            libc::ETXTBSY => Errno::TxtBsy,
            libc::ESTALE => Errno::Stale,
            libc::EOVERFLOW => Errno::Overflow,
            libc::ERANGE => Errno::Range,
            libc::EILSEQ => Errno::Ilseq,
            libc::ETIMEDOUT => Errno::TimedOut,
            libc::ENXIO => Errno::Nxio,
            libc::ENODEV => Errno::NoDev,
            libc::ENOTTY => Errno::Notty,
            _ => Errno::Io,
        }
    }

    pub(crate) fn io_err_to_errno(err: io::Error) -> Errno {
        if let Some(raw) = err.raw_os_error() {
            return raw_os_errno_to_wasi(raw);
        }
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
            io::ErrorKind::StorageFull => Errno::NoSpc,
            io::ErrorKind::NotSeekable => Errno::SPipe,
            io::ErrorKind::FileTooLarge => Errno::FBig,
            io::ErrorKind::ResourceBusy => Errno::Busy,
            io::ErrorKind::OutOfMemory => Errno::NoMem,
            _ => Errno::Io,
        }
    }

    #[inline]
    fn timespec_to_ns(sec: i64, nsec: i64) -> u64 {
        if sec < 0 {
            return 0;
        }
        (sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(nsec.max(0) as u64)
    }

    #[allow(clippy::unnecessary_cast)]
    fn stat_to_filestat(st: &libc::stat) -> FileStat {
        let mode_fmt = st.st_mode & libc::S_IFMT;
        let filetype = match mode_fmt {
            libc::S_IFDIR => FileType::Directory,
            libc::S_IFREG => FileType::RegularFile,
            libc::S_IFLNK => FileType::SymbolicLink,
            libc::S_IFCHR => FileType::CharacterDevice,
            libc::S_IFBLK => FileType::BlockDevice,
            libc::S_IFSOCK => FileType::SocketStream,
            _ => FileType::Unknown,
        };
        let size = if filetype == FileType::Directory {
            0
        } else {
            st.st_size.max(0) as u64
        };
        FileStat {
            dev: st.st_dev as u64,
            ino: st.st_ino as u64,
            filetype: filetype as u8,
            nlink: st.st_nlink as u64,
            size,
            atim: timespec_to_ns(st.st_atime as i64, st.st_atime_nsec as i64),
            mtim: timespec_to_ns(st.st_mtime as i64, st.st_mtime_nsec as i64),
            ctim: timespec_to_ns(st.st_ctime as i64, st.st_ctime_nsec as i64),
        }
    }

    fn build_timespecs(
        atim_ns: u64,
        mtim_ns: u64,
        flags: u16,
        deterministic_now_ns: Option<u64>,
    ) -> Result<Option<[libc::timespec; 2]>, Errno> {
        validate_fstflags(flags)?;
        let ns_to_ts = |ns: u64| libc::timespec {
            tv_sec: (ns / 1_000_000_000) as libc::time_t,
            tv_nsec: (ns % 1_000_000_000) as _,
        };
        let omit = libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        };
        let now_ts = || match deterministic_now_ns {
            Some(now) => ns_to_ts(now),
            None => libc::timespec {
                tv_sec: 0,
                tv_nsec: libc::UTIME_NOW,
            },
        };

        let mut changed = false;
        let atime = if (flags & fstflags::ATIM) != 0 {
            changed = true;
            ns_to_ts(atim_ns)
        } else if (flags & fstflags::ATIM_NOW) != 0 {
            changed = true;
            now_ts()
        } else {
            omit
        };
        let mtime = if (flags & fstflags::MTIM) != 0 {
            changed = true;
            ns_to_ts(mtim_ns)
        } else if (flags & fstflags::MTIM_NOW) != 0 {
            changed = true;
            now_ts()
        } else {
            omit
        };

        if changed {
            Ok(Some([atime, mtime]))
        } else {
            Ok(None)
        }
    }

    fn fstat_fd(fd: BorrowedFd<'_>) -> Result<libc::stat, Errno> {
        let mut st = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `fd` is a valid open descriptor and `st` is valid writable storage.
        let rc = unsafe { libc::fstat(fd.as_raw_fd(), st.as_mut_ptr()) };
        if rc != 0 {
            return Err(raw_os_errno_to_wasi(last_errno()));
        }
        // SAFETY: `fstat` succeeded and initialized `st`.
        Ok(unsafe { st.assume_init() })
    }

    fn fstatat_nofollow(dirfd: BorrowedFd<'_>, name: &CStr) -> Result<libc::stat, Errno> {
        let mut st = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `dirfd` is valid, `name` is NUL-terminated, and `st` is writable.
        let rc = unsafe {
            libc::fstatat(
                dirfd.as_raw_fd(),
                name.as_ptr(),
                st.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            return Err(raw_os_errno_to_wasi(last_errno()));
        }
        // SAFETY: `fstatat` succeeded and initialized `st`.
        Ok(unsafe { st.assume_init() })
    }

    fn futimens_fd(fd: BorrowedFd<'_>, times: &[libc::timespec; 2]) -> Result<(), Errno> {
        // SAFETY: `fd` is open and `times` points to a valid 2-element `timespec` array.
        let rc = unsafe { libc::futimens(fd.as_raw_fd(), times.as_ptr()) };
        if rc != 0 {
            return Err(raw_os_errno_to_wasi(last_errno()));
        }
        Ok(())
    }

    fn utimensat_nofollow(
        dirfd: BorrowedFd<'_>,
        name: &CStr,
        times: &[libc::timespec; 2],
    ) -> Result<(), Errno> {
        // SAFETY: `dirfd` is valid, `name` is NUL-terminated, and `times` has 2 elements.
        let rc = unsafe {
            libc::utimensat(
                dirfd.as_raw_fd(),
                name.as_ptr(),
                times.as_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            return Err(raw_os_errno_to_wasi(last_errno()));
        }
        Ok(())
    }

    fn readlinkat_raw(dirfd: BorrowedFd<'_>, name: &CStr) -> Result<Vec<u8>, Errno> {
        let mut cap = 256usize;
        loop {
            let mut buf = vec![0u8; cap];
            // SAFETY: `dirfd` is valid, `name` is NUL-terminated, and `buf` is writable for `cap` bytes.
            let n = unsafe {
                libc::readlinkat(
                    dirfd.as_raw_fd(),
                    name.as_ptr(),
                    buf.as_mut_ptr().cast::<libc::c_char>(),
                    cap,
                )
            };
            if n < 0 {
                return Err(raw_os_errno_to_wasi(last_errno()));
            }
            let n = n as usize;
            if n < cap {
                buf.truncate(n);
                return Ok(buf);
            }
            if cap >= MAX_READLINK_BYTES {
                return Err(Errno::NameTooLong);
            }
            cap = (cap * 2).min(MAX_READLINK_BYTES);
        }
    }

    fn openat_raw(
        dirfd: BorrowedFd<'_>,
        name: &CStr,
        flags: libc::c_int,
        mode: libc::c_uint,
    ) -> Result<OwnedFd, i32> {
        loop {
            // SAFETY: `dirfd` is open, `name` is NUL-terminated, and `mode` is promoted to `c_uint`
            // matching C variadic rules across Linux and macOS.
            let fd = unsafe { libc::openat(dirfd.as_raw_fd(), name.as_ptr(), flags, mode) };
            if fd >= 0 {
                // SAFETY: `fd` is a newly allocated owned file descriptor returned by `openat`.
                return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
            }
            let err = last_errno();
            if err == libc::EINTR {
                continue;
            }
            return Err(err);
        }
    }

    #[cfg(target_os = "linux")]
    fn openat2_raw(
        dirfd: BorrowedFd<'_>,
        rel_path: &CStr,
        flags: u64,
        mode: u64,
    ) -> Result<OwnedFd, i32> {
        let how = OpenHow {
            flags,
            mode,
            resolve: RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS,
        };
        let mut eagain_retries = 0u32;
        loop {
            // SAFETY: `dirfd` is open, `rel_path` is NUL-terminated, and `&how` has exact size
            // `size_of::<OpenHow>()` matching Linux `struct open_how`.
            let fd = unsafe {
                libc::syscall(
                    libc::SYS_openat2,
                    dirfd.as_raw_fd(),
                    rel_path.as_ptr(),
                    &how as *const OpenHow,
                    size_of::<OpenHow>(),
                )
            };
            if fd >= 0 {
                // SAFETY: `fd` is a newly allocated owned file descriptor returned by `openat2`.
                return Ok(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) });
            }
            let err = last_errno();
            if err == libc::EINTR {
                continue;
            }
            // Per `openat2(2)`, `RESOLVE_BENEATH` may return `EAGAIN` if a concurrent rename
            // elsewhere on the mount races with `..` validation; retry a bounded number of times.
            if err == libc::EAGAIN && eagain_retries < 16 {
                eagain_retries += 1;
                continue;
            }
            return Err(err);
        }
    }

    #[cfg(target_os = "linux")]
    fn map_openat2_errno(err: i32, guest_path: &str) -> Errno {
        if err == libc::EXDEV {
            return Errno::NotCapable;
        }
        if err == libc::ENOENT && path_lexically_escapes(guest_path) {
            return Errno::NotCapable;
        }
        raw_os_errno_to_wasi(err)
    }

    fn build_open_flags(opts: OpenPathOptions) -> Result<(libc::c_int, libc::c_uint), Errno> {
        #[cfg(not(target_os = "linux"))]
        if (opts.fdflags & fdflags::RSYNC) != 0 {
            return Err(Errno::NotSup);
        }
        let mut flags: libc::c_int = libc::O_CLOEXEC;
        let mode: libc::c_uint;
        if opts.want_dir {
            flags |= libc::O_RDONLY | libc::O_DIRECTORY;
            mode = 0;
        } else {
            let acc = match (opts.open_read, opts.open_write) {
                (true, true) => libc::O_RDWR,
                (false, true) => libc::O_WRONLY,
                (true, false) | (false, false) => libc::O_RDONLY,
            };
            flags |= acc;
            if opts.want_creat {
                flags |= libc::O_CREAT;
                mode = 0o666;
            } else {
                mode = 0;
            }
            if opts.want_excl {
                flags |= libc::O_EXCL;
            }
            if opts.want_trunc {
                flags |= libc::O_TRUNC;
            }
            if (opts.fdflags & fdflags::APPEND) != 0 {
                flags |= libc::O_APPEND;
            }
            if (opts.fdflags & fdflags::NONBLOCK) != 0 {
                flags |= libc::O_NONBLOCK;
            }
            if (opts.fdflags & fdflags::DSYNC) != 0 {
                flags |= libc::O_DSYNC;
            }
            if (opts.fdflags & fdflags::SYNC) != 0 {
                flags |= libc::O_SYNC;
            }
            #[cfg(target_os = "linux")]
            if (opts.fdflags & fdflags::RSYNC) != 0 {
                flags |= libc::O_RSYNC;
            }
        }
        Ok((flags, mode))
    }

    /// Handle referencing either the root `BorrowedFd` itself or an owned opened parent dir FD.
    enum DirHandle<'a> {
        Borrowed(BorrowedFd<'a>),
        Owned(OwnedFd),
    }

    impl<'a> DirHandle<'a> {
        #[inline]
        fn as_fd(&self) -> BorrowedFd<'_> {
            match self {
                Self::Borrowed(b) => *b,
                Self::Owned(o) => o.as_fd(),
            }
        }
    }

    enum Step {
        CurrentDir,
        Parent,
        Normal(CString),
    }

    fn parse_relative_steps(bytes: &[u8]) -> Result<(VecDeque<Step>, bool), Errno> {
        if bytes.is_empty() {
            return Err(Errno::NoEnt);
        }
        if bytes.contains(&0) {
            return Err(Errno::Inval);
        }
        if bytes.starts_with(b"/") || bytes.starts_with(b"\\") {
            return Err(Errno::NotCapable);
        }
        let trailing_slash = bytes.ends_with(b"/");
        let mut queue = VecDeque::new();
        let mut last_was_dot = false;
        for seg in bytes.split(|&b| b == b'/') {
            if seg.is_empty() {
                continue;
            }
            if seg == b"." {
                last_was_dot = true;
                continue;
            }
            last_was_dot = false;
            if seg == b".." {
                queue.push_back(Step::Parent);
            } else {
                let c = CString::new(seg).map_err(|_| Errno::Inval)?;
                queue.push_back(Step::Normal(c));
            }
        }
        if last_was_dot {
            queue.push_back(Step::CurrentDir);
        }
        Ok((queue, trailing_slash))
    }

    fn prepend_symlink_target(queue: &mut VecDeque<Step>, target: &[u8]) -> Result<(), Errno> {
        if target.is_empty() {
            return Err(Errno::NoEnt);
        }
        if target.starts_with(b"/") {
            return Err(Errno::NotCapable);
        }
        let target_trailing_slash = target.ends_with(b"/");
        let mut steps = Vec::new();
        let mut last_was_dot = false;
        for seg in target.split(|&b| b == b'/') {
            if seg.is_empty() {
                continue;
            }
            if seg == b"." {
                last_was_dot = true;
                continue;
            }
            last_was_dot = false;
            if seg == b".." {
                steps.push(Step::Parent);
            } else {
                let c = CString::new(seg).map_err(|_| Errno::Inval)?;
                steps.push(Step::Normal(c));
            }
        }
        if (last_was_dot || target_trailing_slash) && queue.is_empty() {
            steps.push(Step::CurrentDir);
        }
        for step in steps.into_iter().rev() {
            queue.push_front(step);
        }
        Ok(())
    }

    /// Component-by-component directory-stack traversal strictly confined beneath `root_fd`.
    ///
    /// Never passes `".."` to the kernel: `".."` pops the stack of open directory descriptors,
    /// returning [`Errno::NotCapable`] if popping past `root_fd`. Intermediate directories are
    /// always opened with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`.
    enum WalkOutcome<'a> {
        /// Path resolved to the directory handle itself (e.g. `"."`, `"sub/.."`).
        Dir(DirHandle<'a>),
        /// Path resolved to a single leaf component inside `parent`.
        Leaf {
            parent: DirHandle<'a>,
            leaf: CString,
        },
    }

    fn walk_to_target<'a>(
        root_fd: BorrowedFd<'a>,
        guest_path: &str,
        follow_final_symlink: bool,
        must_be_dir: bool,
    ) -> Result<WalkOutcome<'a>, Errno> {
        validate_guest_path_basic(guest_path)?;
        if starts_with_parent_escape(guest_path) {
            return Err(Errno::NotCapable);
        }
        let (mut queue, trailing_slash) = parse_relative_steps(guest_path.as_bytes())?;
        let lexical_escapes = path_lexically_escapes(guest_path);
        let mut dir_stack: Vec<OwnedFd> = Vec::new();
        let mut symlink_hops = MAX_SYMLINK_HOPS;

        while let Some(step) = queue.pop_front() {
            let is_last = queue.is_empty();
            match step {
                Step::CurrentDir => {}
                Step::Parent => {
                    if dir_stack.pop().is_none() {
                        return Err(Errno::NotCapable);
                    }
                }
                Step::Normal(name) => {
                    let cur_fd = dir_stack.last().map(|d| d.as_fd()).unwrap_or(root_fd);
                    let descend_as_dir = !is_last || must_be_dir || trailing_slash;

                    if descend_as_dir {
                        let open_flags =
                            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
                        match openat_raw(cur_fd, &name, open_flags, 0) {
                            Ok(next_fd) => {
                                dir_stack.push(next_fd);
                            }
                            Err(err) => {
                                // Check whether `name` is a symlink (ELOOP on Linux/macOS, or
                                // ENOTDIR on some Darwin/BSD kernels with O_DIRECTORY | O_NOFOLLOW).
                                if matches!(err, libc::ELOOP | libc::ENOTDIR)
                                    && let Ok(st) = fstatat_nofollow(cur_fd, &name)
                                    && (st.st_mode & libc::S_IFMT) == libc::S_IFLNK
                                {
                                    // If this is the final component with trailing slash and caller
                                    // asked not to follow symlinks, refuse to follow it.
                                    if is_last && !follow_final_symlink && !must_be_dir {
                                        return Err(Errno::Loop);
                                    }
                                    if symlink_hops == 0 {
                                        return Err(Errno::Loop);
                                    }
                                    symlink_hops -= 1;
                                    let target = readlinkat_raw(cur_fd, &name)?;
                                    prepend_symlink_target(&mut queue, &target)?;
                                    continue;
                                }
                                if err == libc::ENOENT && lexical_escapes {
                                    return Err(Errno::NotCapable);
                                }
                                return Err(raw_os_errno_to_wasi(err));
                            }
                        }
                    } else {
                        // Final non-directory-forced component.
                        if follow_final_symlink
                            && let Ok(st) = fstatat_nofollow(cur_fd, &name)
                            && (st.st_mode & libc::S_IFMT) == libc::S_IFLNK
                        {
                            if symlink_hops == 0 {
                                return Err(Errno::Loop);
                            }
                            symlink_hops -= 1;
                            let target = readlinkat_raw(cur_fd, &name)?;
                            prepend_symlink_target(&mut queue, &target)?;
                            continue;
                        }
                        let parent = match dir_stack.pop() {
                            Some(fd) => DirHandle::Owned(fd),
                            None => DirHandle::Borrowed(root_fd),
                        };
                        return Ok(WalkOutcome::Leaf { parent, leaf: name });
                    }
                }
            }
        }

        let dir = match dir_stack.pop() {
            Some(fd) => DirHandle::Owned(fd),
            None => DirHandle::Borrowed(root_fd),
        };
        Ok(WalkOutcome::Dir(dir))
    }

    /// Component-by-component confined open (primary on macOS, `ENOSYS` fallback on Linux).
    pub(crate) fn open_path_walk(
        root_fd: BorrowedFd<'_>,
        guest_path: &str,
        opts: OpenPathOptions,
    ) -> Result<OpenedPath, Errno> {
        validate_guest_path_basic(guest_path)?;
        if starts_with_parent_escape(guest_path) {
            return Err(Errno::NotCapable);
        }
        let (mut queue, trailing_slash) = parse_relative_steps(guest_path.as_bytes())?;
        let lexical_escapes = path_lexically_escapes(guest_path);
        let mut dir_stack: Vec<OwnedFd> = Vec::new();
        let mut symlink_hops = MAX_SYMLINK_HOPS;
        let (base_flags, mode) = build_open_flags(opts)?;

        while let Some(step) = queue.pop_front() {
            let is_last = queue.is_empty();
            match step {
                Step::CurrentDir => {}
                Step::Parent => {
                    if dir_stack.pop().is_none() {
                        return Err(Errno::NotCapable);
                    }
                }
                Step::Normal(name) => {
                    let cur_fd = dir_stack.last().map(|d| d.as_fd()).unwrap_or(root_fd);
                    if !is_last {
                        let dir_flags =
                            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
                        match openat_raw(cur_fd, &name, dir_flags, 0) {
                            Ok(next_fd) => dir_stack.push(next_fd),
                            Err(err) => {
                                if matches!(err, libc::ELOOP | libc::ENOTDIR)
                                    && let Ok(st) = fstatat_nofollow(cur_fd, &name)
                                    && (st.st_mode & libc::S_IFMT) == libc::S_IFLNK
                                {
                                    if symlink_hops == 0 {
                                        return Err(Errno::Loop);
                                    }
                                    symlink_hops -= 1;
                                    let target = readlinkat_raw(cur_fd, &name)?;
                                    prepend_symlink_target(&mut queue, &target)?;
                                    continue;
                                }
                                if err == libc::ENOENT && lexical_escapes {
                                    return Err(Errno::NotCapable);
                                }
                                return Err(raw_os_errno_to_wasi(err));
                            }
                        }
                        continue;
                    }

                    // Final component: ALWAYS pass `O_NOFOLLOW` to the kernel!
                    let mut final_flags = base_flags | libc::O_NOFOLLOW;
                    if trailing_slash && !opts.want_dir {
                        final_flags |= libc::O_DIRECTORY;
                    }
                    match openat_raw(cur_fd, &name, final_flags, mode) {
                        Ok(fd) => return classify_opened_fd(fd, opts),
                        Err(err) => {
                            if matches!(err, libc::ELOOP | libc::ENOTDIR)
                                && let Ok(st) = fstatat_nofollow(cur_fd, &name)
                                && (st.st_mode & libc::S_IFMT) == libc::S_IFLNK
                            {
                                if !opts.follow_symlinks {
                                    return Err(Errno::Loop);
                                }
                                if symlink_hops == 0 {
                                    return Err(Errno::Loop);
                                }
                                symlink_hops -= 1;
                                let target = readlinkat_raw(cur_fd, &name)?;
                                prepend_symlink_target(&mut queue, &target)?;
                                continue;
                            }
                            if err == libc::ENOENT && lexical_escapes {
                                return Err(Errno::NotCapable);
                            }
                            return Err(raw_os_errno_to_wasi(err));
                        }
                    }
                }
            }
        }

        // Empty step queue (e.g., `"."`, `"child/."`, or `"sub/.."`): return or reopen
        // the resolved directory descriptor.
        if opts.want_creat && opts.want_excl {
            return Err(Errno::Exist);
        }
        if !opts.want_dir && (opts.want_creat || opts.want_trunc || opts.open_write) {
            return Err(Errno::IsDir);
        }
        if let Some(fd) = dir_stack.pop() {
            return Ok(OpenedPath::Dir(OsDir { fd }));
        }
        let reopen = openat_raw(
            root_fd,
            c".",
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            0,
        )
        .map_err(raw_os_errno_to_wasi)?;
        Ok(OpenedPath::Dir(OsDir { fd: reopen }))
    }

    fn classify_opened_fd(fd: OwnedFd, opts: OpenPathOptions) -> Result<OpenedPath, Errno> {
        let st = fstat_fd(fd.as_fd())?;
        if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
            if !opts.want_dir && (opts.want_trunc || opts.open_write) {
                return Err(Errno::IsDir);
            }
            Ok(OpenedPath::Dir(OsDir { fd }))
        } else {
            if opts.want_dir {
                return Err(Errno::NotDir);
            }
            Ok(OpenedPath::File(OsFile {
                file: File::from(fd),
            }))
        }
    }

    /// Returns `true` if `path` contains only empty and `"."` segments (e.g., `""`, `"."`,
    /// `"./"`, `"./."`). Callers must validate leading slashes first.
    fn is_pure_self_dir(path: &str) -> bool {
        path.split('/').all(|seg| seg.is_empty() || seg == ".")
    }

    /// Opens a directory strictly beneath `root_fd` using Linux `openat2` (with `ENOSYS`
    /// fallback) or macOS component-by-component traversal.
    fn open_dir_beneath<'a>(
        root_fd: BorrowedFd<'a>,
        rel_dir: &str,
    ) -> Result<DirHandle<'a>, Errno> {
        if rel_dir.is_empty() {
            return Ok(DirHandle::Borrowed(root_fd));
        }
        validate_guest_path_basic(rel_dir)?;
        if is_pure_self_dir(rel_dir) {
            return Ok(DirHandle::Borrowed(root_fd));
        }
        if starts_with_parent_escape(rel_dir) {
            return Err(Errno::NotCapable);
        }
        #[cfg(target_os = "linux")]
        {
            let c_rel = CString::new(rel_dir).map_err(|_| Errno::Inval)?;
            let flags = (libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) as u64;
            match openat2_raw(root_fd, &c_rel, flags, 0) {
                Ok(fd) => return Ok(DirHandle::Owned(fd)),
                Err(libc::ENOSYS) => {}
                Err(err) => return Err(map_openat2_errno(err, rel_dir)),
            }
        }
        match walk_to_target(root_fd, rel_dir, true, true)? {
            WalkOutcome::Dir(handle) => Ok(handle),
            WalkOutcome::Leaf { .. } => Err(Errno::NotDir),
        }
    }

    /// Splits a guest path into either a resolved directory handle (when the path resolves
    /// purely to the capability root or ends in `"."` / `".."`) or
    /// `(parent_dir_handle, leaf_name, trailing_slash)` without following a symlink in the
    /// final normal leaf component.
    ///
    /// On Linux, parent traversal uses `openat2(..., RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS)`
    /// (falling back to component walk only on `ENOSYS`). On macOS, parent traversal uses
    /// component-by-component dirfd-stack `openat(..., O_DIRECTORY | O_NOFOLLOW)`.
    enum SplitLeaf<'a> {
        /// The entire normalized relative path resolves purely to the capability root itself
        /// (e.g., `"."`, `"./"`, `"./."`).
        SelfDir,
        /// The path ends in `"."` or `".."` after one or more path components and resolves to
        /// an existing directory strictly beneath `root_fd` (e.g., `"child/."`, `"a/b/."`,
        /// `"a/.."`, `"a/b/.."`).
        ResolvedDir {
            dir: DirHandle<'a>,
            ends_with_dot: bool,
        },
        Child {
            parent: DirHandle<'a>,
            leaf: CString,
            trailing_slash: bool,
        },
    }

    fn resolve_parent_and_leaf<'a>(
        root_fd: BorrowedFd<'a>,
        guest_path: &str,
    ) -> Result<SplitLeaf<'a>, Errno> {
        validate_guest_path_basic(guest_path)?;
        if starts_with_parent_escape(guest_path) {
            return Err(Errno::NotCapable);
        }
        let trailing_slash = guest_path.ends_with('/');
        let trimmed = guest_path.trim_end_matches('/');
        if trimmed.is_empty() || is_pure_self_dir(trimmed) {
            return Ok(SplitLeaf::SelfDir);
        }
        let (parent_str, leaf_str) = match trimmed.rfind('/') {
            Some(idx) => (&trimmed[..idx], &trimmed[idx + 1..]),
            None => ("", trimmed),
        };
        if leaf_str == "." {
            let dir = open_dir_beneath(root_fd, parent_str)?;
            return Ok(SplitLeaf::ResolvedDir {
                dir,
                ends_with_dot: true,
            });
        }
        if leaf_str == ".." {
            let dir = open_dir_beneath(root_fd, trimmed)?;
            return Ok(SplitLeaf::ResolvedDir {
                dir,
                ends_with_dot: false,
            });
        }
        let leaf = CString::new(leaf_str).map_err(|_| Errno::Inval)?;
        let parent = if parent_str.is_empty() || is_pure_self_dir(parent_str) {
            DirHandle::Borrowed(root_fd)
        } else {
            open_dir_beneath(root_fd, parent_str)?
        };
        Ok(SplitLeaf::Child {
            parent,
            leaf,
            trailing_slash,
        })
    }

    /// Retained OS directory capability descriptor (`OwnedFd` on Unix).
    #[derive(Debug)]
    pub(crate) struct OsDir {
        fd: OwnedFd,
    }

    impl OsDir {
        /// Opens a host directory for a preopened WASI directory capability.
        pub(crate) fn open_preopen(host_path: &Path) -> io::Result<Self> {
            let c_path = CString::new(host_path.as_os_str().as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "host path contains NUL byte")
            })?;
            let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
            // SAFETY: `c_path` is NUL-terminated.
            let raw = unsafe { libc::open(c_path.as_ptr(), flags) };
            if raw < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `raw` is a newly opened directory descriptor owned by `Self`.
            Ok(Self {
                fd: unsafe { OwnedFd::from_raw_fd(raw) },
            })
        }

        #[inline]
        pub(crate) fn as_fd(&self) -> BorrowedFd<'_> {
            self.fd.as_fd()
        }

        pub(crate) fn stat_self(&self) -> Result<FileStat, Errno> {
            let st = fstat_fd(self.as_fd())?;
            Ok(stat_to_filestat(&st))
        }

        pub(crate) fn set_times_self(
            &self,
            atim_ns: u64,
            mtim_ns: u64,
            flags: u16,
            deterministic_now_ns: Option<u64>,
        ) -> Result<(), Errno> {
            if let Some(times) = build_timespecs(atim_ns, mtim_ns, flags, deterministic_now_ns)? {
                futimens_fd(self.as_fd(), &times)?;
            }
            Ok(())
        }

        pub(crate) fn sync_all(&self) -> Result<(), Errno> {
            // SAFETY: `self.fd` is a valid open directory descriptor.
            let rc = unsafe { libc::fsync(self.fd.as_raw_fd()) };
            if rc != 0 {
                let err = last_errno();
                // Some filesystems do not support fsync on directories; EINVAL/EROFS is benign.
                if !matches!(err, libc::EINVAL | libc::EROFS | libc::EBADF) {
                    return Err(raw_os_errno_to_wasi(err));
                }
            }
            Ok(())
        }

        /// Opens an incremental streaming cursor over this directory's entries via `openat(".")` +
        /// `fdopendir`, without materializing the entire directory upfront.
        pub(crate) fn open_cursor(&self) -> Result<OsDirCursor, Errno> {
            let fresh_fd = openat_raw(
                self.as_fd(),
                c".",
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                0,
            )
            .map_err(raw_os_errno_to_wasi)?;

            let raw_fd = std::os::fd::IntoRawFd::into_raw_fd(fresh_fd);
            // SAFETY: `raw_fd` is a fresh open directory FD whose ownership transfers to `fdopendir`.
            let dirp = unsafe { libc::fdopendir(raw_fd) };
            if dirp.is_null() {
                let err = last_errno();
                // SAFETY: `fdopendir` failed so we still own `raw_fd` and must close it.
                unsafe {
                    libc::close(raw_fd);
                }
                return Err(raw_os_errno_to_wasi(err));
            }
            Ok(OsDirCursor { dirp, eof: false })
        }

        /// Reads entries directly from the retained directory descriptor via `openat(".")` +
        /// `fdopendir` + `readdir`, without touching host path strings.
        pub(crate) fn readdir(&self) -> Result<Vec<DirEntryInfo>, Errno> {
            let dir_st = fstat_fd(self.as_fd())?;
            let dir_stat = stat_to_filestat(&dir_st);

            let fresh_fd = openat_raw(
                self.as_fd(),
                c".",
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                0,
            )
            .map_err(raw_os_errno_to_wasi)?;

            let raw_fd = std::os::fd::IntoRawFd::into_raw_fd(fresh_fd);
            // SAFETY: `raw_fd` is a fresh open directory FD whose ownership transfers to `fdopendir`.
            let dirp = unsafe { libc::fdopendir(raw_fd) };
            if dirp.is_null() {
                let err = last_errno();
                // SAFETY: `fdopendir` failed so we still own `raw_fd` and must close it.
                unsafe {
                    libc::close(raw_fd);
                }
                return Err(raw_os_errno_to_wasi(err));
            }

            struct DirGuard(*mut libc::DIR);
            impl Drop for DirGuard {
                fn drop(&mut self) {
                    // SAFETY: `self.0` is a valid `DIR*` returned by `fdopendir`.
                    unsafe {
                        libc::closedir(self.0);
                    }
                }
            }
            let _guard = DirGuard(dirp);

            let mut entries = vec![
                DirEntryInfo {
                    name: b".".to_vec(),
                    filetype: FileType::Directory,
                    ino: dir_stat.ino,
                },
                DirEntryInfo {
                    name: b"..".to_vec(),
                    filetype: FileType::Directory,
                    ino: dir_stat.ino,
                },
            ];

            let mut children = Vec::new();
            loop {
                clear_errno();
                // SAFETY: `dirp` is a valid open directory stream.
                let ent = unsafe { libc::readdir(dirp) };
                if ent.is_null() {
                    let err = last_errno();
                    if err != 0 {
                        return Err(raw_os_errno_to_wasi(err));
                    }
                    break;
                }
                // SAFETY: `ent` is a valid non-null `dirent` pointer from `readdir`.
                let (name_bytes, d_ino, d_type) = unsafe {
                    let cstr = CStr::from_ptr((*ent).d_name.as_ptr());
                    #[allow(clippy::unnecessary_cast)]
                    let ino = (*ent).d_ino as u64;
                    (cstr.to_bytes().to_vec(), ino, (*ent).d_type)
                };
                if name_bytes == b"." || name_bytes == b".." {
                    continue;
                }
                let filetype = match d_type {
                    libc::DT_REG => FileType::RegularFile,
                    libc::DT_DIR => FileType::Directory,
                    libc::DT_LNK => FileType::SymbolicLink,
                    libc::DT_CHR => FileType::CharacterDevice,
                    libc::DT_BLK => FileType::BlockDevice,
                    libc::DT_SOCK => FileType::SocketStream,
                    _ => {
                        if let Ok(c_name) = CString::new(name_bytes.as_slice())
                            && let Ok(st) = fstatat_nofollow(self.as_fd(), &c_name)
                        {
                            let fs = stat_to_filestat(&st);
                            match fs.filetype {
                                1 => FileType::BlockDevice,
                                2 => FileType::CharacterDevice,
                                3 => FileType::Directory,
                                4 => FileType::RegularFile,
                                5 => FileType::SocketDgram,
                                6 => FileType::SocketStream,
                                7 => FileType::SymbolicLink,
                                _ => FileType::Unknown,
                            }
                        } else {
                            FileType::Unknown
                        }
                    }
                };
                children.push(DirEntryInfo {
                    name: name_bytes,
                    filetype,
                    ino: d_ino,
                });
            }

            children.sort_by(|a, b| a.name.cmp(&b.name));
            entries.extend(children);
            Ok(entries)
        }

        /// Opens a file or subdirectory strictly confined beneath this directory FD.
        pub(crate) fn open_path(
            &self,
            guest_path: &str,
            opts: OpenPathOptions,
        ) -> Result<OpenedPath, Errno> {
            validate_guest_path_basic(guest_path)?;
            if starts_with_parent_escape(guest_path) {
                return Err(Errno::NotCapable);
            }

            #[cfg(target_os = "linux")]
            {
                let c_rel = CString::new(guest_path).map_err(|_| Errno::Inval)?;
                let (mut flags, mode) = build_open_flags(opts)?;
                if !opts.follow_symlinks {
                    flags |= libc::O_NOFOLLOW;
                }
                match openat2_raw(self.as_fd(), &c_rel, flags as u64, u64::from(mode)) {
                    Ok(fd) => return classify_opened_fd(fd, opts),
                    Err(libc::ENOSYS) => {}
                    Err(err) => return Err(map_openat2_errno(err, guest_path)),
                }
            }

            open_path_walk(self.as_fd(), guest_path, opts)
        }

        /// Stats a path strictly beneath this directory FD (`AT_SYMLINK_NOFOLLOW` when `!follow`).
        pub(crate) fn stat_path(
            &self,
            guest_path: &str,
            follow_symlinks: bool,
        ) -> Result<FileStat, Errno> {
            validate_guest_path_basic(guest_path)?;
            if starts_with_parent_escape(guest_path) {
                return Err(Errno::NotCapable);
            }

            let trailing_slash = guest_path.ends_with('/');
            let effective_follow = follow_symlinks || trailing_slash;

            #[cfg(target_os = "linux")]
            if effective_follow {
                let c_rel = CString::new(guest_path).map_err(|_| Errno::Inval)?;
                let mut flags = (libc::O_PATH | libc::O_CLOEXEC) as u64;
                if !follow_symlinks && trailing_slash {
                    flags |= libc::O_NOFOLLOW as u64;
                }
                match openat2_raw(self.as_fd(), &c_rel, flags, 0) {
                    Ok(fd) => {
                        let st = fstat_fd(fd.as_fd())?;
                        return Ok(stat_to_filestat(&st));
                    }
                    Err(libc::ENOSYS) => {}
                    Err(err) => return Err(map_openat2_errno(err, guest_path)),
                }
            }

            if !effective_follow {
                return match resolve_parent_and_leaf(self.as_fd(), guest_path)? {
                    SplitLeaf::SelfDir => self.stat_self(),
                    SplitLeaf::ResolvedDir { dir, .. } => {
                        let st = fstat_fd(dir.as_fd())?;
                        Ok(stat_to_filestat(&st))
                    }
                    SplitLeaf::Child { parent, leaf, .. } => {
                        let st = fstatat_nofollow(parent.as_fd(), &leaf)?;
                        Ok(stat_to_filestat(&st))
                    }
                };
            }

            // macOS (or Linux ENOSYS fallback) with follow_symlinks == true.
            match walk_to_target(self.as_fd(), guest_path, follow_symlinks, false)? {
                WalkOutcome::Dir(dir) => {
                    let st = fstat_fd(dir.as_fd())?;
                    Ok(stat_to_filestat(&st))
                }
                WalkOutcome::Leaf { parent, leaf, .. } => {
                    let st = fstatat_nofollow(parent.as_fd(), &leaf)?;
                    Ok(stat_to_filestat(&st))
                }
            }
        }

        /// Sets timestamps on a path beneath this directory FD.
        ///
        /// When `!follow_symlinks`, uses `utimensat(..., AT_SYMLINK_NOFOLLOW)` to update symlink
        /// timestamps natively without following them.
        pub(crate) fn set_times_path(
            &self,
            guest_path: &str,
            follow_symlinks: bool,
            atim_ns: u64,
            mtim_ns: u64,
            flags: u16,
            deterministic_now_ns: Option<u64>,
        ) -> Result<(), Errno> {
            validate_guest_path_basic(guest_path)?;
            if starts_with_parent_escape(guest_path) {
                return Err(Errno::NotCapable);
            }
            let times = build_timespecs(atim_ns, mtim_ns, flags, deterministic_now_ns)?;

            let trailing_slash = guest_path.ends_with('/');
            if !follow_symlinks && !trailing_slash {
                return match resolve_parent_and_leaf(self.as_fd(), guest_path)? {
                    SplitLeaf::SelfDir => {
                        if let Some(ts) = times {
                            futimens_fd(self.as_fd(), &ts)?;
                        }
                        Ok(())
                    }
                    SplitLeaf::ResolvedDir { dir, .. } => {
                        if let Some(ts) = times {
                            futimens_fd(dir.as_fd(), &ts)?;
                        }
                        Ok(())
                    }
                    SplitLeaf::Child { parent, leaf, .. } => {
                        if let Some(ts) = times {
                            utimensat_nofollow(parent.as_fd(), &leaf, &ts)?;
                        } else {
                            // Verify target exists even when neither ATIM nor MTIM is modified.
                            let _ = fstatat_nofollow(parent.as_fd(), &leaf)?;
                        }
                        Ok(())
                    }
                };
            }

            #[cfg(target_os = "linux")]
            {
                let c_rel = CString::new(guest_path).map_err(|_| Errno::Inval)?;
                let rd_flags = (libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC) as u64;
                let res = match openat2_raw(self.as_fd(), &c_rel, rd_flags, 0) {
                    Ok(fd) => Ok(fd),
                    Err(libc::EACCES) => {
                        let wr_flags = (libc::O_WRONLY | libc::O_NONBLOCK | libc::O_CLOEXEC) as u64;
                        openat2_raw(self.as_fd(), &c_rel, wr_flags, 0)
                    }
                    Err(e) => Err(e),
                };
                match res {
                    Ok(fd) => {
                        if let Some(ts) = times {
                            futimens_fd(fd.as_fd(), &ts)?;
                        }
                        return Ok(());
                    }
                    Err(libc::ENOSYS) => {}
                    Err(err) => return Err(map_openat2_errno(err, guest_path)),
                }
            }

            // macOS (or Linux ENOSYS fallback) with follow_symlinks == true (or trailing slash).
            match walk_to_target(self.as_fd(), guest_path, follow_symlinks, false)? {
                WalkOutcome::Dir(dir) => {
                    if let Some(ts) = times {
                        futimens_fd(dir.as_fd(), &ts)?;
                    }
                    Ok(())
                }
                WalkOutcome::Leaf { parent, leaf, .. } => {
                    if let Some(ts) = times {
                        utimensat_nofollow(parent.as_fd(), &leaf, &ts)?;
                    } else {
                        let _ = fstatat_nofollow(parent.as_fd(), &leaf)?;
                    }
                    Ok(())
                }
            }
        }

        pub(crate) fn create_dir(&self, guest_path: &str) -> Result<(), Errno> {
            match resolve_parent_and_leaf(self.as_fd(), guest_path)? {
                SplitLeaf::SelfDir | SplitLeaf::ResolvedDir { .. } => Err(Errno::Exist),
                SplitLeaf::Child { parent, leaf, .. } => {
                    // SAFETY: `parent` is an open dir FD and `leaf` is a single NUL-terminated component.
                    let rc =
                        unsafe { libc::mkdirat(parent.as_fd().as_raw_fd(), leaf.as_ptr(), 0o777) };
                    if rc != 0 {
                        return Err(raw_os_errno_to_wasi(last_errno()));
                    }
                    Ok(())
                }
            }
        }

        pub(crate) fn remove_dir(&self, guest_path: &str) -> Result<(), Errno> {
            match resolve_parent_and_leaf(self.as_fd(), guest_path)? {
                SplitLeaf::SelfDir
                | SplitLeaf::ResolvedDir {
                    ends_with_dot: true,
                    ..
                } => Err(Errno::Inval),
                SplitLeaf::ResolvedDir {
                    ends_with_dot: false,
                    ..
                } => Err(Errno::Busy),
                SplitLeaf::Child { parent, leaf, .. } => {
                    // SAFETY: `parent` is an open dir FD and `leaf` is a single NUL-terminated component.
                    let rc = unsafe {
                        libc::unlinkat(
                            parent.as_fd().as_raw_fd(),
                            leaf.as_ptr(),
                            libc::AT_REMOVEDIR,
                        )
                    };
                    if rc != 0 {
                        return Err(raw_os_errno_to_wasi(last_errno()));
                    }
                    Ok(())
                }
            }
        }

        pub(crate) fn unlink_file(&self, guest_path: &str) -> Result<(), Errno> {
            match resolve_parent_and_leaf(self.as_fd(), guest_path)? {
                SplitLeaf::SelfDir | SplitLeaf::ResolvedDir { .. } => Err(Errno::IsDir),
                SplitLeaf::Child {
                    parent,
                    leaf,
                    trailing_slash,
                } => {
                    if trailing_slash {
                        let st = fstatat_nofollow(parent.as_fd(), &leaf)?;
                        return Err(if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
                            Errno::IsDir
                        } else {
                            Errno::NotDir
                        });
                    }
                    // SAFETY: `parent` is an open dir FD and `leaf` is a single NUL-terminated component.
                    let rc =
                        unsafe { libc::unlinkat(parent.as_fd().as_raw_fd(), leaf.as_ptr(), 0) };
                    if rc != 0 {
                        let err = last_errno();
                        // macOS returns EPERM when unlinking a directory; WASI expects EISDIR.
                        if err == libc::EPERM
                            && let Ok(st) = fstatat_nofollow(parent.as_fd(), &leaf)
                            && (st.st_mode & libc::S_IFMT) == libc::S_IFDIR
                        {
                            return Err(Errno::IsDir);
                        }
                        return Err(raw_os_errno_to_wasi(err));
                    }
                    Ok(())
                }
            }
        }

        pub(crate) fn rename_to(
            &self,
            old_path: &str,
            new_dir: &OsDir,
            new_path: &str,
        ) -> Result<(), Errno> {
            let (old_parent, old_leaf) = match resolve_parent_and_leaf(self.as_fd(), old_path)? {
                SplitLeaf::SelfDir | SplitLeaf::ResolvedDir { .. } => return Err(Errno::Busy),
                SplitLeaf::Child { parent, leaf, .. } => (parent, leaf),
            };
            let (new_parent, new_leaf) = match resolve_parent_and_leaf(new_dir.as_fd(), new_path)? {
                SplitLeaf::SelfDir | SplitLeaf::ResolvedDir { .. } => return Err(Errno::Busy),
                SplitLeaf::Child { parent, leaf, .. } => (parent, leaf),
            };
            // SAFETY: both parent FDs are open directories and both leaves are single NUL-terminated components.
            let rc = unsafe {
                libc::renameat(
                    old_parent.as_fd().as_raw_fd(),
                    old_leaf.as_ptr(),
                    new_parent.as_fd().as_raw_fd(),
                    new_leaf.as_ptr(),
                )
            };
            if rc != 0 {
                return Err(raw_os_errno_to_wasi(last_errno()));
            }
            Ok(())
        }

        pub(crate) fn link_to(
            &self,
            old_path: &str,
            follow_symlinks: bool,
            new_dir: &OsDir,
            new_path: &str,
        ) -> Result<(), Errno> {
            let (old_parent, old_leaf) = if follow_symlinks {
                match walk_to_target(self.as_fd(), old_path, true, false)? {
                    WalkOutcome::Dir(_) => return Err(Errno::Perm),
                    WalkOutcome::Leaf { parent, leaf, .. } => (parent, leaf),
                }
            } else {
                match resolve_parent_and_leaf(self.as_fd(), old_path)? {
                    SplitLeaf::SelfDir | SplitLeaf::ResolvedDir { .. } => return Err(Errno::Perm),
                    SplitLeaf::Child { parent, leaf, .. } => (parent, leaf),
                }
            };
            let (new_parent, new_leaf) = match resolve_parent_and_leaf(new_dir.as_fd(), new_path)? {
                SplitLeaf::SelfDir | SplitLeaf::ResolvedDir { .. } => return Err(Errno::Exist),
                SplitLeaf::Child { parent, leaf, .. } => (parent, leaf),
            };
            // SAFETY: both parent FDs are open directories and both leaves are single components.
            // Passing flags=0 ensures the kernel never follows a concurrently swapped symlink.
            let rc = unsafe {
                libc::linkat(
                    old_parent.as_fd().as_raw_fd(),
                    old_leaf.as_ptr(),
                    new_parent.as_fd().as_raw_fd(),
                    new_leaf.as_ptr(),
                    0,
                )
            };
            if rc != 0 {
                return Err(raw_os_errno_to_wasi(last_errno()));
            }
            Ok(())
        }

        pub(crate) fn readlink(&self, guest_path: &str) -> Result<Vec<u8>, Errno> {
            match resolve_parent_and_leaf(self.as_fd(), guest_path)? {
                SplitLeaf::SelfDir | SplitLeaf::ResolvedDir { .. } => Err(Errno::Inval),
                SplitLeaf::Child {
                    parent,
                    leaf,
                    trailing_slash,
                } => {
                    if trailing_slash {
                        return Err(Errno::Inval);
                    }
                    let target = readlinkat_raw(parent.as_fd(), &leaf)?;
                    if target.starts_with(b"/") {
                        // Never leak host absolute paths outside the sandbox.
                        return Err(Errno::NotCapable);
                    }
                    Ok(target)
                }
            }
        }

        pub(crate) fn symlink(&self, link_target: &str, link_path: &str) -> Result<(), Errno> {
            if link_target.is_empty()
                || link_target.starts_with('/')
                || link_target.starts_with('\\')
            {
                return Err(Errno::NotCapable);
            }
            let c_target = CString::new(link_target).map_err(|_| Errno::Inval)?;
            match resolve_parent_and_leaf(self.as_fd(), link_path)? {
                SplitLeaf::SelfDir | SplitLeaf::ResolvedDir { .. } => Err(Errno::Exist),
                SplitLeaf::Child { parent, leaf, .. } => {
                    // SAFETY: `parent` is an open dir FD and both strings are NUL-terminated.
                    let rc = unsafe {
                        libc::symlinkat(
                            c_target.as_ptr(),
                            parent.as_fd().as_raw_fd(),
                            leaf.as_ptr(),
                        )
                    };
                    if rc != 0 {
                        return Err(raw_os_errno_to_wasi(last_errno()));
                    }
                    Ok(())
                }
            }
        }
    }

    /// Incremental OS directory stream cursor backed by `fdopendir`/`readdir`.
    pub(crate) struct OsDirCursor {
        dirp: *mut libc::DIR,
        eof: bool,
    }

    // SAFETY: `OsDirCursor` exclusively owns a freshly opened `DIR*` stream from `fdopendir`,
    // never exposes it concurrently (callers serialize access via `&mut self` / `Mutex`), and
    // closes it deterministically on EOF or `Drop`.
    unsafe impl Send for OsDirCursor {}

    impl OsDirCursor {
        fn close_stream(&mut self) {
            if !self.dirp.is_null() {
                // SAFETY: `self.dirp` is exclusively owned by `self` and was returned by `fdopendir`.
                unsafe {
                    libc::closedir(self.dirp);
                }
                self.dirp = std::ptr::null_mut();
            }
            self.eof = true;
        }

        pub(crate) fn read_batch(
            &mut self,
            max_entries: usize,
            max_bytes: usize,
        ) -> Result<(Vec<DirReadEntry>, bool), Errno> {
            if self.eof || self.dirp.is_null() {
                return Ok((Vec::new(), true));
            }
            let max_entries = max_entries.max(1);
            let max_bytes = max_bytes.max(1);
            let mut batch = Vec::new();
            let mut total_bytes = 0usize;

            loop {
                clear_errno();
                // SAFETY: `self.dirp` is a valid non-null open `DIR*` owned exclusively by `self`.
                let ent = unsafe { libc::readdir(self.dirp) };
                if ent.is_null() {
                    let err = last_errno();
                    self.close_stream();
                    if err != 0 {
                        return Err(raw_os_errno_to_wasi(err));
                    }
                    return Ok((batch, true));
                }
                // SAFETY: `ent` is a valid non-null `dirent` pointer from `readdir`, copied out
                // before the next `readdir`/`closedir` call.
                let (name_bytes, d_type) = unsafe {
                    let cstr = CStr::from_ptr((*ent).d_name.as_ptr());
                    (cstr.to_bytes().to_vec(), (*ent).d_type)
                };
                if name_bytes == b"." || name_bytes == b".." {
                    continue;
                }
                let filetype = match d_type {
                    libc::DT_REG => FileType::RegularFile,
                    libc::DT_DIR => FileType::Directory,
                    libc::DT_LNK => FileType::SymbolicLink,
                    libc::DT_CHR => FileType::CharacterDevice,
                    libc::DT_BLK => FileType::BlockDevice,
                    libc::DT_SOCK => FileType::SocketStream,
                    _ => {
                        // SAFETY: `self.dirp` is open; `dirfd` borrows its underlying OS fd.
                        let dfd = unsafe { libc::dirfd(self.dirp) };
                        if dfd >= 0
                            && let Ok(c_name) = CString::new(name_bytes.as_slice())
                            // SAFETY: `dfd` remains open for the duration of this `fstatat` call.
                            && let Ok(st) =
                                fstatat_nofollow(unsafe { BorrowedFd::borrow_raw(dfd) }, &c_name)
                        {
                            let fs = stat_to_filestat(&st);
                            match fs.filetype {
                                1 => FileType::BlockDevice,
                                2 => FileType::CharacterDevice,
                                3 => FileType::Directory,
                                4 => FileType::RegularFile,
                                5 => FileType::SocketDgram,
                                6 => FileType::SocketStream,
                                7 => FileType::SymbolicLink,
                                _ => FileType::Unknown,
                            }
                        } else {
                            FileType::Unknown
                        }
                    }
                };
                let name = String::from_utf8_lossy(&name_bytes).into_owned();
                total_bytes = total_bytes.saturating_add(24usize.saturating_add(name.len()));
                batch.push(DirReadEntry { name, filetype });
                if batch.len() >= max_entries || total_bytes >= max_bytes {
                    return Ok((batch, false));
                }
            }
        }
    }

    impl Drop for OsDirCursor {
        fn drop(&mut self) {
            self.close_stream();
        }
    }

    #[inline]
    fn clear_errno() {
        #[cfg(target_os = "linux")]
        unsafe {
            *libc::__errno_location() = 0;
        }
        #[cfg(target_os = "macos")]
        unsafe {
            *libc::__error() = 0;
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {}
    }

    /// RAII guard that temporarily clears `O_APPEND` on a file descriptor for positional `pwrite`
    /// (on Linux, `pwrite(2)` ignores `offset` while `O_APPEND` is set on the open file
    /// description) and restores the original status flags on drop.
    struct ClearAppendGuard {
        raw_fd: libc::c_int,
        saved_flags: Option<libc::c_int>,
    }

    impl ClearAppendGuard {
        fn enter(raw_fd: libc::c_int) -> Result<Self, Errno> {
            // SAFETY: `raw_fd` is an open descriptor owned exclusively by `OsFile`.
            let fl = unsafe { libc::fcntl(raw_fd, libc::F_GETFL) };
            if fl < 0 {
                return Err(raw_os_errno_to_wasi(last_errno()));
            }
            if (fl & libc::O_APPEND) == 0 {
                return Ok(Self {
                    raw_fd,
                    saved_flags: None,
                });
            }
            // SAFETY: clearing `O_APPEND` via `F_SETFL` affects only this open file description.
            if unsafe { libc::fcntl(raw_fd, libc::F_SETFL, fl & !libc::O_APPEND) } < 0 {
                return Err(raw_os_errno_to_wasi(last_errno()));
            }
            Ok(Self {
                raw_fd,
                saved_flags: Some(fl),
            })
        }
    }

    impl Drop for ClearAppendGuard {
        fn drop(&mut self) {
            if let Some(fl) = self.saved_flags {
                // SAFETY: restoring previously fetched `F_GETFL` status flags on the same open fd.
                unsafe {
                    let _ = libc::fcntl(self.raw_fd, libc::F_SETFL, fl);
                }
            }
        }
    }

    /// Retained OS regular-file descriptor (`File` wrapping `OwnedFd` on Unix).
    #[derive(Debug)]
    pub(crate) struct OsFile {
        file: File,
    }

    impl OsFile {
        #[inline]
        pub(crate) fn as_raw_fd(&self) -> libc::c_int {
            self.file.as_raw_fd()
        }

        pub(crate) fn read(&mut self, buf: &mut [u8]) -> Result<usize, Errno> {
            self.file.read(buf).map_err(io_err_to_errno)
        }

        pub(crate) fn write(&mut self, buf: &[u8]) -> Result<usize, Errno> {
            self.file.write(buf).map_err(io_err_to_errno)
        }

        pub(crate) fn pread(&self, buf: &mut [u8], offset: u64) -> Result<usize, Errno> {
            let off = libc::off_t::try_from(offset).map_err(|_| Errno::Inval)?;
            loop {
                // SAFETY: `self.file` is open and `buf` is valid writable memory of `buf.len()` bytes.
                let n = unsafe {
                    libc::pread(
                        self.file.as_raw_fd(),
                        buf.as_mut_ptr().cast(),
                        buf.len(),
                        off,
                    )
                };
                if n >= 0 {
                    return Ok(n as usize);
                }
                let err = last_errno();
                if err == libc::EINTR {
                    continue;
                }
                return Err(raw_os_errno_to_wasi(err));
            }
        }

        pub(crate) fn pwrite(
            &self,
            buf: &[u8],
            offset: u64,
            append_active: bool,
        ) -> Result<usize, Errno> {
            let off = libc::off_t::try_from(offset).map_err(|_| Errno::Inval)?;
            let _guard = if append_active {
                Some(ClearAppendGuard::enter(self.file.as_raw_fd())?)
            } else {
                None
            };
            loop {
                // SAFETY: `self.file` is open and `buf` is valid readable memory of `buf.len()` bytes.
                let n = unsafe {
                    libc::pwrite(self.file.as_raw_fd(), buf.as_ptr().cast(), buf.len(), off)
                };
                if n >= 0 {
                    return Ok(n as usize);
                }
                let err = last_errno();
                if err == libc::EINTR {
                    continue;
                }
                return Err(raw_os_errno_to_wasi(err));
            }
        }

        pub(crate) fn seek(&mut self, from: SeekFrom) -> Result<u64, Errno> {
            self.file.seek(from).map_err(io_err_to_errno)
        }

        pub(crate) fn stream_position(&mut self) -> Result<u64, Errno> {
            self.file.stream_position().map_err(io_err_to_errno)
        }

        pub(crate) fn stat(&self) -> Result<FileStat, Errno> {
            let st = fstat_fd(self.file.as_fd())?;
            Ok(stat_to_filestat(&st))
        }

        pub(crate) fn set_len(&self, size: u64) -> Result<(), Errno> {
            self.file.set_len(size).map_err(io_err_to_errno)
        }

        pub(crate) fn allocate(&self, offset: u64, len: u64) -> Result<(), Errno> {
            let end = offset.checked_add(len).ok_or(Errno::FBig)?;
            let cur = self.stat()?.size;
            if end > cur {
                self.file.set_len(end).map_err(io_err_to_errno)?;
            }
            Ok(())
        }

        pub(crate) fn set_times(
            &self,
            atim_ns: u64,
            mtim_ns: u64,
            flags: u16,
            deterministic_now_ns: Option<u64>,
        ) -> Result<(), Errno> {
            if let Some(times) = build_timespecs(atim_ns, mtim_ns, flags, deterministic_now_ns)? {
                futimens_fd(self.file.as_fd(), &times)?;
            }
            Ok(())
        }

        pub(crate) fn set_fdflags(&self, new_flags: u16) -> Result<(), Errno> {
            #[cfg(not(target_os = "linux"))]
            if (new_flags & fdflags::RSYNC) != 0 {
                return Err(Errno::NotSup);
            }
            let raw_fd = self.file.as_raw_fd();
            // SAFETY: `raw_fd` is a valid open file descriptor.
            let cur = unsafe { libc::fcntl(raw_fd, libc::F_GETFL) };
            if cur < 0 {
                return Err(raw_os_errno_to_wasi(last_errno()));
            }
            let mut updated = cur & !(libc::O_APPEND | libc::O_NONBLOCK);
            if (new_flags & fdflags::APPEND) != 0 {
                updated |= libc::O_APPEND;
            }
            if (new_flags & fdflags::NONBLOCK) != 0 {
                updated |= libc::O_NONBLOCK;
            }
            if updated != cur {
                // SAFETY: updating `O_APPEND`/`O_NONBLOCK` on this owned file descriptor.
                if unsafe { libc::fcntl(raw_fd, libc::F_SETFL, updated) } < 0 {
                    return Err(raw_os_errno_to_wasi(last_errno()));
                }
            }
            Ok(())
        }

        pub(crate) fn sync_all(&self) -> Result<(), Errno> {
            self.file.sync_all().map_err(io_err_to_errno)
        }

        pub(crate) fn sync_data(&self) -> Result<(), Errno> {
            self.file.sync_data().map_err(io_err_to_errno)
        }
    }

    /// Queries the number of immediately readable bytes on a Unix FD via `FIONREAD` if supported.
    pub(crate) fn fionread(raw_fd: libc::c_int) -> Option<u64> {
        let mut avail: libc::c_int = 0;
        // SAFETY: `FIONREAD` writes a single `c_int` into `avail`.
        let rc = unsafe { libc::ioctl(raw_fd, libc::FIONREAD, &mut avail) };
        if rc == 0 && avail >= 0 {
            Some(avail as u64)
        } else {
            None
        }
    }

    /// Returns `true` if `raw_fd` refers to a Unix pipe/FIFO or socket where only `PIPE_BUF`
    /// bytes are guaranteed non-blocking after `poll(POLLOUT)`.
    pub(crate) fn is_pipe_or_socket(raw_fd: libc::c_int) -> bool {
        // SAFETY: `st` is zero-initialized and populated by `fstat`.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `raw_fd` is queried with `fstat`; errors simply return `false`.
        if unsafe { libc::fstat(raw_fd, &mut st) } != 0 {
            return false;
        }
        matches!(st.st_mode & libc::S_IFMT, libc::S_IFIFO | libc::S_IFSOCK)
    }

    #[cfg(test)]
    pub(crate) fn test_open_path_walk(
        dir: &OsDir,
        guest_path: &str,
        opts: OpenPathOptions,
    ) -> Result<OpenedPath, Errno> {
        open_path_walk(dir.as_fd(), guest_path, opts)
    }

    #[cfg(test)]
    pub(crate) fn test_walk_stat_path(
        dir: &OsDir,
        guest_path: &str,
        follow_symlinks: bool,
    ) -> Result<FileStat, Errno> {
        match walk_to_target(dir.as_fd(), guest_path, follow_symlinks, false)? {
            WalkOutcome::Dir(h) => Ok(stat_to_filestat(&fstat_fd(h.as_fd())?)),
            WalkOutcome::Leaf { parent, leaf } => {
                Ok(stat_to_filestat(&fstatat_nofollow(parent.as_fd(), &leaf)?))
            }
        }
    }
}

// =========================================================================
// Non-Unix minimal fallback (allows compilation/checking on non-Unix targets)
// =========================================================================

#[cfg(not(any(unix, windows)))]
mod non_unix_impl {
    use super::*;
    use std::fs::{self, File};
    use std::path::PathBuf;

    #[derive(Debug)]
    pub(crate) struct OsDir {
        _path: PathBuf,
    }

    impl OsDir {
        pub(crate) fn open_preopen(host_path: &Path) -> io::Result<Self> {
            let canon = fs::canonicalize(host_path)?;
            if !canon.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    "preopened_dir host_path is not a directory",
                ));
            }
            Ok(Self { _path: canon })
        }

        pub(crate) fn stat_self(&self) -> Result<FileStat, Errno> {
            Err(Errno::NotSup)
        }

        pub(crate) fn set_times_self(
            &self,
            _atim_ns: u64,
            _mtim_ns: u64,
            flags: u16,
            _deterministic_now_ns: Option<u64>,
        ) -> Result<(), Errno> {
            validate_fstflags(flags)?;
            Err(Errno::NotSup)
        }

        pub(crate) fn sync_all(&self) -> Result<(), Errno> {
            Ok(())
        }

        pub(crate) fn open_cursor(&self) -> Result<OsDirCursor, Errno> {
            Err(Errno::NotSup)
        }

        pub(crate) fn readdir(&self) -> Result<Vec<DirEntryInfo>, Errno> {
            Err(Errno::NotSup)
        }

        pub(crate) fn open_path(
            &self,
            guest_path: &str,
            _opts: OpenPathOptions,
        ) -> Result<OpenedPath, Errno> {
            validate_guest_path_basic(guest_path)?;
            Err(Errno::NotSup)
        }

        pub(crate) fn stat_path(
            &self,
            guest_path: &str,
            _follow_symlinks: bool,
        ) -> Result<FileStat, Errno> {
            validate_guest_path_basic(guest_path)?;
            Err(Errno::NotSup)
        }

        pub(crate) fn set_times_path(
            &self,
            guest_path: &str,
            _follow_symlinks: bool,
            _atim_ns: u64,
            _mtim_ns: u64,
            flags: u16,
            _deterministic_now_ns: Option<u64>,
        ) -> Result<(), Errno> {
            validate_guest_path_basic(guest_path)?;
            validate_fstflags(flags)?;
            Err(Errno::NotSup)
        }

        pub(crate) fn create_dir(&self, guest_path: &str) -> Result<(), Errno> {
            validate_guest_path_basic(guest_path)?;
            Err(Errno::NotSup)
        }

        pub(crate) fn remove_dir(&self, guest_path: &str) -> Result<(), Errno> {
            validate_guest_path_basic(guest_path)?;
            Err(Errno::NotSup)
        }

        pub(crate) fn unlink_file(&self, guest_path: &str) -> Result<(), Errno> {
            validate_guest_path_basic(guest_path)?;
            Err(Errno::NotSup)
        }

        pub(crate) fn rename_to(
            &self,
            old_path: &str,
            _new_dir: &OsDir,
            new_path: &str,
        ) -> Result<(), Errno> {
            validate_guest_path_basic(old_path)?;
            validate_guest_path_basic(new_path)?;
            Err(Errno::NotSup)
        }

        pub(crate) fn link_to(
            &self,
            old_path: &str,
            _follow_symlinks: bool,
            _new_dir: &OsDir,
            new_path: &str,
        ) -> Result<(), Errno> {
            validate_guest_path_basic(old_path)?;
            validate_guest_path_basic(new_path)?;
            Err(Errno::NotSup)
        }

        pub(crate) fn readlink(&self, guest_path: &str) -> Result<Vec<u8>, Errno> {
            validate_guest_path_basic(guest_path)?;
            Err(Errno::NotSup)
        }

        pub(crate) fn symlink(&self, _link_target: &str, link_path: &str) -> Result<(), Errno> {
            validate_guest_path_basic(link_path)?;
            Err(Errno::NotSup)
        }
    }

    pub(crate) struct OsDirCursor;

    impl OsDirCursor {
        pub(crate) fn read_batch(
            &mut self,
            _max_entries: usize,
            _max_bytes: usize,
        ) -> Result<(Vec<DirReadEntry>, bool), Errno> {
            Err(Errno::NotSup)
        }
    }

    #[derive(Debug)]
    pub(crate) struct OsFile {
        file: File,
    }

    impl OsFile {
        pub(crate) fn read(&mut self, buf: &mut [u8]) -> Result<usize, Errno> {
            self.file.read(buf).map_err(|_| Errno::Io)
        }

        pub(crate) fn write(&mut self, buf: &[u8]) -> Result<usize, Errno> {
            self.file.write(buf).map_err(|_| Errno::Io)
        }

        pub(crate) fn pread(&mut self, _buf: &mut [u8], _offset: u64) -> Result<usize, Errno> {
            Err(Errno::NotSup)
        }

        pub(crate) fn pwrite(
            &mut self,
            _buf: &[u8],
            _offset: u64,
            _append_active: bool,
        ) -> Result<usize, Errno> {
            Err(Errno::NotSup)
        }

        pub(crate) fn seek(&mut self, from: SeekFrom) -> Result<u64, Errno> {
            self.file.seek(from).map_err(|_| Errno::Io)
        }

        pub(crate) fn stream_position(&mut self) -> Result<u64, Errno> {
            self.file.stream_position().map_err(|_| Errno::Io)
        }

        pub(crate) fn stat(&self) -> Result<FileStat, Errno> {
            Err(Errno::NotSup)
        }

        pub(crate) fn set_len(&self, size: u64) -> Result<(), Errno> {
            self.file.set_len(size).map_err(|_| Errno::Io)
        }

        pub(crate) fn allocate(&self, _offset: u64, _len: u64) -> Result<(), Errno> {
            Err(Errno::NotSup)
        }

        pub(crate) fn set_times(
            &self,
            _atim_ns: u64,
            _mtim_ns: u64,
            flags: u16,
            _deterministic_now_ns: Option<u64>,
        ) -> Result<(), Errno> {
            validate_fstflags(flags)?;
            Err(Errno::NotSup)
        }

        pub(crate) fn set_fdflags(&self, _new_flags: u16) -> Result<(), Errno> {
            Ok(())
        }

        pub(crate) fn sync_all(&self) -> Result<(), Errno> {
            self.file.sync_all().map_err(|_| Errno::Io)
        }

        pub(crate) fn sync_data(&self) -> Result<(), Errno> {
            self.file.sync_data().map_err(|_| Errno::Io)
        }
    }
}

#[cfg(unix)]
pub(crate) use unix_impl::{OsDir, OsDirCursor, OsFile, fionread, is_pipe_or_socket};

#[cfg(windows)]
pub(crate) use crate::os_fs_windows::{OsDir, OsDirCursor, OsFile};

#[cfg(not(any(unix, windows)))]
pub(crate) use non_unix_impl::{OsDir, OsDirCursor, OsFile};

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "wtime-wasi-host-osfs-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn open_append_and_pwrite_honor_offset_on_linux_and_macos() {
        let root = temp_dir("append-pwrite");
        let dir = OsDir::open_preopen(&root).unwrap();
        let OpenedPath::File(mut f) = dir
            .open_path(
                "log.txt",
                OpenPathOptions {
                    follow_symlinks: false,
                    want_dir: false,
                    open_read: true,
                    open_write: true,
                    want_creat: true,
                    want_excl: true,
                    want_trunc: false,
                    fdflags: fdflags::APPEND,
                },
            )
            .unwrap()
        else {
            panic!("expected file");
        };

        assert_eq!(f.write(b"hello ").unwrap(), 6);
        assert_eq!(f.write(b"world!").unwrap(), 6);
        // Positional pwrite must overwrite bytes 0..5 even though O_APPEND is active!
        assert_eq!(f.pwrite(b"HELLO", 0, true).unwrap(), 5);
        // Subsequent append write must still land at EOF!
        assert_eq!(f.write(b"!!").unwrap(), 2);

        let mut buf = [0u8; 32];
        let n = f.pread(&mut buf, 0).unwrap();
        assert_eq!(&buf[..n], b"HELLO world!!!");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn component_walk_blocks_escapes_and_follows_inside_symlinks() {
        let outer = temp_dir("walk");
        let jail = outer.join("jail");
        let sub = jail.join("sub");
        fs::create_dir_all(&sub).unwrap();
        let outside = outer.join("secret.txt");
        fs::write(&outside, b"TOP_SECRET").unwrap();
        fs::write(sub.join("ok.txt"), b"INSIDE").unwrap();

        symlink(&outside, jail.join("abs_escape")).unwrap();
        symlink("../secret.txt", jail.join("rel_escape")).unwrap();
        symlink("sub/ok.txt", jail.join("inside_link")).unwrap();
        symlink(&outer, jail.join("dir_escape")).unwrap();

        let dir = OsDir::open_preopen(&jail).unwrap();
        let read_follow = OpenPathOptions {
            follow_symlinks: true,
            want_dir: false,
            open_read: true,
            open_write: false,
            want_creat: false,
            want_excl: false,
            want_trunc: false,
            fdflags: 0,
        };

        // Test BOTH primary open_path (openat2 on Linux) AND explicit walk fallback!
        for path in [
            "../secret.txt",
            "sub/../../secret.txt",
            "/etc/passwd",
            "abs_escape",
            "rel_escape",
            "dir_escape/secret.txt",
        ] {
            assert_eq!(
                dir.open_path(path, read_follow).err(),
                Some(Errno::NotCapable),
                "open_path must block {path}"
            );
            assert_eq!(
                unix_impl::test_open_path_walk(&dir, path, read_follow).err(),
                Some(Errno::NotCapable),
                "walk fallback must block {path}"
            );
        }

        // In-sandbox relative symlink succeeds under both open_path and walk fallback.
        for res in [
            dir.open_path("inside_link", read_follow),
            unix_impl::test_open_path_walk(&dir, "inside_link", read_follow),
        ] {
            let OpenedPath::File(mut f) = res.unwrap() else {
                panic!("expected file");
            };
            let mut data = Vec::new();
            let mut tmp = [0u8; 32];
            let n = f.read(&mut tmp).unwrap();
            data.extend_from_slice(&tmp[..n]);
            assert_eq!(data, b"INSIDE");
        }

        let _ = fs::remove_dir_all(&outer);
    }

    #[test]
    fn utimensat_updates_symlink_timestamps_without_following() {
        let root = temp_dir("symlink-times");
        fs::write(root.join("target.txt"), b"hello").unwrap();
        symlink("target.txt", root.join("link.txt")).unwrap();

        let dir = OsDir::open_preopen(&root).unwrap();
        let target_before = dir.stat_path("target.txt", false).unwrap();

        let new_atim = 1_700_000_123_000_000_000u64;
        let new_mtim = 1_700_000_456_000_000_000u64;
        dir.set_times_path(
            "link.txt",
            false,
            new_atim,
            new_mtim,
            fstflags::ATIM | fstflags::MTIM,
            None,
        )
        .unwrap();

        let link_after = dir.stat_path("link.txt", false).unwrap();
        let target_after = dir.stat_path("target.txt", false).unwrap();

        assert_eq!(link_after.filetype, FileType::SymbolicLink as u8);
        assert_eq!(link_after.mtim, new_mtim);
        assert_eq!(target_after.mtim, target_before.mtim);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn component_walk_survives_multithreaded_symlink_swap_stress() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        let outer = temp_dir("walk-race");
        let jail = outer.join("jail");
        let real_sub = jail.join("real_sub");
        fs::create_dir_all(&real_sub).unwrap();
        fs::write(real_sub.join("target.txt"), b"SAFE").unwrap();

        let outside_secret = outer.join("target.txt");
        fs::write(&outside_secret, b"OUTSIDE_SECRET").unwrap();
        symlink("real_sub", jail.join("link_dir")).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_w = Arc::clone(&stop);
        let jail_w = jail.clone();
        let outer_w = outer.clone();

        let swapper = std::thread::spawn(move || {
            let mut i = 0u64;
            while !stop_w.load(Ordering::Relaxed) {
                let tmp = jail_w.join(".tmp_link");
                let _ = fs::remove_file(&tmp);
                if i.is_multiple_of(2) {
                    let _ = symlink(&outer_w, &tmp);
                } else {
                    let _ = symlink("real_sub", &tmp);
                }
                let _ = fs::rename(&tmp, jail_w.join("link_dir"));
                i += 1;
            }
        });

        let dir = OsDir::open_preopen(&jail).unwrap();
        let opts = OpenPathOptions {
            follow_symlinks: true,
            want_dir: false,
            open_read: true,
            open_write: true,
            want_creat: true,
            want_excl: false,
            want_trunc: true,
            fdflags: 0,
        };
        for _ in 0..800 {
            if let Ok(OpenedPath::File(mut f)) =
                unix_impl::test_open_path_walk(&dir, "link_dir/target.txt", opts)
            {
                let mut buf = [0u8; 32];
                let n = f.pread(&mut buf, 0).unwrap_or(0);
                assert_ne!(&buf[..n], b"OUTSIDE_SECRET");
                let _ = f.write(b"SAFE");
            }
        }

        stop.store(true, Ordering::Relaxed);
        swapper.join().unwrap();
        assert_eq!(fs::read(&outside_secret).unwrap(), b"OUTSIDE_SECRET");
        let _ = fs::remove_dir_all(&outer);
    }

    #[test]
    fn trailing_dot_paths_resolve_named_directory_not_root() {
        let outer = temp_dir("trailing-dot");
        let jail = outer.join("jail");
        let outside_dir = outer.join("outside_dir");
        fs::create_dir_all(jail.join("child")).unwrap();
        fs::create_dir_all(jail.join("a/b")).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();
        fs::write(jail.join("file.txt"), b"hello").unwrap();

        symlink("child", jail.join("sym_dir")).unwrap();
        symlink("file.txt", jail.join("sym_file")).unwrap();
        symlink(&outside_dir, jail.join("sym_escape")).unwrap();
        symlink("file.txt/.", jail.join("sym_dot_file")).unwrap();
        symlink("file.txt/", jail.join("sym_slash_file")).unwrap();

        let dir = OsDir::open_preopen(&jail).unwrap();

        // Assign distinct baseline timestamps to root, child, a, and a/b so timestamp
        // comparisons are unambiguous on every filesystem.
        let root_ts = 1_700_000_100_000_000_000u64;
        let child_ts = 1_700_000_200_000_000_000u64;
        let a_ts = 1_700_000_300_000_000_000u64;
        let ab_ts = 1_700_000_400_000_000_000u64;
        let both = fstflags::ATIM | fstflags::MTIM;

        dir.set_times_self(root_ts, root_ts, both, None).unwrap();
        dir.set_times_path("child", false, child_ts, child_ts, both, None)
            .unwrap();
        dir.set_times_path("a", false, a_ts, a_ts, both, None)
            .unwrap();
        dir.set_times_path("a/b", false, ab_ts, ab_ts, both, None)
            .unwrap();

        let root_st = dir.stat_self().unwrap();
        let child_st = dir.stat_path("child", false).unwrap();
        let a_st = dir.stat_path("a", false).unwrap();
        let ab_st = dir.stat_path("a/b", false).unwrap();
        assert_ne!(root_st.ino, child_st.ino);
        assert_ne!(root_st.ino, a_st.ino);
        assert_ne!(root_st.ino, ab_st.ino);
        assert_ne!(a_st.ino, ab_st.ino);

        // 1. Root-resolving paths return root metadata cleanly.
        for root_path in [".", "./", "./.", "././.", "child/..", "child/../."] {
            for follow in [false, true] {
                let st = dir.stat_path(root_path, follow).unwrap();
                assert_eq!(st.ino, root_st.ino, "stat_path({root_path:?}, {follow})");
                assert_eq!(st.mtim, root_ts, "stat_path({root_path:?}, {follow})");
                let walk_st = unix_impl::test_walk_stat_path(&dir, root_path, follow).unwrap();
                assert_eq!(
                    walk_st.ino, root_st.ino,
                    "walk_stat({root_path:?}, {follow})"
                );
            }
        }

        // 2. Paths ending in `/.` resolve the named directory, NOT the capability root.
        for child_path in ["child/.", "child/./", "child/./.", "./child/.", "sym_dir/."] {
            for follow in [false, true] {
                let st = dir.stat_path(child_path, follow).unwrap();
                assert_eq!(st.ino, child_st.ino, "stat_path({child_path:?}, {follow})");
                assert_eq!(st.mtim, child_ts, "stat_path({child_path:?}, {follow})");
                assert_ne!(st.ino, root_st.ino);
                let walk_st = unix_impl::test_walk_stat_path(&dir, child_path, follow).unwrap();
                assert_eq!(
                    walk_st.ino, child_st.ino,
                    "walk_stat({child_path:?}, {follow})"
                );
            }
        }

        for follow in [false, true] {
            let st_ab = dir.stat_path("a/b/.", follow).unwrap();
            assert_eq!(st_ab.ino, ab_st.ino);
            assert_eq!(st_ab.mtim, ab_ts);
            assert_eq!(
                unix_impl::test_walk_stat_path(&dir, "a/b/.", follow)
                    .unwrap()
                    .ino,
                ab_st.ino
            );

            let st_a = dir.stat_path("a/b/..", follow).unwrap();
            assert_eq!(st_a.ino, a_st.ino);
            assert_eq!(st_a.mtim, a_ts);
        }

        // 3. Missing, non-directory, and escaping paths ending in `/.` or `/..` fail cleanly.
        for follow in [false, true] {
            assert_eq!(dir.stat_path("missing/.", follow).err(), Some(Errno::NoEnt));
            assert_eq!(
                dir.stat_path("missing/..", follow).err(),
                Some(Errno::NoEnt)
            );
            assert_eq!(
                unix_impl::test_walk_stat_path(&dir, "missing/.", follow).err(),
                Some(Errno::NoEnt)
            );

            assert_eq!(
                dir.stat_path("file.txt/.", follow).err(),
                Some(Errno::NotDir)
            );
            assert_eq!(
                dir.stat_path("file.txt/./", follow).err(),
                Some(Errno::NotDir)
            );
            assert_eq!(
                dir.stat_path("file.txt/..", follow).err(),
                Some(Errno::NotDir)
            );
            assert_eq!(
                dir.stat_path("sym_file/.", follow).err(),
                Some(Errno::NotDir)
            );
            assert_eq!(
                unix_impl::test_walk_stat_path(&dir, "file.txt/.", follow).err(),
                Some(Errno::NotDir)
            );
            assert_eq!(
                unix_impl::test_walk_stat_path(&dir, "sym_file/.", follow).err(),
                Some(Errno::NotDir)
            );

            for escape in ["sym_escape/.", "../.", "child/../../.", "missing/../../."] {
                assert_eq!(
                    dir.stat_path(escape, follow).err(),
                    Some(Errno::NotCapable),
                    "stat_path({escape:?}, {follow}) must fail with ENOTCAPABLE"
                );
                assert_eq!(
                    unix_impl::test_walk_stat_path(&dir, escape, follow).err(),
                    Some(Errno::NotCapable),
                    "walk_stat({escape:?}, {follow}) must fail with ENOTCAPABLE"
                );
            }
        }
        assert_eq!(
            dir.stat_path("sym_dot_file", true).err(),
            Some(Errno::NotDir)
        );
        assert_eq!(
            dir.stat_path("sym_slash_file", true).err(),
            Some(Errno::NotDir)
        );
        assert_eq!(
            unix_impl::test_walk_stat_path(&dir, "sym_dot_file", true).err(),
            Some(Errno::NotDir)
        );
        assert_eq!(
            unix_impl::test_walk_stat_path(&dir, "sym_slash_file", true).err(),
            Some(Errno::NotDir)
        );

        // 4. `set_times_path("child/.", false, ...)` updates `child`, NOT root.
        let new_child_ts = 1_700_000_555_000_000_000u64;
        dir.set_times_path("child/.", false, new_child_ts, new_child_ts, both, None)
            .unwrap();
        assert_eq!(dir.stat_path("child", false).unwrap().mtim, new_child_ts);
        assert_eq!(dir.stat_self().unwrap().mtim, root_ts);

        let new_ab_ts = 1_700_000_666_000_000_000u64;
        dir.set_times_path("a/b/.", false, new_ab_ts, new_ab_ts, both, None)
            .unwrap();
        assert_eq!(dir.stat_path("a/b", false).unwrap().mtim, new_ab_ts);
        assert_eq!(dir.stat_path("a", false).unwrap().mtim, a_ts);
        assert_eq!(dir.stat_self().unwrap().mtim, root_ts);

        for follow in [false, true] {
            assert_eq!(
                dir.set_times_path("missing/.", follow, new_child_ts, new_child_ts, both, None),
                Err(Errno::NoEnt)
            );
            assert_eq!(
                dir.set_times_path("file.txt/.", follow, new_child_ts, new_child_ts, both, None),
                Err(Errno::NotDir)
            );
            assert_eq!(
                dir.set_times_path(
                    "sym_escape/.",
                    follow,
                    new_child_ts,
                    new_child_ts,
                    both,
                    None
                ),
                Err(Errno::NotCapable)
            );
        }
        // Even with flags=0 (no timestamp update requested), missing/file `/.` must fail.
        assert_eq!(
            dir.set_times_path("missing/.", false, 0, 0, 0, None),
            Err(Errno::NoEnt)
        );
        assert_eq!(
            dir.set_times_path("file.txt/.", false, 0, 0, 0, None),
            Err(Errno::NotDir)
        );

        let new_root_ts = 1_700_000_777_000_000_000u64;
        dir.set_times_path(".", false, new_root_ts, new_root_ts, both, None)
            .unwrap();
        assert_eq!(dir.stat_self().unwrap().mtim, new_root_ts);
        assert_eq!(dir.stat_path("child", false).unwrap().mtim, new_child_ts);

        // 5. `open_path` and `open_path_walk` agree on trailing `/.` paths.
        let dir_opts = OpenPathOptions {
            follow_symlinks: false,
            want_dir: true,
            open_read: true,
            open_write: false,
            want_creat: false,
            want_excl: false,
            want_trunc: false,
            fdflags: 0,
        };
        let file_read_opts = OpenPathOptions {
            want_dir: false,
            ..dir_opts
        };
        let creat_opts = OpenPathOptions {
            want_dir: false,
            open_write: true,
            want_creat: true,
            ..dir_opts
        };
        let creat_excl_opts = OpenPathOptions {
            want_excl: true,
            ..creat_opts
        };

        for res in [
            dir.open_path("child/.", dir_opts),
            unix_impl::test_open_path_walk(&dir, "child/.", dir_opts),
        ] {
            let OpenedPath::Dir(d) = res.unwrap() else {
                panic!("expected directory for child/.");
            };
            assert_eq!(d.stat_self().unwrap().ino, child_st.ino);
        }
        for res in [
            dir.open_path(".", dir_opts),
            unix_impl::test_open_path_walk(&dir, ".", dir_opts),
        ] {
            let OpenedPath::Dir(d) = res.unwrap() else {
                panic!("expected directory for .");
            };
            assert_eq!(d.stat_self().unwrap().ino, root_st.ino);
        }
        assert_eq!(
            dir.open_path("missing/.", creat_opts).err(),
            Some(Errno::NoEnt)
        );
        assert_eq!(
            unix_impl::test_open_path_walk(&dir, "missing/.", creat_opts).err(),
            Some(Errno::NoEnt)
        );
        assert!(!jail.join("missing").exists());

        assert_eq!(
            dir.open_path("file.txt/.", file_read_opts).err(),
            Some(Errno::NotDir)
        );
        assert_eq!(
            unix_impl::test_open_path_walk(&dir, "file.txt/.", file_read_opts).err(),
            Some(Errno::NotDir)
        );
        assert_eq!(
            dir.open_path("child/.", creat_opts).err(),
            Some(Errno::IsDir)
        );
        assert_eq!(
            unix_impl::test_open_path_walk(&dir, "child/.", creat_opts).err(),
            Some(Errno::IsDir)
        );
        assert_eq!(
            dir.open_path("child/.", creat_excl_opts).err(),
            Some(Errno::Exist)
        );
        assert_eq!(
            unix_impl::test_open_path_walk(&dir, "child/.", creat_excl_opts).err(),
            Some(Errno::Exist)
        );

        // 6. Mutating and leaf-only operations reject trailing `/.` with clean POSIX/WASI errnos
        //    and validate preceding components (`ENOENT` / `ENOTDIR`) without touching targets.
        assert_eq!(dir.remove_dir("."), Err(Errno::Inval));
        assert_eq!(dir.remove_dir("./."), Err(Errno::Inval));
        assert_eq!(dir.remove_dir("child/."), Err(Errno::Inval));
        assert_eq!(dir.remove_dir("child/./"), Err(Errno::Inval));
        assert_eq!(dir.remove_dir("child/.."), Err(Errno::Busy));
        assert_eq!(dir.remove_dir("missing/."), Err(Errno::NoEnt));
        assert_eq!(dir.remove_dir("file.txt/."), Err(Errno::NotDir));

        assert_eq!(dir.unlink_file("."), Err(Errno::IsDir));
        assert_eq!(dir.unlink_file("child/."), Err(Errno::IsDir));
        assert_eq!(dir.unlink_file("missing/."), Err(Errno::NoEnt));
        assert_eq!(dir.unlink_file("file.txt/."), Err(Errno::NotDir));

        assert_eq!(dir.rename_to(".", &dir, "dest"), Err(Errno::Busy));
        assert_eq!(dir.rename_to("child/.", &dir, "dest"), Err(Errno::Busy));
        assert_eq!(dir.rename_to("file.txt", &dir, "child/."), Err(Errno::Busy));
        assert_eq!(dir.rename_to("missing/.", &dir, "dest"), Err(Errno::NoEnt));
        assert_eq!(
            dir.rename_to("file.txt", &dir, "missing/."),
            Err(Errno::NoEnt)
        );
        assert_eq!(
            dir.rename_to("file.txt/.", &dir, "dest"),
            Err(Errno::NotDir)
        );
        assert_eq!(
            dir.rename_to("file.txt", &dir, "file.txt/."),
            Err(Errno::NotDir)
        );

        assert_eq!(dir.create_dir("."), Err(Errno::Exist));
        assert_eq!(dir.create_dir("child/."), Err(Errno::Exist));
        assert_eq!(dir.create_dir("missing/."), Err(Errno::NoEnt));
        assert_eq!(dir.create_dir("file.txt/."), Err(Errno::NotDir));

        assert_eq!(dir.readlink("."), Err(Errno::Inval));
        assert_eq!(dir.readlink("child/."), Err(Errno::Inval));
        assert_eq!(dir.readlink("sym_dir/."), Err(Errno::Inval));
        assert_eq!(dir.readlink("missing/."), Err(Errno::NoEnt));
        assert_eq!(dir.readlink("file.txt/."), Err(Errno::NotDir));

        assert_eq!(dir.symlink("file.txt", "."), Err(Errno::Exist));
        assert_eq!(dir.symlink("file.txt", "child/."), Err(Errno::Exist));
        assert_eq!(dir.symlink("file.txt", "missing/."), Err(Errno::NoEnt));
        assert_eq!(dir.symlink("file.txt", "file.txt/."), Err(Errno::NotDir));

        for follow in [false, true] {
            assert_eq!(dir.link_to("child/.", follow, &dir, "hl"), Err(Errno::Perm));
            assert_eq!(
                dir.link_to("missing/.", follow, &dir, "hl"),
                Err(Errno::NoEnt)
            );
            assert_eq!(
                dir.link_to("file.txt/.", follow, &dir, "hl"),
                Err(Errno::NotDir)
            );
        }
        assert_eq!(
            dir.link_to("file.txt", false, &dir, "child/."),
            Err(Errno::Exist)
        );
        assert_eq!(
            dir.link_to("file.txt", false, &dir, "missing/."),
            Err(Errno::NoEnt)
        );
        assert_eq!(
            dir.link_to("file.txt", false, &dir, "file.txt/."),
            Err(Errno::NotDir)
        );

        assert!(jail.join("child").is_dir());
        assert!(jail.join("file.txt").is_file());
        let _ = fs::remove_dir_all(&outer);
    }

    #[test]
    fn incremental_dir_cursor_streams_bounded_batches() {
        let root = temp_dir("dir-cursor");
        let total = 55usize;
        let mut expected = Vec::with_capacity(total);
        for i in 0..total {
            let name = format!("item_{i:03}_stream.txt");
            fs::write(root.join(&name), b"v").unwrap();
            expected.push(name);
        }
        expected.sort();

        let dir = OsDir::open_preopen(&root).unwrap();
        let mut cursor = dir.open_cursor().unwrap();
        let mut collected = Vec::new();
        let mut batches = 0usize;
        loop {
            let (batch, eof) = cursor.read_batch(10, 4096).unwrap();
            assert!(batch.len() <= 10, "batch exceeded max_entries cap");
            batches += 1;
            for entry in batch {
                assert_ne!(entry.name, ".");
                assert_ne!(entry.name, "..");
                assert_eq!(entry.filetype, FileType::RegularFile);
                collected.push(entry.name);
            }
            if eof {
                break;
            }
        }
        assert!(
            batches >= 6,
            "expected at least 6 bounded batches for 55 entries (cap 10), got {batches}"
        );
        collected.sort();
        assert_eq!(collected, expected);

        // Subsequent reads after EOF return empty + eof=true cleanly.
        let (tail, eof) = cursor.read_batch(10, 4096).unwrap();
        assert!(tail.is_empty());
        assert!(eof);

        let _ = fs::remove_dir_all(&root);
    }
}
