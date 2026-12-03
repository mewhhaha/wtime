//! WASI Preview 1 (`wasi_snapshot_preview1`) ABI constants, error codes, and permission flags.

use std::fmt;
use std::ops::{BitAnd, BitOr, BitOrAssign};

/// Canonical import module name for WASI Preview 1 functions.
pub const WASI_SNAPSHOT_PREVIEW1: &str = "wasi_snapshot_preview1";

/// WASI Preview 1 `errno` return codes.
#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Errno {
    /// No error occurred (`ESUCCESS`).
    Success = 0,
    /// Argument list too long (`E2BIG`).
    TooBig = 1,
    /// Permission denied (`EACCES`).
    Acces = 2,
    /// Address in use (`EADDRINUSE`).
    AddrInUse = 3,
    /// Address not available (`EADDRNOTAVAIL`).
    AddrNotAvail = 4,
    /// Address family not supported (`EAFNOSUPPORT`).
    AfNoSupport = 5,
    /// Resource unavailable, or operation would block (`EAGAIN`).
    Again = 6,
    /// Connection already in progress (`EALREADY`).
    Already = 7,
    /// Bad file descriptor (`EBADF`).
    Badf = 8,
    /// Bad message (`EBADMSG`).
    BadMsg = 9,
    /// Device or resource busy (`EBUSY`).
    Busy = 10,
    /// Operation canceled (`ECANCELED`).
    Canceled = 11,
    /// No child processes (`ECHILD`).
    Child = 12,
    /// Connection aborted (`ECONNABORTED`).
    ConnAborted = 13,
    /// Connection refused (`ECONNREFUSED`).
    ConnRefused = 14,
    /// Connection reset (`ECONNRESET`).
    ConnReset = 15,
    /// Resource deadlock would occur (`EDEADLK`).
    Deadlk = 16,
    /// Destination address required (`EDESTADDRREQ`).
    DestAddrReq = 17,
    /// Mathematics argument out of domain (`EDOM`).
    Dom = 18,
    /// Reserved (`EDQUOT`).
    Dquot = 19,
    /// File exists (`EEXIST`).
    Exist = 20,
    /// Bad address (`EFAULT`).
    Fault = 21,
    /// File too large (`EFBIG`).
    FBig = 22,
    /// Host is unreachable (`EHOSTUNREACH`).
    HostUnreach = 23,
    /// Identifier removed (`EIDRM`).
    Idrm = 24,
    /// Illegal byte sequence (`EILSEQ`).
    Ilseq = 25,
    /// Operation in progress (`EINPROGRESS`).
    InProgress = 26,
    /// Interrupted function (`EINTR`).
    Intr = 27,
    /// Invalid argument (`EINVAL`).
    Inval = 28,
    /// I/O error (`EIO`).
    Io = 29,
    /// Socket is connected (`EISCONN`).
    IsConn = 30,
    /// Is a directory (`EISDIR`).
    IsDir = 31,
    /// Too many levels of symbolic links (`ELOOP`).
    Loop = 32,
    /// File descriptor value too large (`EMFILE`).
    MFile = 33,
    /// Too many links (`EMLINK`).
    MLink = 34,
    /// Message too large (`EMSGSIZE`).
    MsgSize = 35,
    /// Reserved (`EMULTIHOP`).
    Multihop = 36,
    /// Filename too long (`ENAMETOOLONG`).
    NameTooLong = 37,
    /// Network is down (`ENETDOWN`).
    NetDown = 38,
    /// Connection aborted by network (`ENETRESET`).
    NetReset = 39,
    /// Network unreachable (`ENETUNREACH`).
    NetUnreach = 40,
    /// Too many files open in system (`ENFILE`).
    NFile = 41,
    /// No buffer space available (`ENOBUFS`).
    NoBufs = 42,
    /// No such device (`ENODEV`).
    NoDev = 43,
    /// No such file or directory (`ENOENT`).
    NoEnt = 44,
    /// Executable file format error (`ENOEXEC`).
    NoExec = 45,
    /// No locks available (`ENOLCK`).
    NoLck = 46,
    /// Reserved (`ENOLINK`).
    NoLink = 47,
    /// Not enough space (`ENOMEM`).
    NoMem = 48,
    /// No message of the desired type (`ENOMSG`).
    NoMsg = 49,
    /// Protocol not available (`ENOPROTOOPT`).
    NoProtoOpt = 50,
    /// No space left on device (`ENOSPC`).
    NoSpc = 51,
    /// Function not supported (`ENOSYS`).
    NoSys = 52,
    /// Socket is not connected (`ENOTCONN`).
    NotConn = 53,
    /// Not a directory or a symbolic link to a directory (`ENOTDIR`).
    NotDir = 54,
    /// Directory not empty (`ENOTEMPTY`).
    NotEmpty = 55,
    /// State not recoverable (`ENOTRECOVERABLE`).
    NotRecoverable = 56,
    /// Not a socket (`ENOTSOCK`).
    NotSock = 57,
    /// Not supported, or operation not supported on socket (`ENOTSUP`).
    NotSup = 58,
    /// Inappropriate I/O control operation (`ENOTTY`).
    Notty = 59,
    /// No such device or address (`ENXIO`).
    Nxio = 60,
    /// Value too large to be stored in data type (`EOVERFLOW`).
    Overflow = 61,
    /// Previous owner died (`EOWNERDEAD`).
    OwnerDead = 62,
    /// Operation not permitted (`EPERM`).
    Perm = 63,
    /// Broken pipe (`EPIPE`).
    Pipe = 64,
    /// Protocol error (`EPROTO`).
    Proto = 65,
    /// Protocol not supported (`EPROTONOSUPPORT`).
    ProtoNoSupport = 66,
    /// Protocol wrong type for socket (`EPROTOTYPE`).
    ProtoType = 67,
    /// Result too large (`ERANGE`).
    Range = 68,
    /// Read-only file system (`EROFS`).
    Rofs = 69,
    /// Invalid seek (`ESPIPE`).
    SPipe = 70,
    /// No such process (`ESRCH`).
    Srch = 71,
    /// Reserved (`ESTALE`).
    Stale = 72,
    /// Connection timed out (`ETIMEDOUT`).
    TimedOut = 73,
    /// Text file busy (`ETXTBSY`).
    TxtBsy = 74,
    /// Cross-device link (`EXDEV`).
    Xdev = 75,
    /// Extension: capabilities insufficient (`ENOTCAPABLE`).
    NotCapable = 76,
}

impl Errno {
    /// Returns the raw WASI `u16` error code.
    #[inline]
    pub const fn raw(self) -> u16 {
        self as u16
    }

    /// Returns the raw WASI error code widened to `i32` for WebAssembly return values.
    #[inline]
    pub const fn as_i32(self) -> i32 {
        self as u16 as i32
    }
}

impl fmt::Display for Errno {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?} ({})", self.raw())
    }
}

/// Directory capability permissions granted to a preopened directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct DirPerms(u8);

impl DirPerms {
    /// No directory permissions.
    pub const EMPTY: Self = Self(0);
    /// Permission to read directory entries, open files/directories, and inspect metadata.
    pub const READ: Self = Self(1 << 0);
    /// Permission to create, unlink, remove, or rename entries within the directory.
    pub const MUTATE: Self = Self(1 << 1);

    /// Returns a permission set granting both [`DirPerms::READ`] and [`DirPerms::MUTATE`].
    #[inline]
    pub const fn all() -> Self {
        Self(Self::READ.0 | Self::MUTATE.0)
    }

    /// Returns an empty permission set.
    #[inline]
    pub const fn empty() -> Self {
        Self::EMPTY
    }

    /// Returns `true` if `self` contains all permissions present in `other`.
    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

impl BitOr for DirPerms {
    type Output = Self;
    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for DirPerms {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for DirPerms {
    type Output = Self;
    #[inline]
    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

/// File capability permissions inherited by files opened inside a preopened directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct FilePerms(u8);

impl FilePerms {
    /// No file permissions.
    pub const EMPTY: Self = Self(0);
    /// Permission to read from opened files.
    pub const READ: Self = Self(1 << 0);
    /// Permission to write to, resize, sync, or modify opened files.
    pub const WRITE: Self = Self(1 << 1);

    /// Returns a permission set granting both [`FilePerms::READ`] and [`FilePerms::WRITE`].
    #[inline]
    pub const fn all() -> Self {
        Self(Self::READ.0 | Self::WRITE.0)
    }

    /// Returns an empty permission set.
    #[inline]
    pub const fn empty() -> Self {
        Self::EMPTY
    }

    /// Returns `true` if `self` contains all permissions present in `other`.
    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

impl BitOr for FilePerms {
    type Output = Self;
    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for FilePerms {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for FilePerms {
    type Output = Self;
    #[inline]
    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

/// WASI Preview 1 clock identifiers (`clockid`).
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClockId {
    /// System-wide real-time wall clock (nanoseconds since Unix epoch).
    Realtime = 0,
    /// Monotonic clock guaranteed never to decrease.
    Monotonic = 1,
    /// CPU-time clock associated with the current process.
    ProcessCpuTime = 2,
    /// CPU-time clock associated with the current thread.
    ThreadCpuTime = 3,
}

impl ClockId {
    /// Decodes a raw WASI `clockid` `u32`.
    #[inline]
    pub const fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::Realtime),
            1 => Some(Self::Monotonic),
            2 => Some(Self::ProcessCpuTime),
            3 => Some(Self::ThreadCpuTime),
            _ => None,
        }
    }
}

/// WASI Preview 1 `filetype` enum values.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileType {
    /// Unknown file type.
    Unknown = 0,
    /// Block device.
    BlockDevice = 1,
    /// Character device.
    CharacterDevice = 2,
    /// Directory.
    Directory = 3,
    /// Regular file.
    RegularFile = 4,
    /// Datagram socket.
    SocketDgram = 5,
    /// Stream socket.
    SocketStream = 6,
    /// Symbolic link.
    SymbolicLink = 7,
}

/// WASI Preview 1 `fdflags` bitmask constants.
pub mod fdflags {
    /// Append mode: data is always appended to the end of the file.
    pub const APPEND: u16 = 1 << 0;
    /// Write according to synchronized I/O data integrity completion.
    pub const DSYNC: u16 = 1 << 1;
    /// Non-blocking mode.
    pub const NONBLOCK: u16 = 1 << 2;
    /// Synchronized read I/O operations.
    pub const RSYNC: u16 = 1 << 3;
    /// Write according to synchronized I/O file integrity completion.
    pub const SYNC: u16 = 1 << 4;
    /// Bitmask of all defined `fdflags` bits.
    pub const ALL: u16 = APPEND | DSYNC | NONBLOCK | RSYNC | SYNC;
}

/// WASI Preview 1 `rights` bitmask constants.
pub mod rights {
    /// Right to invoke `fd_datasync`.
    pub const FD_DATASYNC: u64 = 1 << 0;
    /// Right to invoke `fd_read` and `sock_recv`.
    pub const FD_READ: u64 = 1 << 1;
    /// Right to invoke `fd_seek`.
    pub const FD_SEEK: u64 = 1 << 2;
    /// Right to invoke `fd_fdstat_set_flags`.
    pub const FD_FDSTAT_SET_FLAGS: u64 = 1 << 3;
    /// Right to invoke `fd_sync`.
    pub const FD_SYNC: u64 = 1 << 4;
    /// Right to invoke `fd_tell`.
    pub const FD_TELL: u64 = 1 << 5;
    /// Right to invoke `fd_write` and `sock_send`.
    pub const FD_WRITE: u64 = 1 << 6;
    /// Right to invoke `fd_advise`.
    pub const FD_ADVISE: u64 = 1 << 7;
    /// Right to invoke `fd_allocate`.
    pub const FD_ALLOCATE: u64 = 1 << 8;
    /// Right to invoke `path_create_directory`.
    pub const PATH_CREATE_DIRECTORY: u64 = 1 << 9;
    /// Right to invoke `path_open` with `O_CREAT`.
    pub const PATH_CREATE_FILE: u64 = 1 << 10;
    /// Right to invoke `path_link` as source directory.
    pub const PATH_LINK_SOURCE: u64 = 1 << 11;
    /// Right to invoke `path_link` as target directory.
    pub const PATH_LINK_TARGET: u64 = 1 << 12;
    /// Right to invoke `path_open`.
    pub const PATH_OPEN: u64 = 1 << 13;
    /// Right to invoke `fd_readdir`.
    pub const FD_READDIR: u64 = 1 << 14;
    /// Right to invoke `path_readlink`.
    pub const PATH_READLINK: u64 = 1 << 15;
    /// Right to invoke `path_rename` as source directory.
    pub const PATH_RENAME_SOURCE: u64 = 1 << 16;
    /// Right to invoke `path_rename` as target directory.
    pub const PATH_RENAME_TARGET: u64 = 1 << 17;
    /// Right to invoke `path_filestat_get`.
    pub const PATH_FILESTAT_GET: u64 = 1 << 18;
    /// Right to invoke `path_open` with `O_TRUNC`.
    pub const PATH_FILESTAT_SET_SIZE: u64 = 1 << 19;
    /// Right to invoke `path_filestat_set_times`.
    pub const PATH_FILESTAT_SET_TIMES: u64 = 1 << 20;
    /// Right to invoke `fd_filestat_get`.
    pub const FD_FILESTAT_GET: u64 = 1 << 21;
    /// Right to invoke `fd_filestat_set_size`.
    pub const FD_FILESTAT_SET_SIZE: u64 = 1 << 22;
    /// Right to invoke `fd_filestat_set_times`.
    pub const FD_FILESTAT_SET_TIMES: u64 = 1 << 23;
    /// Right to invoke `path_symlink`.
    pub const PATH_SYMLINK: u64 = 1 << 24;
    /// Right to invoke `path_remove_directory`.
    pub const PATH_REMOVE_DIRECTORY: u64 = 1 << 25;
    /// Right to invoke `path_unlink_file`.
    pub const PATH_UNLINK_FILE: u64 = 1 << 26;
    /// Right to subscribe to `FD_READ` / `FD_WRITE` in `poll_oneoff`.
    pub const POLL_FD_READWRITE: u64 = 1 << 27;
    /// Right to invoke `sock_shutdown`.
    pub const SOCK_SHUTDOWN: u64 = 1 << 28;
    /// Right to invoke `sock_accept`.
    pub const SOCK_ACCEPT: u64 = 1 << 29;

    /// Base rights for a directory configured with `dir_perms`.
    pub const fn dir_base_rights(dir_perms: super::DirPerms) -> u64 {
        let mut r = 0u64;
        if dir_perms.contains(super::DirPerms::READ) {
            r |= PATH_OPEN | FD_READDIR | PATH_FILESTAT_GET | FD_FILESTAT_GET | PATH_READLINK;
        }
        if dir_perms.contains(super::DirPerms::MUTATE) {
            r |= PATH_OPEN
                | PATH_CREATE_DIRECTORY
                | PATH_CREATE_FILE
                | PATH_REMOVE_DIRECTORY
                | PATH_UNLINK_FILE
                | PATH_RENAME_SOURCE
                | PATH_RENAME_TARGET
                | PATH_LINK_SOURCE
                | PATH_LINK_TARGET
                | PATH_SYMLINK
                | PATH_FILESTAT_SET_SIZE
                | PATH_FILESTAT_SET_TIMES
                | FD_FILESTAT_SET_TIMES
                | FD_SYNC
                | FD_DATASYNC;
        }
        r
    }

    /// Base rights for a file opened under `file_perms`.
    pub const fn file_base_rights(file_perms: super::FilePerms) -> u64 {
        let mut r = 0u64;
        if file_perms.contains(super::FilePerms::READ) {
            r |= FD_READ | FD_SEEK | FD_TELL | FD_ADVISE | FD_FILESTAT_GET | POLL_FD_READWRITE;
        }
        if file_perms.contains(super::FilePerms::WRITE) {
            r |= FD_WRITE
                | FD_SEEK
                | FD_TELL
                | FD_SYNC
                | FD_DATASYNC
                | FD_ALLOCATE
                | FD_FILESTAT_GET
                | FD_FILESTAT_SET_SIZE
                | FD_FILESTAT_SET_TIMES
                | FD_FDSTAT_SET_FLAGS
                | POLL_FD_READWRITE;
        }
        r
    }

    /// Inheriting rights for a directory with `dir_perms` and `file_perms`.
    pub const fn dir_inheriting_rights(
        dir_perms: super::DirPerms,
        file_perms: super::FilePerms,
    ) -> u64 {
        dir_base_rights(dir_perms) | file_base_rights(file_perms)
    }

    /// Rights granted to standard input (FD 0).
    pub const STDIN_RIGHTS: u64 = FD_READ | FD_FILESTAT_GET | POLL_FD_READWRITE;
    /// Rights granted to standard output and standard error (FD 1 and FD 2).
    pub const STDOUT_RIGHTS: u64 = FD_WRITE | FD_FILESTAT_GET | POLL_FD_READWRITE;
}

/// WASI Preview 1 `lookupflags` bitmask constants.
pub mod lookupflags {
    /// Follow symbolic links during path resolution.
    pub const SYMLINK_FOLLOW: u32 = 1 << 0;
}

/// WASI Preview 1 `oflags` bitmask constants for `path_open`.
pub mod oflags {
    /// Create file if it does not exist.
    pub const CREAT: u16 = 1 << 0;
    /// Fail if not a directory.
    pub const DIRECTORY: u16 = 1 << 1;
    /// Fail if file already exists (used with `CREAT`).
    pub const EXCL: u16 = 1 << 2;
    /// Truncate file to size 0.
    pub const TRUNC: u16 = 1 << 3;
}

/// WASI Preview 1 `whence` values for `fd_seek`.
pub mod whence {
    /// Seek relative to start-of-file.
    pub const SET: u8 = 0;
    /// Seek relative to current position.
    pub const CUR: u8 = 1;
    /// Seek relative to end-of-file.
    pub const END: u8 = 2;
}

/// WASI Preview 1 `fstflags` bitmask constants for `*_filestat_set_times`.
pub mod fstflags {
    /// Adjust last data access timestamp to supplied value.
    pub const ATIM: u16 = 1 << 0;
    /// Adjust last data access timestamp to current clock time.
    pub const ATIM_NOW: u16 = 1 << 1;
    /// Adjust last data modification timestamp to supplied value.
    pub const MTIM: u16 = 1 << 2;
    /// Adjust last data modification timestamp to current clock time.
    pub const MTIM_NOW: u16 = 1 << 3;
}

/// WASI Preview 1 `poll_oneoff` event and subscription tag constants.
pub mod poll {
    /// Subscription / event type: clock timeout.
    pub const EVENTTYPE_CLOCK: u8 = 0;
    /// Subscription / event type: file descriptor ready for reading.
    pub const EVENTTYPE_FD_READ: u8 = 1;
    /// Subscription / event type: file descriptor ready for writing.
    pub const EVENTTYPE_FD_WRITE: u8 = 2;
    /// Subclock flag: treat timeout as an absolute timestamp rather than a relative duration.
    pub const SUBCLOCKFLAGS_ABSTIME: u16 = 1 << 0;
    /// Event read/write flag: peer hung up / reached EOF.
    pub const EVENTRWFLAGS_FD_READWRITE_HANGUP: u16 = 1 << 0;
}
