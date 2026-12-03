//! Native Windows x86-64 handle-anchored confined filesystem sandbox and handle polling.
//!
//! Zero external dependencies: uses only direct `#[link(name = "kernel32")]` Win32 FFI.
//!
//! # Security Architecture
//!
//! 1. **Lexical normalization & Windows hazard rejection** (pure Rust, unit-tested on all hosts):
//!    Every guest relative path is normalized before touching Win32 APIs, rejecting:
//!    - empty paths (`ENOENT`) and NUL bytes (`EINVAL`),
//!    - leading `/` or `\`, UNC paths (`\\server\share`), extended/device prefixes (`\\?\`, `\\.\`),
//!      and drive prefixes (`C:\`, `C:foo`) (`ENOTCAPABLE`),
//!    - any `..` traversal escaping above the capability root (`ENOTCAPABLE`),
//!    - NTFS Alternate Data Streams (`:stream`, `file.txt:$DATA`) (`EINVAL`),
//!    - reserved DOS device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`..`COM9`, `LPT1`..`LPT9`,
//!      `CONIN$`, `CONOUT$`, with or without extensions or trailing spaces/dots) (`EINVAL`),
//!    - forbidden NTFS control and wildcard characters (`<`, `>`, `"`, `|`, `?`, `*`, `< 0x20`).
//! 2. **Retained directory handle & `GetFinalPathNameByHandleW` confinement**:
//!    Each preopened directory and opened subdirectory retains an open Win32 directory handle
//!    (`CreateFileW` with `FILE_FLAG_BACKUP_SEMANTICS`) and its canonical extended-length path
//!    (`GetFinalPathNameByHandleW` with `FILE_NAME_NORMALIZED | VOLUME_NAME_DOS`). Every path
//!    operation walks component by component opening with `FILE_FLAG_OPEN_REPARSE_POINT` first,
//!    verifies every traversed component and final target's `GetFinalPathNameByHandleW` stays
//!    strictly beneath the capability root's live final path on a strict `\` component boundary,
//!    and truncates only after confinement verification succeeds.

use crate::types::Errno;

/// Windows FILETIME epoch (`1601-01-01T00:00:00Z`) to Unix epoch (`1970-01-01T00:00:00Z`)
/// offset in 100-nanosecond ticks (`11_644_473_600 * 10_000_000`).
pub(crate) const WINDOWS_EPOCH_OFFSET_100NS: u64 = 116_444_736_000_000_000;

/// Lexically normalized, hazard-checked relative guest path for Windows resolution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NormalizedWindowsPath {
    /// Normal relative path components beneath the capability root (empty for `"."`).
    pub(crate) components: Vec<String>,
    /// `true` if the guest path ended with a trailing `/` or `\`.
    pub(crate) trailing_slash: bool,
    /// `true` if the final non-empty segment was `"."` (e.g. `"."`, `"child/."`).
    pub(crate) ends_with_dot: bool,
    /// `true` if the final non-empty segment was `".."` (e.g. `"child/.."`).
    pub(crate) ends_with_dotdot: bool,
}

impl NormalizedWindowsPath {
    /// Returns `true` if the path refers purely to the capability root itself (e.g. `"."`, `"./"`).
    #[inline]
    pub(crate) fn is_self_dir(&self) -> bool {
        self.components.is_empty()
    }

    /// Returns `true` if the guest path syntax requires the resolved target to be a directory.
    #[cfg(test)]
    #[inline]
    pub(crate) fn must_be_dir(&self) -> bool {
        self.components.is_empty()
            || self.trailing_slash
            || self.ends_with_dot
            || self.ends_with_dotdot
    }
}

/// Returns `true` if `component` matches a reserved Windows DOS device name (case-insensitively),
/// including forms with extensions (`CON.txt`, `nul.log`) or trailing dots/spaces (`NUL `).
pub(crate) fn is_reserved_windows_device_name(component: &str) -> bool {
    let trimmed = component.trim_end_matches([' ', '.']);
    if trimmed.is_empty() {
        return false;
    }
    let stem = trimmed.split('.').next().unwrap_or("");
    if stem.is_empty() || stem.len() > 7 {
        return false;
    }
    let mut upper = [0u8; 7];
    for (i, b) in stem.bytes().enumerate() {
        upper[i] = b.to_ascii_uppercase();
    }
    let upper_slice = &upper[..stem.len()];
    matches!(
        upper_slice,
        b"CON"
            | b"PRN"
            | b"AUX"
            | b"NUL"
            | b"COM1"
            | b"COM2"
            | b"COM3"
            | b"COM4"
            | b"COM5"
            | b"COM6"
            | b"COM7"
            | b"COM8"
            | b"COM9"
            | b"LPT1"
            | b"LPT2"
            | b"LPT3"
            | b"LPT4"
            | b"LPT5"
            | b"LPT6"
            | b"LPT7"
            | b"LPT8"
            | b"LPT9"
            | b"CONIN$"
            | b"CONOUT$"
    ) || matches!(
        trimmed,
        "COM\u{00B9}"
            | "COM\u{00B2}"
            | "COM\u{00B3}"
            | "LPT\u{00B9}"
            | "LPT\u{00B2}"
            | "LPT\u{00B3}"
            | "com\u{00B9}"
            | "com\u{00B2}"
            | "com\u{00B3}"
            | "lpt\u{00B9}"
            | "lpt\u{00B2}"
            | "lpt\u{00B3}"
    )
}

/// Validates a single non-`.` / non-`..` path component against Windows filesystem hazards.
pub(crate) fn validate_windows_component(component: &str) -> Result<(), Errno> {
    if component.is_empty() {
        return Err(Errno::Inval);
    }
    for ch in component.chars() {
        let code = ch as u32;
        // Reject NUL, ASCII control characters, NTFS ADS separator `:`, and forbidden chars.
        if code < 0x20 || matches!(ch, ':' | '<' | '>' | '"' | '|' | '?' | '*' | '/' | '\\') {
            return Err(Errno::Inval);
        }
    }
    if is_reserved_windows_device_name(component) {
        return Err(Errno::Inval);
    }
    Ok(())
}

/// Lexically normalizes and validates a WASI relative guest path for Windows sandboxing.
///
/// Rejects:
/// - empty paths (`Errno::NoEnt`),
/// - NUL bytes (`Errno::Inval`),
/// - absolute / rooted / UNC / device prefixes (`/`, `\`, `\\server\share`, `\\?\`, `\\.\`) and
///   drive prefixes (`C:\`, `C:foo`) (`Errno::NotCapable`),
/// - `..` components escaping above the capability root (`Errno::NotCapable`),
/// - alternate data streams (`:stream`), reserved DOS device names (`CON`, `NUL`, `COM1`, ...),
///   and forbidden NTFS characters (`Errno::Inval`).
pub(crate) fn normalize_windows_guest_path(
    guest_path: &str,
) -> Result<NormalizedWindowsPath, Errno> {
    if guest_path.is_empty() {
        return Err(Errno::NoEnt);
    }
    let bytes = guest_path.as_bytes();
    if bytes.contains(&0) {
        return Err(Errno::Inval);
    }
    // Reject rooted POSIX/Windows paths, UNC (`\\server\share`), extended (`\\?\`), device (`\\.\`).
    if bytes[0] == b'/' || bytes[0] == b'\\' {
        return Err(Errno::NotCapable);
    }
    // Reject drive-qualified paths (`C:\...`, `C:/...`, `C:relative`, `c:`).
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(Errno::NotCapable);
    }

    let trailing_slash = guest_path.ends_with('/') || guest_path.ends_with('\\');
    let mut components: Vec<String> = Vec::new();
    let mut ends_with_dot = false;
    let mut ends_with_dotdot = false;

    for seg in guest_path.split(['/', '\\']) {
        if seg.is_empty() {
            continue;
        }
        if seg == "." {
            ends_with_dot = true;
            ends_with_dotdot = false;
            continue;
        }
        if seg == ".." {
            if components.pop().is_none() {
                return Err(Errno::NotCapable);
            }
            ends_with_dot = false;
            ends_with_dotdot = true;
            continue;
        }
        validate_windows_component(seg)?;
        components.push(seg.to_owned());
        ends_with_dot = false;
        ends_with_dotdot = false;
    }

    Ok(NormalizedWindowsPath {
        components,
        trailing_slash,
        ends_with_dot,
        ends_with_dotdot,
    })
}

/// Validates a relative symlink target passed to `path_symlink` on Windows and converts `/` to `\`.
pub(crate) fn validate_windows_symlink_target(link_target: &str) -> Result<String, Errno> {
    if link_target.is_empty() {
        return Err(Errno::NotCapable);
    }
    let bytes = link_target.as_bytes();
    if bytes.contains(&0) {
        return Err(Errno::Inval);
    }
    if bytes[0] == b'/' || bytes[0] == b'\\' {
        return Err(Errno::NotCapable);
    }
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(Errno::NotCapable);
    }
    for seg in link_target.split(['/', '\\']) {
        if seg.is_empty() || seg == "." || seg == ".." {
            continue;
        }
        validate_windows_component(seg)?;
    }
    Ok(link_target.replace('/', "\\"))
}

/// Checks whether a canonical `GetFinalPathNameByHandleW` UTF-16 path `candidate` lies strictly
/// within (or equal to) the capability `root` canonical path on a strict `\` component boundary.
///
/// Uses ASCII case-insensitive comparison matching NTFS drive/prefix canonicalization while
/// preventing sibling-prefix attacks (e.g., `\\?\C:\jail2` is rejected under `\\?\C:\jail`).
pub(crate) fn is_path_within_root_u16(root: &[u16], candidate: &[u16]) -> bool {
    const BS: u16 = b'\\' as u16;
    const COLON: u16 = b':' as u16;

    // Trim a single trailing backslash unless it is a drive root like `\\?\C:\`.
    fn trim_trailing_bs(p: &[u16]) -> &[u16] {
        if p.len() > 1 && *p.last().unwrap() == BS && !(p.len() == 7 && p[5] == COLON && p[6] == BS)
        {
            &p[..p.len() - 1]
        } else {
            p
        }
    }

    let root = trim_trailing_bs(root);
    let candidate = trim_trailing_bs(candidate);

    if root.is_empty() || candidate.len() < root.len() {
        return false;
    }

    for (&r, &c) in root.iter().zip(candidate.iter()) {
        let rl = if r < 128 {
            (r as u8).to_ascii_lowercase() as u16
        } else {
            r
        };
        let cl = if c < 128 {
            (c as u8).to_ascii_lowercase() as u16
        } else {
            c
        };
        if rl != cl {
            return false;
        }
    }

    if candidate.len() == root.len() {
        return true;
    }
    // If `root` itself ends with `\` (e.g. `\\?\C:\`), any deeper path starting with `root` is inside.
    if *root.last().unwrap() == BS {
        return true;
    }
    candidate[root.len()] == BS
}

/// Converts a Windows `FILETIME` `(low, high)` pair to nanoseconds since the Unix epoch.
#[inline]
pub(crate) const fn filetime_to_unix_ns(low: u32, high: u32) -> u64 {
    let ticks = ((high as u64) << 32) | (low as u64);
    ticks
        .saturating_sub(WINDOWS_EPOCH_OFFSET_100NS)
        .saturating_mul(100)
}

/// Converts nanoseconds since the Unix epoch to a Windows `FILETIME` `(low, high)` pair.
#[inline]
pub(crate) const fn unix_ns_to_filetime(unix_ns: u64) -> (u32, u32) {
    let ticks = (unix_ns / 100).saturating_add(WINDOWS_EPOCH_OFFSET_100NS);
    (ticks as u32, (ticks >> 32) as u32)
}

#[cfg(windows)]
pub(crate) use imp::*;

#[cfg(windows)]
mod imp {
    use super::*;

    use std::ffi::c_void;
    use std::io::{self, SeekFrom};
    use std::mem::{MaybeUninit, offset_of, size_of};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::Path;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use crate::os_fs::{
        DirEntryInfo, DirReadEntry, FileStat, OpenPathOptions, OpenedPath, validate_fstflags,
    };
    use crate::types::{FileType, fdflags, fstflags, poll};

    const INVALID_HANDLE_VALUE: *mut c_void = (-1isize) as *mut c_void;

    // Desired access masks
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_LIST_DIRECTORY: u32 = 0x0000_0001;
    const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
    const FILE_WRITE_ATTRIBUTES: u32 = 0x0000_0100;
    const SYNCHRONIZE: u32 = 0x0010_0000;

    // Share mode
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

    // Creation dispositions
    const CREATE_NEW: u32 = 1;
    const OPEN_EXISTING: u32 = 3;
    const OPEN_ALWAYS: u32 = 4;

    // Attributes and flags
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;

    // GetFinalPathNameByHandleW flags
    const FILE_NAME_NORMALIZED: u32 = 0x0;
    const VOLUME_NAME_DOS: u32 = 0x0;

    // SetFilePointerEx move methods
    const FILE_BEGIN: u32 = 0;
    const FILE_CURRENT: u32 = 1;
    const FILE_END: u32 = 2;

    // SetFileInformationByHandle class
    const FILE_END_OF_FILE_INFO: i32 = 6;

    // MoveFileExW flags
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x0000_0001;

    // CreateSymbolicLinkW flags
    const SYMBOLIC_LINK_FLAG_DIRECTORY: u32 = 0x0000_0001;
    const SYMBOLIC_LINK_FLAG_ALLOW_UNPRIVILEGED_CREATE: u32 = 0x0000_0002;

    // Reparse point constants
    const FSCTL_GET_REPARSE_POINT: u32 = 0x0009_00A8;
    const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
    const SYMLINK_FLAG_RELATIVE: u32 = 0x0000_0001;
    const MAXIMUM_REPARSE_DATA_BUFFER_SIZE: usize = 16 * 1024;

    // Standard handle & GetFileType constants
    const STD_INPUT_HANDLE: u32 = (-10i32) as u32;
    const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
    const STD_ERROR_HANDLE: u32 = (-12i32) as u32;
    const FILE_TYPE_DISK: u32 = 0x0001;
    const FILE_TYPE_CHAR: u32 = 0x0002;
    const FILE_TYPE_PIPE: u32 = 0x0003;
    const WAIT_OBJECT_0: u32 = 0x0000_0000;
    const WAIT_TIMEOUT: u32 = 0x0000_0102;
    const WAIT_FAILED: u32 = 0xFFFF_FFFF;

    // Common Win32 error codes
    const ERROR_SUCCESS: u32 = 0;
    const ERROR_INVALID_FUNCTION: u32 = 1;
    const ERROR_FILE_NOT_FOUND: u32 = 2;
    const ERROR_PATH_NOT_FOUND: u32 = 3;
    const ERROR_TOO_MANY_OPEN_FILES: u32 = 4;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const ERROR_INVALID_HANDLE: u32 = 6;
    const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
    const ERROR_OUTOFMEMORY: u32 = 14;
    const ERROR_NOT_SAME_DEVICE: u32 = 17;
    const ERROR_NO_MORE_FILES: u32 = 18;
    const ERROR_WRITE_PROTECT: u32 = 19;
    const ERROR_SHARING_VIOLATION: u32 = 32;
    const ERROR_LOCK_VIOLATION: u32 = 33;
    const ERROR_HANDLE_EOF: u32 = 38;
    const ERROR_HANDLE_DISK_FULL: u32 = 39;
    const ERROR_NOT_SUPPORTED: u32 = 50;
    const ERROR_FILE_EXISTS: u32 = 80;
    const ERROR_INVALID_PARAMETER: u32 = 87;
    const ERROR_BROKEN_PIPE: u32 = 109;
    const ERROR_DISK_FULL: u32 = 112;
    const ERROR_INVALID_NAME: u32 = 123;
    const ERROR_DIR_NOT_EMPTY: u32 = 145;
    const ERROR_ALREADY_EXISTS: u32 = 183;
    const ERROR_FILENAME_EXCED_RANGE: u32 = 206;
    const ERROR_PIPE_NOT_CONNECTED: u32 = 233;
    const ERROR_DIRECTORY: u32 = 267;
    const ERROR_OPERATION_ABORTED: u32 = 995;
    const ERROR_PRIVILEGE_NOT_HELD: u32 = 1314;
    const ERROR_CANT_RESOLVE_FILENAME: u32 = 1921;
    const ERROR_NOT_A_REPARSE_POINT: u32 = 4390;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct FileTime {
        dw_low_date_time: u32,
        dw_high_date_time: u32,
    }

    const _: () = {
        assert!(size_of::<FileTime>() == 8);
    };

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct ByHandleFileInformation {
        dw_file_attributes: u32,
        ft_creation_time: FileTime,
        ft_last_access_time: FileTime,
        ft_last_write_time: FileTime,
        dw_volume_serial_number: u32,
        n_file_size_high: u32,
        n_file_size_low: u32,
        n_number_of_links: u32,
        n_file_index_high: u32,
        n_file_index_low: u32,
    }

    const _: () = {
        assert!(size_of::<ByHandleFileInformation>() == 52);
        assert!(offset_of!(ByHandleFileInformation, dw_volume_serial_number) == 28);
        assert!(offset_of!(ByHandleFileInformation, n_file_index_low) == 48);
    };

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: *mut c_void,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(size_of::<Overlapped>() == 32);
        assert!(offset_of!(Overlapped, offset) == 16);
        assert!(offset_of!(Overlapped, offset_high) == 20);
        assert!(offset_of!(Overlapped, h_event) == 24);
    };

    #[repr(C)]
    struct Win32FindDataW {
        dw_file_attributes: u32,
        ft_creation_time: FileTime,
        ft_last_access_time: FileTime,
        ft_last_write_time: FileTime,
        n_file_size_high: u32,
        n_file_size_low: u32,
        dw_reserved0: u32,
        dw_reserved1: u32,
        c_file_name: [u16; 260],
        c_alternate_file_name: [u16; 14],
    }

    const _: () = {
        assert!(size_of::<Win32FindDataW>() == 592);
        assert!(offset_of!(Win32FindDataW, dw_reserved0) == 36);
        assert!(offset_of!(Win32FindDataW, c_file_name) == 44);
    };

    #[repr(C)]
    struct FileEndOfFileInfo {
        end_of_file: i64,
    }

    const _: () = {
        assert!(size_of::<FileEndOfFileInfo>() == 8);
    };

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLastError() -> u32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *mut c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut c_void,
        ) -> *mut c_void;
        fn GetFinalPathNameByHandleW(
            h_file: *mut c_void,
            lpsz_file_path: *mut u16,
            cch_file_path: u32,
            dw_flags: u32,
        ) -> u32;
        fn GetFileInformationByHandle(
            h_file: *mut c_void,
            lp_file_information: *mut ByHandleFileInformation,
        ) -> i32;
        fn ReadFile(
            h_file: *mut c_void,
            lp_buffer: *mut c_void,
            n_number_of_bytes_to_read: u32,
            lp_number_of_bytes_read: *mut u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
        fn WriteFile(
            h_file: *mut c_void,
            lp_buffer: *const c_void,
            n_number_of_bytes_to_write: u32,
            lp_number_of_bytes_written: *mut u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
        fn SetFilePointerEx(
            h_file: *mut c_void,
            li_distance_to_move: i64,
            lp_new_file_pointer: *mut i64,
            dw_move_method: u32,
        ) -> i32;
        fn GetFileSizeEx(h_file: *mut c_void, lp_file_size: *mut i64) -> i32;
        fn SetFileInformationByHandle(
            h_file: *mut c_void,
            file_information_class: i32,
            lp_file_information: *mut c_void,
            dw_buffer_size: u32,
        ) -> i32;
        fn SetFileTime(
            h_file: *mut c_void,
            lp_creation_time: *const FileTime,
            lp_last_access_time: *const FileTime,
            lp_last_write_time: *const FileTime,
        ) -> i32;
        fn GetSystemTimeAsFileTime(lp_system_time_as_file_time: *mut FileTime);
        fn FlushFileBuffers(h_file: *mut c_void) -> i32;
        fn CreateDirectoryW(lp_path_name: *const u16, lp_security_attributes: *mut c_void) -> i32;
        fn RemoveDirectoryW(lp_path_name: *const u16) -> i32;
        fn DeleteFileW(lp_file_name: *const u16) -> i32;
        fn MoveFileExW(
            lp_existing_file_name: *const u16,
            lp_new_file_name: *const u16,
            dw_flags: u32,
        ) -> i32;
        fn CreateHardLinkW(
            lp_file_name: *const u16,
            lp_existing_file_name: *const u16,
            lp_security_attributes: *mut c_void,
        ) -> i32;
        fn CreateSymbolicLinkW(
            lp_symlink_file_name: *const u16,
            lp_target_file_name: *const u16,
            dw_flags: u32,
        ) -> u8;
        fn DeviceIoControl(
            h_device: *mut c_void,
            dw_io_control_code: u32,
            lp_in_buffer: *mut c_void,
            n_in_buffer_size: u32,
            lp_out_buffer: *mut c_void,
            n_out_buffer_size: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
        fn FindFirstFileW(
            lp_file_name: *const u16,
            lp_find_file_data: *mut Win32FindDataW,
        ) -> *mut c_void;
        fn FindNextFileW(h_find_file: *mut c_void, lp_find_file_data: *mut Win32FindDataW) -> i32;
        fn FindClose(h_find_file: *mut c_void) -> i32;
        fn GetStdHandle(n_std_handle: u32) -> *mut c_void;
        fn GetFileType(h_file: *mut c_void) -> u32;
        fn PeekNamedPipe(
            h_named_pipe: *mut c_void,
            lp_buffer: *mut c_void,
            n_buffer_size: u32,
            lp_bytes_read: *mut u32,
            lp_total_bytes_avail: *mut u32,
            lp_bytes_left_this_message: *mut u32,
        ) -> i32;
        fn WaitForSingleObject(h_handle: *mut c_void, dw_milliseconds: u32) -> u32;
        fn Sleep(dw_milliseconds: u32);
    }

    #[inline]
    fn last_win32_err() -> u32 {
        unsafe { GetLastError() }
    }

    pub(crate) fn win32_err_to_wasi(err: u32) -> Errno {
        match err {
            ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Errno::NoEnt,
            ERROR_ACCESS_DENIED => Errno::Acces,
            ERROR_PRIVILEGE_NOT_HELD => Errno::Perm,
            ERROR_FILE_EXISTS | ERROR_ALREADY_EXISTS => Errno::Exist,
            ERROR_INVALID_HANDLE => Errno::Badf,
            ERROR_TOO_MANY_OPEN_FILES => Errno::MFile,
            ERROR_NOT_ENOUGH_MEMORY | ERROR_OUTOFMEMORY => Errno::NoMem,
            ERROR_NOT_SAME_DEVICE => Errno::Xdev,
            ERROR_WRITE_PROTECT => Errno::Rofs,
            ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION => Errno::Busy,
            ERROR_HANDLE_DISK_FULL | ERROR_DISK_FULL => Errno::NoSpc,
            ERROR_NOT_SUPPORTED | ERROR_INVALID_FUNCTION => Errno::NotSup,
            ERROR_INVALID_PARAMETER | ERROR_INVALID_NAME | ERROR_NOT_A_REPARSE_POINT => {
                Errno::Inval
            }
            ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED => Errno::Pipe,
            ERROR_DIR_NOT_EMPTY => Errno::NotEmpty,
            ERROR_FILENAME_EXCED_RANGE => Errno::NameTooLong,
            ERROR_DIRECTORY => Errno::NotDir,
            ERROR_OPERATION_ABORTED => Errno::Canceled,
            ERROR_CANT_RESOLVE_FILENAME => Errno::Loop,
            _ => Errno::Io,
        }
    }

    /// Owned Win32 `HANDLE` that closes deterministically on `Drop`.
    #[derive(Debug)]
    struct WinHandle(*mut c_void);

    // SAFETY: Win32 file/directory handles are kernel object handles safe to transfer across threads.
    unsafe impl Send for WinHandle {}
    // SAFETY: Operations on handles are serialized by `&mut Store` or kernel handle synchronization.
    unsafe impl Sync for WinHandle {}

    impl WinHandle {
        #[inline]
        fn raw(&self) -> *mut c_void {
            self.0
        }
    }

    impl Drop for WinHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
                self.0 = INVALID_HANDLE_VALUE;
            }
        }
    }

    fn encode_wide_nul(path: &Path) -> io::Result<Vec<u16>> {
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "host path contains NUL unit",
            ));
        }
        wide.push(0);
        Ok(wide)
    }

    fn join_u16_with_nul(base: &[u16], component: &str) -> Vec<u16> {
        let bs = b'\\' as u16;
        let mut out = Vec::with_capacity(base.len() + 1 + component.len() + 1);
        out.extend_from_slice(base);
        if out.last().copied() != Some(bs) {
            out.push(bs);
        }
        out.extend(component.encode_utf16());
        out.push(0);
        out
    }

    fn with_nul(path: &[u16]) -> Vec<u16> {
        let mut out = Vec::with_capacity(path.len() + 1);
        out.extend_from_slice(path);
        out.push(0);
        out
    }

    fn get_final_path_by_handle(handle: *mut c_void) -> Result<Vec<u16>, u32> {
        let mut cap: usize = 260;
        loop {
            let mut buf = vec![0u16; cap];
            let len = unsafe {
                GetFinalPathNameByHandleW(
                    handle,
                    buf.as_mut_ptr(),
                    cap as u32,
                    FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
                )
            };
            if len == 0 {
                return Err(last_win32_err());
            }
            let len_usize = len as usize;
            if len_usize < cap {
                buf.truncate(len_usize);
                return Ok(buf);
            }
            cap = len_usize + 1;
        }
    }

    fn get_file_info(handle: *mut c_void) -> Result<ByHandleFileInformation, Errno> {
        let mut info = MaybeUninit::<ByHandleFileInformation>::uninit();
        let ok = unsafe { GetFileInformationByHandle(handle, info.as_mut_ptr()) };
        if ok == 0 {
            return Err(win32_err_to_wasi(last_win32_err()));
        }
        Ok(unsafe { info.assume_init() })
    }

    /// Reads the reparse tag and (if `IO_REPARSE_TAG_SYMLINK`) relative symlink payload via
    /// `DeviceIoControl(FSCTL_GET_REPARSE_POINT)`.
    enum ReparseInfo {
        Symlink {
            relative: bool,
            target_utf8: Vec<u8>,
        },
        MountPoint,
        Other,
    }

    fn query_reparse_info(handle: *mut c_void) -> Result<ReparseInfo, Errno> {
        let mut buf = vec![0u8; MAXIMUM_REPARSE_DATA_BUFFER_SIZE];
        let mut bytes_returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_GET_REPARSE_POINT,
                ptr::null_mut(),
                0,
                buf.as_mut_ptr().cast::<c_void>(),
                buf.len() as u32,
                &mut bytes_returned,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(win32_err_to_wasi(last_win32_err()));
        }
        let n = bytes_returned as usize;
        if n < 8 {
            return Err(Errno::Inval);
        }
        let tag = u32::from_le_bytes(buf[0..4].try_into().unwrap());
        if tag == IO_REPARSE_TAG_MOUNT_POINT {
            return Ok(ReparseInfo::MountPoint);
        }
        if tag != IO_REPARSE_TAG_SYMLINK {
            return Ok(ReparseInfo::Other);
        }
        if n < 20 {
            return Err(Errno::Inval);
        }
        let sub_off = u16::from_le_bytes(buf[8..10].try_into().unwrap()) as usize;
        let sub_len = u16::from_le_bytes(buf[10..12].try_into().unwrap()) as usize;
        let print_off = u16::from_le_bytes(buf[12..14].try_into().unwrap()) as usize;
        let print_len = u16::from_le_bytes(buf[14..16].try_into().unwrap()) as usize;
        let flags = u32::from_le_bytes(buf[16..20].try_into().unwrap());
        let relative = (flags & SYMLINK_FLAG_RELATIVE) != 0;

        let (off, len) = if print_len > 0 {
            (print_off, print_len)
        } else {
            (sub_off, sub_len)
        };
        let start = 20usize.checked_add(off).ok_or(Errno::Inval)?;
        let end = start.checked_add(len).ok_or(Errno::Inval)?;
        if end > n || (len & 1) != 0 {
            return Err(Errno::Inval);
        }
        let mut units = Vec::with_capacity(len / 2);
        let (pairs, _) = buf[start..end].as_chunks::<2>();
        for &[lo, hi] in pairs {
            units.push(u16::from_le_bytes([lo, hi]));
        }
        let os = std::ffi::OsString::from_wide(&units);
        let mut target = os.to_string_lossy().replace('\\', "/");
        if let Some(stripped) = target.strip_prefix("//?/") {
            target = stripped.to_owned();
        }
        Ok(ReparseInfo::Symlink {
            relative,
            target_utf8: target.into_bytes(),
        })
    }

    fn classify_filetype(handle: *mut c_void, attrs: u32, opened_reparse: bool) -> FileType {
        if opened_reparse
            && (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
            && matches!(query_reparse_info(handle), Ok(ReparseInfo::Symlink { .. }))
        {
            return FileType::SymbolicLink;
        }
        if (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
            FileType::Directory
        } else {
            FileType::RegularFile
        }
    }

    fn info_to_filestat(
        handle: *mut c_void,
        info: &ByHandleFileInformation,
        opened_reparse: bool,
    ) -> FileStat {
        let filetype = classify_filetype(handle, info.dw_file_attributes, opened_reparse);
        let size = if filetype == FileType::Directory {
            0
        } else {
            ((info.n_file_size_high as u64) << 32) | (info.n_file_size_low as u64)
        };
        FileStat {
            dev: u64::from(info.dw_volume_serial_number),
            ino: ((info.n_file_index_high as u64) << 32) | (info.n_file_index_low as u64),
            filetype: filetype as u8,
            nlink: u64::from(info.n_number_of_links),
            size,
            atim: filetime_to_unix_ns(
                info.ft_last_access_time.dw_low_date_time,
                info.ft_last_access_time.dw_high_date_time,
            ),
            mtim: filetime_to_unix_ns(
                info.ft_last_write_time.dw_low_date_time,
                info.ft_last_write_time.dw_high_date_time,
            ),
            ctim: filetime_to_unix_ns(
                info.ft_creation_time.dw_low_date_time,
                info.ft_creation_time.dw_high_date_time,
            ),
        }
    }

    fn current_system_filetime() -> FileTime {
        let mut ft = FileTime::default();
        unsafe { GetSystemTimeAsFileTime(&mut ft) };
        ft
    }

    fn set_handle_times(
        handle: *mut c_void,
        atim_ns: u64,
        mtim_ns: u64,
        flags: u16,
        deterministic_now_ns: Option<u64>,
    ) -> Result<(), Errno> {
        validate_fstflags(flags)?;
        let to_ft = |ns: u64| {
            let (lo, hi) = unix_ns_to_filetime(ns);
            FileTime {
                dw_low_date_time: lo,
                dw_high_date_time: hi,
            }
        };
        let now_ft = || match deterministic_now_ns {
            Some(ns) => to_ft(ns),
            None => current_system_filetime(),
        };
        let atime = if (flags & fstflags::ATIM) != 0 {
            Some(to_ft(atim_ns))
        } else if (flags & fstflags::ATIM_NOW) != 0 {
            Some(now_ft())
        } else {
            None
        };
        let mtime = if (flags & fstflags::MTIM) != 0 {
            Some(to_ft(mtim_ns))
        } else if (flags & fstflags::MTIM_NOW) != 0 {
            Some(now_ft())
        } else {
            None
        };
        if atime.is_none() && mtime.is_none() {
            return Ok(());
        }
        let a_ptr = atime.as_ref().map_or(ptr::null(), |f| f as *const FileTime);
        let m_ptr = mtime.as_ref().map_or(ptr::null(), |f| f as *const FileTime);
        let ok = unsafe { SetFileTime(handle, ptr::null(), a_ptr, m_ptr) };
        if ok == 0 {
            return Err(win32_err_to_wasi(last_win32_err()));
        }
        Ok(())
    }

    fn open_handle_raw(
        path_nul: &[u16],
        access: u32,
        disposition: u32,
        flags: u32,
    ) -> Result<WinHandle, u32> {
        let h = unsafe {
            CreateFileW(
                path_nul.as_ptr(),
                access,
                SHARE_ALL,
                ptr::null_mut(),
                disposition,
                flags,
                ptr::null_mut(),
            )
        };
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            return Err(last_win32_err());
        }
        Ok(WinHandle(h))
    }

    fn verify_handle_within_root(
        root_final: &[u16],
        handle: &WinHandle,
    ) -> Result<Vec<u16>, Errno> {
        let final_path = get_final_path_by_handle(handle.raw()).map_err(win32_err_to_wasi)?;
        if !is_path_within_root_u16(root_final, &final_path) {
            return Err(Errno::NotCapable);
        }
        Ok(final_path)
    }

    /// Walks all directory components `components` strictly component-by-component beneath `root`,
    /// opening each component with `FILE_FLAG_OPEN_REPARSE_POINT` first and verifying
    /// `GetFinalPathNameByHandleW` stays strictly beneath `root_final` at every step.
    fn walk_dir_components(
        root_final: &[u16],
        components: &[String],
    ) -> Result<(Vec<u16>, Option<WinHandle>), Errno> {
        let mut cur_path = root_final.to_vec();
        let mut cur_handle: Option<WinHandle> = None;

        for comp in components {
            let next_nul = join_u16_with_nul(&cur_path, comp);
            // Open with `FILE_FLAG_OPEN_REPARSE_POINT` first so we detect junctions/symlinks.
            let h_reparse = open_handle_raw(
                &next_nul,
                FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY | SYNCHRONIZE,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            )
            .map_err(win32_err_to_wasi)?;
            let info = get_file_info(h_reparse.raw())?;

            if (info.dw_file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                // Follow intermediate symlink/junction and verify the resolved final path
                // stays strictly inside `root_final`!
                drop(h_reparse);
                let h_followed = open_handle_raw(
                    &next_nul,
                    FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY | SYNCHRONIZE,
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS,
                )
                .map_err(win32_err_to_wasi)?;
                let followed_info = get_file_info(h_followed.raw())?;
                let verified = verify_handle_within_root(root_final, &h_followed)?;
                if (followed_info.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
                    return Err(Errno::NotDir);
                }
                cur_path = verified;
                cur_handle = Some(h_followed);
            } else {
                let verified = verify_handle_within_root(root_final, &h_reparse)?;
                if (info.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
                    return Err(Errno::NotDir);
                }
                cur_path = verified;
                cur_handle = Some(h_reparse);
            }
        }

        Ok((cur_path, cur_handle))
    }

    enum WinSplitTarget {
        /// Normalized path resolved to the capability root itself.
        SelfDir,
        /// Normalized path ended with `.` or `..` (or trailing slash when resolved as dir)
        /// pointing at an existing confined directory handle.
        ResolvedDir {
            handle: WinHandle,
            final_path: Vec<u16>,
            ends_with_dot: bool,
        },
        /// Normalized path resolved to `(parent_final_path, leaf_name)` strictly inside root.
        Child {
            parent_final: Vec<u16>,
            _parent_guard: Option<WinHandle>,
            leaf: String,
            trailing_slash: bool,
        },
    }

    fn resolve_parent_and_leaf(
        root_final: &[u16],
        guest_path: &str,
    ) -> Result<WinSplitTarget, Errno> {
        let norm = normalize_windows_guest_path(guest_path)?;
        if norm.is_self_dir() {
            return Ok(WinSplitTarget::SelfDir);
        }
        if norm.ends_with_dot || norm.ends_with_dotdot {
            let (dir_path, dir_handle) = walk_dir_components(root_final, &norm.components)?;
            let handle = match dir_handle {
                Some(h) => h,
                None => {
                    let nul = with_nul(&dir_path);
                    open_handle_raw(
                        &nul,
                        FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY | SYNCHRONIZE,
                        OPEN_EXISTING,
                        FILE_FLAG_BACKUP_SEMANTICS,
                    )
                    .map_err(win32_err_to_wasi)?
                }
            };
            return Ok(WinSplitTarget::ResolvedDir {
                handle,
                final_path: dir_path,
                ends_with_dot: norm.ends_with_dot,
            });
        }
        let (leaf, parent_comps) = norm.components.split_last().unwrap();
        let (parent_final, parent_guard) = walk_dir_components(root_final, parent_comps)?;
        Ok(WinSplitTarget::Child {
            parent_final,
            _parent_guard: parent_guard,
            leaf: leaf.clone(),
            trailing_slash: norm.trailing_slash,
        })
    }

    /// Retained Win32 directory capability handle anchored to its canonical final path.
    #[derive(Debug)]
    pub(crate) struct OsDir {
        handle: WinHandle,
        final_path: Vec<u16>,
    }

    impl OsDir {
        /// Opens a host directory for a preopened WASI directory capability.
        pub(crate) fn open_preopen(host_path: &Path) -> io::Result<Self> {
            let wide = encode_wide_nul(host_path)?;
            let handle = open_handle_raw(
                &wide,
                FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY | SYNCHRONIZE,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
            )
            .map_err(|e| io::Error::from_raw_os_error(e as i32))?;
            let info = get_file_info(handle.raw()).map_err(|_| {
                io::Error::other("GetFileInformationByHandle failed on preopened_dir")
            })?;
            if (info.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    "preopened_dir host_path is not a directory",
                ));
            }
            let final_path = get_final_path_by_handle(handle.raw())
                .map_err(|e| io::Error::from_raw_os_error(e as i32))?;
            Ok(Self { handle, final_path })
        }

        fn current_root_final(&self) -> Result<Vec<u16>, Errno> {
            match get_final_path_by_handle(self.handle.raw()) {
                Ok(p) => Ok(p),
                Err(_) => Ok(self.final_path.clone()),
            }
        }

        fn reopen_self_dir(&self) -> Result<Self, Errno> {
            let root = self.current_root_final()?;
            let nul = with_nul(&root);
            let h = open_handle_raw(
                &nul,
                FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY | SYNCHRONIZE,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
            )
            .map_err(win32_err_to_wasi)?;
            let verified = verify_handle_within_root(&root, &h)?;
            Ok(Self {
                handle: h,
                final_path: verified,
            })
        }

        pub(crate) fn stat_self(&self) -> Result<FileStat, Errno> {
            let info = get_file_info(self.handle.raw())?;
            Ok(info_to_filestat(self.handle.raw(), &info, false))
        }

        pub(crate) fn set_times_self(
            &self,
            atim_ns: u64,
            mtim_ns: u64,
            flags: u16,
            deterministic_now_ns: Option<u64>,
        ) -> Result<(), Errno> {
            validate_fstflags(flags)?;
            let root = self.current_root_final()?;
            let nul = with_nul(&root);
            let h = open_handle_raw(
                &nul,
                FILE_WRITE_ATTRIBUTES | SYNCHRONIZE,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
            )
            .map_err(win32_err_to_wasi)?;
            let _ = verify_handle_within_root(&root, &h)?;
            set_handle_times(h.raw(), atim_ns, mtim_ns, flags, deterministic_now_ns)
        }

        pub(crate) fn sync_all(&self) -> Result<(), Errno> {
            // Windows `FlushFileBuffers` on directories may return `ERROR_ACCESS_DENIED` unless
            // opened with `GENERIC_WRITE`; ignore benign directory-flush rejections like Unix.
            let ok = unsafe { FlushFileBuffers(self.handle.raw()) };
            if ok == 0 {
                let err = last_win32_err();
                if !matches!(
                    err,
                    ERROR_ACCESS_DENIED | ERROR_INVALID_HANDLE | ERROR_INVALID_FUNCTION
                ) {
                    return Err(win32_err_to_wasi(err));
                }
            }
            Ok(())
        }

        /// Opens an incremental streaming cursor backed by `FindFirstFileW`/`FindNextFileW`.
        pub(crate) fn open_cursor(&self) -> Result<OsDirCursor, Errno> {
            let root = self.current_root_final()?;
            let pattern = join_u16_with_nul(&root, "*");
            let mut data = MaybeUninit::<Win32FindDataW>::uninit();
            let h = unsafe { FindFirstFileW(pattern.as_ptr(), data.as_mut_ptr()) };
            if h.is_null() || h == INVALID_HANDLE_VALUE {
                let err = last_win32_err();
                if err == ERROR_FILE_NOT_FOUND || err == ERROR_NO_MORE_FILES {
                    return Ok(OsDirCursor {
                        find_handle: INVALID_HANDLE_VALUE,
                        pending: None,
                        eof: true,
                    });
                }
                return Err(win32_err_to_wasi(err));
            }
            let first = unsafe { data.assume_init() };
            let pending = find_data_to_read_entry(&first);
            Ok(OsDirCursor {
                find_handle: h,
                pending,
                eof: false,
            })
        }

        /// Reads all directory entries via `FindFirstFileW`/`FindNextFileW` for WASI `fd_readdir`.
        pub(crate) fn readdir(&self) -> Result<Vec<DirEntryInfo>, Errno> {
            let dir_stat = self.stat_self()?;
            let root = self.current_root_final()?;
            let pattern = join_u16_with_nul(&root, "*");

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

            let mut data = MaybeUninit::<Win32FindDataW>::uninit();
            let h = unsafe { FindFirstFileW(pattern.as_ptr(), data.as_mut_ptr()) };
            if h.is_null() || h == INVALID_HANDLE_VALUE {
                let err = last_win32_err();
                if err == ERROR_FILE_NOT_FOUND || err == ERROR_NO_MORE_FILES {
                    return Ok(entries);
                }
                return Err(win32_err_to_wasi(err));
            }

            struct FindGuard(*mut c_void);
            impl Drop for FindGuard {
                fn drop(&mut self) {
                    if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                        unsafe {
                            let _ = FindClose(self.0);
                        }
                    }
                }
            }
            let _guard = FindGuard(h);

            let mut children = Vec::new();
            let mut cur = unsafe { data.assume_init() };
            loop {
                if let Some(entry) = find_data_to_read_entry(&cur) {
                    let child_nul = join_u16_with_nul(&root, &entry.name);
                    let ino = open_handle_raw(
                        &child_nul,
                        FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                        OPEN_EXISTING,
                        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                    )
                    .ok()
                    .and_then(|ch| get_file_info(ch.raw()).ok())
                    .map_or(0, |info| {
                        ((info.n_file_index_high as u64) << 32) | (info.n_file_index_low as u64)
                    });
                    children.push(DirEntryInfo {
                        name: entry.name.into_bytes(),
                        filetype: entry.filetype,
                        ino,
                    });
                }
                let mut next = MaybeUninit::<Win32FindDataW>::uninit();
                let ok = unsafe { FindNextFileW(h, next.as_mut_ptr()) };
                if ok == 0 {
                    let err = last_win32_err();
                    if err == ERROR_NO_MORE_FILES {
                        break;
                    }
                    return Err(win32_err_to_wasi(err));
                }
                cur = unsafe { next.assume_init() };
            }

            children.sort_by(|a, b| a.name.cmp(&b.name));
            entries.extend(children);
            Ok(entries)
        }

        /// Opens a file or subdirectory strictly confined beneath this directory capability.
        pub(crate) fn open_path(
            &self,
            guest_path: &str,
            opts: OpenPathOptions,
        ) -> Result<OpenedPath, Errno> {
            if (opts.fdflags & fdflags::RSYNC) != 0 {
                return Err(Errno::NotSup);
            }
            let root = self.current_root_final()?;
            match resolve_parent_and_leaf(&root, guest_path)? {
                WinSplitTarget::SelfDir => {
                    if opts.want_creat && opts.want_excl {
                        return Err(Errno::Exist);
                    }
                    if !opts.want_dir && (opts.want_creat || opts.want_trunc || opts.open_write) {
                        return Err(Errno::IsDir);
                    }
                    Ok(OpenedPath::Dir(self.reopen_self_dir()?))
                }
                WinSplitTarget::ResolvedDir {
                    handle, final_path, ..
                } => {
                    if opts.want_creat && opts.want_excl {
                        return Err(Errno::Exist);
                    }
                    if !opts.want_dir && (opts.want_creat || opts.want_trunc || opts.open_write) {
                        return Err(Errno::IsDir);
                    }
                    Ok(OpenedPath::Dir(OsDir { handle, final_path }))
                }
                WinSplitTarget::Child {
                    parent_final,
                    leaf,
                    trailing_slash,
                    ..
                } => {
                    let target_nul = join_u16_with_nul(&parent_final, &leaf);

                    // Inspect existing entry with `FILE_FLAG_OPEN_REPARSE_POINT` first so we:
                    // 1. Refuse symlinks when `!opts.follow_symlinks` (`Errno::Loop`),
                    // 2. Refuse creating through a dangling symlink pointing outside `root`!
                    if let Ok(probe) = open_handle_raw(
                        &target_nul,
                        FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                        OPEN_EXISTING,
                        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                    ) {
                        let probe_info = get_file_info(probe.raw())?;
                        if (probe_info.dw_file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                            if !opts.follow_symlinks {
                                return Err(Errno::Loop);
                            }
                            if opts.want_creat && opts.want_excl {
                                return Err(Errno::Exist);
                            }
                            if let Ok(ReparseInfo::Symlink {
                                relative,
                                target_utf8,
                            }) = query_reparse_info(probe.raw())
                            {
                                if !relative {
                                    return Err(Errno::NotCapable);
                                }
                                let rel_str = String::from_utf8_lossy(&target_utf8);
                                // Verify symlink target itself doesn't lexically escape past root.
                                // Compute relative depth of `parent_final` inside `root` first.
                                if symlink_escapes_parent(&root, &parent_final, &rel_str) {
                                    return Err(Errno::NotCapable);
                                }
                            }
                        }
                    }

                    // Opening a directory explicitly (or via trailing slash).
                    if opts.want_dir || trailing_slash {
                        if opts.want_creat && opts.want_excl {
                            return Err(Errno::Exist);
                        }
                        let mut flags = FILE_FLAG_BACKUP_SEMANTICS;
                        if !opts.follow_symlinks {
                            flags |= FILE_FLAG_OPEN_REPARSE_POINT;
                        }
                        let h = open_handle_raw(
                            &target_nul,
                            FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY | SYNCHRONIZE,
                            OPEN_EXISTING,
                            flags,
                        )
                        .map_err(win32_err_to_wasi)?;
                        let info = get_file_info(h.raw())?;
                        if !opts.follow_symlinks
                            && (info.dw_file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0
                        {
                            return Err(Errno::Loop);
                        }
                        let verified = verify_handle_within_root(&root, &h)?;
                        if (info.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
                            return Err(Errno::NotDir);
                        }
                        if !opts.want_dir && (opts.want_creat || opts.want_trunc || opts.open_write)
                        {
                            return Err(Errno::IsDir);
                        }
                        return Ok(OpenedPath::Dir(OsDir {
                            handle: h,
                            final_path: verified,
                        }));
                    }

                    // Regular file open (or directory open when caller did not require `O_DIRECTORY`).
                    let mut access: u32 = FILE_READ_ATTRIBUTES | SYNCHRONIZE;
                    if opts.open_read {
                        access |= GENERIC_READ;
                    }
                    if opts.open_write {
                        access |= GENERIC_WRITE;
                    }
                    if !opts.open_read && !opts.open_write {
                        access |= GENERIC_READ;
                    }

                    // Never pass TRUNCATE_EXISTING/CREATE_ALWAYS before confinement verification!
                    let disposition = if opts.want_creat && opts.want_excl {
                        CREATE_NEW
                    } else if opts.want_creat {
                        OPEN_ALWAYS
                    } else {
                        OPEN_EXISTING
                    };

                    let mut flags = FILE_ATTRIBUTE_NORMAL | FILE_FLAG_BACKUP_SEMANTICS;
                    if !opts.follow_symlinks {
                        flags |= FILE_FLAG_OPEN_REPARSE_POINT;
                    }
                    if (opts.fdflags & (fdflags::SYNC | fdflags::DSYNC)) != 0 {
                        flags |= FILE_FLAG_WRITE_THROUGH;
                    }

                    let handle = match open_handle_raw(&target_nul, access, disposition, flags) {
                        Ok(h) => h,
                        Err(ERROR_ACCESS_DENIED) if !opts.open_write => {
                            // Opening an existing directory with `GENERIC_READ` fails with
                            // `ERROR_ACCESS_DENIED` on Windows; retry with directory read access.
                            let h = open_handle_raw(
                                &target_nul,
                                FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY | SYNCHRONIZE,
                                OPEN_EXISTING,
                                flags,
                            )
                            .map_err(win32_err_to_wasi)?;
                            let info = get_file_info(h.raw())?;
                            if (info.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                                let verified = verify_handle_within_root(&root, &h)?;
                                return Ok(OpenedPath::Dir(OsDir {
                                    handle: h,
                                    final_path: verified,
                                }));
                            }
                            return Err(Errno::Acces);
                        }
                        Err(ERROR_ACCESS_DENIED) if opts.open_write => {
                            // Writing/opening a directory with `GENERIC_WRITE` returns ACCESS_DENIED
                            // on Windows; classify directories cleanly as `Errno::IsDir`.
                            if let Ok(probe) = open_handle_raw(
                                &target_nul,
                                FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                                OPEN_EXISTING,
                                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                            ) && let Ok(info) = get_file_info(probe.raw())
                                && (info.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0
                            {
                                return Err(Errno::IsDir);
                            }
                            return Err(Errno::Acces);
                        }
                        Err(e) => return Err(win32_err_to_wasi(e)),
                    };

                    let info = get_file_info(handle.raw())?;
                    if !opts.follow_symlinks
                        && (info.dw_file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0
                    {
                        return Err(Errno::Loop);
                    }
                    let verified = verify_handle_within_root(&root, &handle)?;

                    if (info.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                        if opts.want_trunc || opts.open_write {
                            return Err(Errno::IsDir);
                        }
                        return Ok(OpenedPath::Dir(OsDir {
                            handle,
                            final_path: verified,
                        }));
                    }

                    let file = OsFile {
                        handle,
                        append: AtomicBool::new((opts.fdflags & fdflags::APPEND) != 0),
                    };
                    if opts.want_trunc {
                        file.set_len(0)?;
                    }
                    Ok(OpenedPath::File(file))
                }
            }
        }

        pub(crate) fn stat_path(
            &self,
            guest_path: &str,
            follow_symlinks: bool,
        ) -> Result<FileStat, Errno> {
            let root = self.current_root_final()?;
            match resolve_parent_and_leaf(&root, guest_path)? {
                WinSplitTarget::SelfDir => self.stat_self(),
                WinSplitTarget::ResolvedDir { handle, .. } => {
                    let info = get_file_info(handle.raw())?;
                    Ok(info_to_filestat(handle.raw(), &info, false))
                }
                WinSplitTarget::Child {
                    parent_final,
                    leaf,
                    trailing_slash,
                    ..
                } => {
                    let target_nul = join_u16_with_nul(&parent_final, &leaf);
                    let effective_follow = follow_symlinks || trailing_slash;
                    let mut flags = FILE_FLAG_BACKUP_SEMANTICS;
                    if !effective_follow {
                        flags |= FILE_FLAG_OPEN_REPARSE_POINT;
                    }
                    let h = open_handle_raw(
                        &target_nul,
                        FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                        OPEN_EXISTING,
                        flags,
                    )
                    .map_err(win32_err_to_wasi)?;
                    let info = get_file_info(h.raw())?;
                    if trailing_slash && (info.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
                        return Err(Errno::NotDir);
                    }
                    let _ = verify_handle_within_root(&root, &h)?;
                    Ok(info_to_filestat(h.raw(), &info, !effective_follow))
                }
            }
        }

        pub(crate) fn set_times_path(
            &self,
            guest_path: &str,
            follow_symlinks: bool,
            atim_ns: u64,
            mtim_ns: u64,
            flags: u16,
            deterministic_now_ns: Option<u64>,
        ) -> Result<(), Errno> {
            validate_fstflags(flags)?;
            let root = self.current_root_final()?;
            match resolve_parent_and_leaf(&root, guest_path)? {
                WinSplitTarget::SelfDir => {
                    self.set_times_self(atim_ns, mtim_ns, flags, deterministic_now_ns)
                }
                WinSplitTarget::ResolvedDir { final_path, .. } => {
                    let nul = with_nul(&final_path);
                    let h = open_handle_raw(
                        &nul,
                        FILE_WRITE_ATTRIBUTES | SYNCHRONIZE,
                        OPEN_EXISTING,
                        FILE_FLAG_BACKUP_SEMANTICS,
                    )
                    .map_err(win32_err_to_wasi)?;
                    let _ = verify_handle_within_root(&root, &h)?;
                    set_handle_times(h.raw(), atim_ns, mtim_ns, flags, deterministic_now_ns)
                }
                WinSplitTarget::Child {
                    parent_final,
                    leaf,
                    trailing_slash,
                    ..
                } => {
                    let target_nul = join_u16_with_nul(&parent_final, &leaf);
                    let effective_follow = follow_symlinks || trailing_slash;
                    let mut open_flags = FILE_FLAG_BACKUP_SEMANTICS;
                    if !effective_follow {
                        open_flags |= FILE_FLAG_OPEN_REPARSE_POINT;
                    }
                    let h = open_handle_raw(
                        &target_nul,
                        FILE_WRITE_ATTRIBUTES | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                        OPEN_EXISTING,
                        open_flags,
                    )
                    .map_err(win32_err_to_wasi)?;
                    let info = get_file_info(h.raw())?;
                    if trailing_slash && (info.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
                        return Err(Errno::NotDir);
                    }
                    let _ = verify_handle_within_root(&root, &h)?;
                    set_handle_times(h.raw(), atim_ns, mtim_ns, flags, deterministic_now_ns)
                }
            }
        }

        pub(crate) fn create_dir(&self, guest_path: &str) -> Result<(), Errno> {
            let root = self.current_root_final()?;
            match resolve_parent_and_leaf(&root, guest_path)? {
                WinSplitTarget::SelfDir | WinSplitTarget::ResolvedDir { .. } => Err(Errno::Exist),
                WinSplitTarget::Child {
                    parent_final, leaf, ..
                } => {
                    let target_nul = join_u16_with_nul(&parent_final, &leaf);
                    let ok = unsafe { CreateDirectoryW(target_nul.as_ptr(), ptr::null_mut()) };
                    if ok == 0 {
                        return Err(win32_err_to_wasi(last_win32_err()));
                    }
                    Ok(())
                }
            }
        }

        pub(crate) fn remove_dir(&self, guest_path: &str) -> Result<(), Errno> {
            let root = self.current_root_final()?;
            match resolve_parent_and_leaf(&root, guest_path)? {
                WinSplitTarget::SelfDir
                | WinSplitTarget::ResolvedDir {
                    ends_with_dot: true,
                    ..
                } => Err(Errno::Inval),
                WinSplitTarget::ResolvedDir {
                    ends_with_dot: false,
                    ..
                } => Err(Errno::Busy),
                WinSplitTarget::Child {
                    parent_final, leaf, ..
                } => {
                    let target_nul = join_u16_with_nul(&parent_final, &leaf);
                    // Verify target is a real directory (not a symlink or file).
                    let probe = open_handle_raw(
                        &target_nul,
                        FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                        OPEN_EXISTING,
                        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                    )
                    .map_err(win32_err_to_wasi)?;
                    let info = get_file_info(probe.raw())?;
                    let _ = verify_handle_within_root(&root, &probe)?;
                    drop(probe);
                    if (info.dw_file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0
                        || (info.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) == 0
                    {
                        return Err(Errno::NotDir);
                    }
                    let ok = unsafe { RemoveDirectoryW(target_nul.as_ptr()) };
                    if ok == 0 {
                        return Err(win32_err_to_wasi(last_win32_err()));
                    }
                    Ok(())
                }
            }
        }

        pub(crate) fn unlink_file(&self, guest_path: &str) -> Result<(), Errno> {
            let root = self.current_root_final()?;
            match resolve_parent_and_leaf(&root, guest_path)? {
                WinSplitTarget::SelfDir | WinSplitTarget::ResolvedDir { .. } => Err(Errno::IsDir),
                WinSplitTarget::Child {
                    parent_final,
                    leaf,
                    trailing_slash,
                    ..
                } => {
                    let target_nul = join_u16_with_nul(&parent_final, &leaf);
                    let probe = open_handle_raw(
                        &target_nul,
                        FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                        OPEN_EXISTING,
                        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                    )
                    .map_err(win32_err_to_wasi)?;
                    let info = get_file_info(probe.raw())?;
                    let _ = verify_handle_within_root(&root, &probe)?;
                    drop(probe);

                    let is_dir = (info.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0;
                    let is_reparse = (info.dw_file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0;
                    if trailing_slash {
                        return Err(if is_dir && !is_reparse {
                            Errno::IsDir
                        } else {
                            Errno::NotDir
                        });
                    }
                    if is_dir && !is_reparse {
                        return Err(Errno::IsDir);
                    }
                    // On Windows, directory symlinks are unlinked with `RemoveDirectoryW` while
                    // regular files and file symlinks use `DeleteFileW`.
                    let ok = if is_dir && is_reparse {
                        unsafe { RemoveDirectoryW(target_nul.as_ptr()) }
                    } else {
                        unsafe { DeleteFileW(target_nul.as_ptr()) }
                    };
                    if ok == 0 {
                        return Err(win32_err_to_wasi(last_win32_err()));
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
            let old_root = self.current_root_final()?;
            let new_root = new_dir.current_root_final()?;
            let (old_parent, old_leaf) = match resolve_parent_and_leaf(&old_root, old_path)? {
                WinSplitTarget::SelfDir | WinSplitTarget::ResolvedDir { .. } => {
                    return Err(Errno::Busy);
                }
                WinSplitTarget::Child {
                    parent_final, leaf, ..
                } => (parent_final, leaf),
            };
            let (new_parent, new_leaf) = match resolve_parent_and_leaf(&new_root, new_path)? {
                WinSplitTarget::SelfDir | WinSplitTarget::ResolvedDir { .. } => {
                    return Err(Errno::Busy);
                }
                WinSplitTarget::Child {
                    parent_final, leaf, ..
                } => (parent_final, leaf),
            };
            let old_nul = join_u16_with_nul(&old_parent, &old_leaf);
            let new_nul = join_u16_with_nul(&new_parent, &new_leaf);
            let ok = unsafe {
                MoveFileExW(
                    old_nul.as_ptr(),
                    new_nul.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING,
                )
            };
            if ok == 0 {
                return Err(win32_err_to_wasi(last_win32_err()));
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
            let old_root = self.current_root_final()?;
            let new_root = new_dir.current_root_final()?;
            let old_target_final = match resolve_parent_and_leaf(&old_root, old_path)? {
                WinSplitTarget::SelfDir | WinSplitTarget::ResolvedDir { .. } => {
                    return Err(Errno::Perm);
                }
                WinSplitTarget::Child {
                    parent_final, leaf, ..
                } => {
                    let old_nul = join_u16_with_nul(&parent_final, &leaf);
                    let mut flags = FILE_FLAG_BACKUP_SEMANTICS;
                    if !follow_symlinks {
                        flags |= FILE_FLAG_OPEN_REPARSE_POINT;
                    }
                    let h = open_handle_raw(
                        &old_nul,
                        FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                        OPEN_EXISTING,
                        flags,
                    )
                    .map_err(win32_err_to_wasi)?;
                    let info = get_file_info(h.raw())?;
                    if (info.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                        return Err(Errno::Perm);
                    }
                    verify_handle_within_root(&old_root, &h)?
                }
            };
            let (new_parent, new_leaf) = match resolve_parent_and_leaf(&new_root, new_path)? {
                WinSplitTarget::SelfDir | WinSplitTarget::ResolvedDir { .. } => {
                    return Err(Errno::Exist);
                }
                WinSplitTarget::Child {
                    parent_final, leaf, ..
                } => (parent_final, leaf),
            };
            let old_nul = with_nul(&old_target_final);
            let new_nul = join_u16_with_nul(&new_parent, &new_leaf);
            let ok =
                unsafe { CreateHardLinkW(new_nul.as_ptr(), old_nul.as_ptr(), ptr::null_mut()) };
            if ok == 0 {
                return Err(win32_err_to_wasi(last_win32_err()));
            }
            Ok(())
        }

        pub(crate) fn readlink(&self, guest_path: &str) -> Result<Vec<u8>, Errno> {
            let root = self.current_root_final()?;
            match resolve_parent_and_leaf(&root, guest_path)? {
                WinSplitTarget::SelfDir | WinSplitTarget::ResolvedDir { .. } => Err(Errno::Inval),
                WinSplitTarget::Child {
                    parent_final,
                    leaf,
                    trailing_slash,
                    ..
                } => {
                    if trailing_slash {
                        return Err(Errno::Inval);
                    }
                    let target_nul = join_u16_with_nul(&parent_final, &leaf);
                    let h = open_handle_raw(
                        &target_nul,
                        FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                        OPEN_EXISTING,
                        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                    )
                    .map_err(win32_err_to_wasi)?;
                    let _ = verify_handle_within_root(&root, &h)?;
                    match query_reparse_info(h.raw())? {
                        ReparseInfo::Symlink {
                            relative,
                            target_utf8,
                        } => {
                            if !relative || target_utf8.starts_with(b"/") {
                                return Err(Errno::NotCapable);
                            }
                            Ok(target_utf8)
                        }
                        _ => Err(Errno::Inval),
                    }
                }
            }
        }

        pub(crate) fn symlink(&self, link_target: &str, link_path: &str) -> Result<(), Errno> {
            let target_win = validate_windows_symlink_target(link_target)?;
            let root = self.current_root_final()?;
            match resolve_parent_and_leaf(&root, link_path)? {
                WinSplitTarget::SelfDir | WinSplitTarget::ResolvedDir { .. } => Err(Errno::Exist),
                WinSplitTarget::Child {
                    parent_final, leaf, ..
                } => {
                    let link_nul = join_u16_with_nul(&parent_final, &leaf);
                    let mut target_nul: Vec<u16> = target_win.encode_utf16().collect();
                    target_nul.push(0);

                    // Determine if an existing relative target inside `parent_final` is a directory.
                    let mut sym_flags = SYMBOLIC_LINK_FLAG_ALLOW_UNPRIVILEGED_CREATE;
                    if let Ok(norm_t) = normalize_windows_guest_path(link_target)
                        && !norm_t.components.is_empty()
                        && let Ok((_, Some(_))) =
                            walk_dir_components(&parent_final, &norm_t.components)
                    {
                        sym_flags |= SYMBOLIC_LINK_FLAG_DIRECTORY;
                    }

                    let ok = unsafe {
                        CreateSymbolicLinkW(link_nul.as_ptr(), target_nul.as_ptr(), sym_flags)
                    };
                    if ok == 0 {
                        return Err(win32_err_to_wasi(last_win32_err()));
                    }
                    Ok(())
                }
            }
        }
    }

    fn symlink_escapes_parent(root_final: &[u16], parent_final: &[u16], rel_target: &str) -> bool {
        if rel_target.is_empty()
            || rel_target.starts_with('/')
            || rel_target.starts_with('\\')
            || (rel_target.len() >= 2
                && rel_target.as_bytes()[0].is_ascii_alphabetic()
                && rel_target.as_bytes()[1] == b':')
        {
            return true;
        }
        // Count how many path components deep `parent_final` sits below `root_final`.
        let bs = b'\\' as u16;
        let suffix = if parent_final.len() > root_final.len() {
            &parent_final[root_final.len()..]
        } else {
            &[]
        };
        let mut depth: isize =
            suffix.split(|&u| u == bs).filter(|s| !s.is_empty()).count() as isize;
        for seg in rel_target.split(['/', '\\']) {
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

    fn find_data_to_read_entry(data: &Win32FindDataW) -> Option<DirReadEntry> {
        let nul_pos = data
            .c_file_name
            .iter()
            .position(|&u| u == 0)
            .unwrap_or(data.c_file_name.len());
        let name = std::ffi::OsString::from_wide(&data.c_file_name[..nul_pos])
            .to_string_lossy()
            .into_owned();
        if name == "." || name == ".." {
            return None;
        }
        let filetype = if (data.dw_file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0
            && data.dw_reserved0 == IO_REPARSE_TAG_SYMLINK
        {
            FileType::SymbolicLink
        } else if (data.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
            FileType::Directory
        } else {
            FileType::RegularFile
        };
        Some(DirReadEntry { name, filetype })
    }

    /// Bounded incremental Windows directory stream cursor backed by `FindFirstFileW`/`FindNextFileW`.
    pub(crate) struct OsDirCursor {
        find_handle: *mut c_void,
        pending: Option<DirReadEntry>,
        eof: bool,
    }

    // SAFETY: `OsDirCursor` exclusively owns its Win32 find handle; callers serialize via `&mut self`/`Mutex`.
    unsafe impl Send for OsDirCursor {}

    impl OsDirCursor {
        fn close_handle(&mut self) {
            if !self.find_handle.is_null() && self.find_handle != INVALID_HANDLE_VALUE {
                unsafe {
                    let _ = FindClose(self.find_handle);
                }
                self.find_handle = INVALID_HANDLE_VALUE;
            }
            self.pending = None;
            self.eof = true;
        }

        pub(crate) fn read_batch(
            &mut self,
            max_entries: usize,
            max_bytes: usize,
        ) -> Result<(Vec<DirReadEntry>, bool), Errno> {
            if self.eof {
                return Ok((Vec::new(), true));
            }
            let max_entries = max_entries.max(1);
            let max_bytes = max_bytes.max(1);
            let mut batch = Vec::new();
            let mut total_bytes = 0usize;

            if let Some(entry) = self.pending.take() {
                total_bytes = total_bytes.saturating_add(24usize.saturating_add(entry.name.len()));
                batch.push(entry);
                if batch.len() >= max_entries || total_bytes >= max_bytes {
                    return Ok((batch, false));
                }
            }

            loop {
                if self.find_handle.is_null() || self.find_handle == INVALID_HANDLE_VALUE {
                    self.eof = true;
                    return Ok((batch, true));
                }
                let mut next = MaybeUninit::<Win32FindDataW>::uninit();
                let ok = unsafe { FindNextFileW(self.find_handle, next.as_mut_ptr()) };
                if ok == 0 {
                    let err = last_win32_err();
                    self.close_handle();
                    if err == ERROR_NO_MORE_FILES {
                        return Ok((batch, true));
                    }
                    return Err(win32_err_to_wasi(err));
                }
                let data = unsafe { next.assume_init() };
                let Some(entry) = find_data_to_read_entry(&data) else {
                    continue;
                };
                total_bytes = total_bytes.saturating_add(24usize.saturating_add(entry.name.len()));
                batch.push(entry);
                if batch.len() >= max_entries || total_bytes >= max_bytes {
                    return Ok((batch, false));
                }
            }
        }
    }

    impl Drop for OsDirCursor {
        fn drop(&mut self) {
            self.close_handle();
        }
    }

    /// RAII guard restoring a synchronous Win32 file handle's seek cursor after an `OVERLAPPED`
    /// positional `ReadFile`/`WriteFile` call.
    struct RestorePosGuard {
        handle: *mut c_void,
        saved_pos: i64,
    }

    impl Drop for RestorePosGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = SetFilePointerEx(self.handle, self.saved_pos, ptr::null_mut(), FILE_BEGIN);
            }
        }
    }

    /// Retained Win32 regular-file handle with `OVERLAPPED` positional I/O and WASI `APPEND` support.
    #[derive(Debug)]
    pub(crate) struct OsFile {
        handle: WinHandle,
        append: AtomicBool,
    }

    impl OsFile {
        fn current_pos(&self) -> Result<i64, Errno> {
            let mut pos: i64 = 0;
            let ok = unsafe { SetFilePointerEx(self.handle.raw(), 0, &mut pos, FILE_CURRENT) };
            if ok == 0 {
                return Err(win32_err_to_wasi(last_win32_err()));
            }
            Ok(pos)
        }

        pub(crate) fn read(&mut self, buf: &mut [u8]) -> Result<usize, Errno> {
            if buf.is_empty() {
                return Ok(0);
            }
            let chunk = buf.len().min(i32::MAX as usize) as u32;
            let mut nread: u32 = 0;
            let ok = unsafe {
                ReadFile(
                    self.handle.raw(),
                    buf.as_mut_ptr().cast::<c_void>(),
                    chunk,
                    &mut nread,
                    ptr::null_mut(),
                )
            };
            if ok == 0 {
                let err = last_win32_err();
                if err == ERROR_HANDLE_EOF || err == ERROR_BROKEN_PIPE {
                    return Ok(0);
                }
                return Err(win32_err_to_wasi(err));
            }
            Ok(nread as usize)
        }

        pub(crate) fn write(&mut self, buf: &[u8]) -> Result<usize, Errno> {
            if buf.is_empty() {
                return Ok(0);
            }
            if self.append.load(Ordering::Relaxed) {
                let ok =
                    unsafe { SetFilePointerEx(self.handle.raw(), 0, ptr::null_mut(), FILE_END) };
                if ok == 0 {
                    return Err(win32_err_to_wasi(last_win32_err()));
                }
            }
            let chunk = buf.len().min(i32::MAX as usize) as u32;
            let mut nwritten: u32 = 0;
            let ok = unsafe {
                WriteFile(
                    self.handle.raw(),
                    buf.as_ptr().cast::<c_void>(),
                    chunk,
                    &mut nwritten,
                    ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(win32_err_to_wasi(last_win32_err()));
            }
            Ok(nwritten as usize)
        }

        pub(crate) fn pread(&self, buf: &mut [u8], offset: u64) -> Result<usize, Errno> {
            if buf.is_empty() {
                return Ok(0);
            }
            if offset > i64::MAX as u64 {
                return Err(Errno::Inval);
            }
            let saved_pos = self.current_pos()?;
            let _restore = RestorePosGuard {
                handle: self.handle.raw(),
                saved_pos,
            };
            let mut ov = Overlapped {
                internal: 0,
                internal_high: 0,
                offset: offset as u32,
                offset_high: (offset >> 32) as u32,
                h_event: ptr::null_mut(),
            };
            let chunk = buf.len().min(i32::MAX as usize) as u32;
            let mut nread: u32 = 0;
            let ok = unsafe {
                ReadFile(
                    self.handle.raw(),
                    buf.as_mut_ptr().cast::<c_void>(),
                    chunk,
                    &mut nread,
                    &mut ov,
                )
            };
            if ok == 0 {
                let err = last_win32_err();
                if err == ERROR_HANDLE_EOF {
                    return Ok(0);
                }
                return Err(win32_err_to_wasi(err));
            }
            Ok(nread as usize)
        }

        pub(crate) fn pwrite(
            &self,
            buf: &[u8],
            offset: u64,
            _append_active: bool,
        ) -> Result<usize, Errno> {
            if buf.is_empty() {
                return Ok(0);
            }
            if offset > i64::MAX as u64 {
                return Err(Errno::Inval);
            }
            let saved_pos = self.current_pos()?;
            let _restore = RestorePosGuard {
                handle: self.handle.raw(),
                saved_pos,
            };
            let mut ov = Overlapped {
                internal: 0,
                internal_high: 0,
                offset: offset as u32,
                offset_high: (offset >> 32) as u32,
                h_event: ptr::null_mut(),
            };
            let chunk = buf.len().min(i32::MAX as usize) as u32;
            let mut nwritten: u32 = 0;
            let ok = unsafe {
                WriteFile(
                    self.handle.raw(),
                    buf.as_ptr().cast::<c_void>(),
                    chunk,
                    &mut nwritten,
                    &mut ov,
                )
            };
            if ok == 0 {
                return Err(win32_err_to_wasi(last_win32_err()));
            }
            Ok(nwritten as usize)
        }

        pub(crate) fn seek(&mut self, from: SeekFrom) -> Result<u64, Errno> {
            let (dist, method) = match from {
                SeekFrom::Start(pos) => {
                    let p = i64::try_from(pos).map_err(|_| Errno::Inval)?;
                    (p, FILE_BEGIN)
                }
                SeekFrom::Current(off) => (off, FILE_CURRENT),
                SeekFrom::End(off) => (off, FILE_END),
            };
            let mut new_pos: i64 = 0;
            let ok = unsafe { SetFilePointerEx(self.handle.raw(), dist, &mut new_pos, method) };
            if ok == 0 {
                return Err(win32_err_to_wasi(last_win32_err()));
            }
            u64::try_from(new_pos).map_err(|_| Errno::Inval)
        }

        pub(crate) fn stream_position(&mut self) -> Result<u64, Errno> {
            let pos = self.current_pos()?;
            u64::try_from(pos).map_err(|_| Errno::Inval)
        }

        pub(crate) fn stat(&self) -> Result<FileStat, Errno> {
            let info = get_file_info(self.handle.raw())?;
            Ok(info_to_filestat(self.handle.raw(), &info, false))
        }

        pub(crate) fn set_len(&self, size: u64) -> Result<(), Errno> {
            let eof = i64::try_from(size).map_err(|_| Errno::FBig)?;
            let mut info = FileEndOfFileInfo { end_of_file: eof };
            let ok = unsafe {
                SetFileInformationByHandle(
                    self.handle.raw(),
                    FILE_END_OF_FILE_INFO,
                    std::ptr::addr_of_mut!(info).cast::<c_void>(),
                    size_of::<FileEndOfFileInfo>() as u32,
                )
            };
            if ok == 0 {
                return Err(win32_err_to_wasi(last_win32_err()));
            }
            Ok(())
        }

        pub(crate) fn allocate(&self, offset: u64, len: u64) -> Result<(), Errno> {
            let end = offset.checked_add(len).ok_or(Errno::FBig)?;
            let cur = self.stat()?.size;
            if end > cur {
                self.set_len(end)?;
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
            set_handle_times(
                self.handle.raw(),
                atim_ns,
                mtim_ns,
                flags,
                deterministic_now_ns,
            )
        }

        pub(crate) fn set_fdflags(&self, new_flags: u16) -> Result<(), Errno> {
            if (new_flags & fdflags::RSYNC) != 0 {
                return Err(Errno::NotSup);
            }
            self.append
                .store((new_flags & fdflags::APPEND) != 0, Ordering::Relaxed);
            Ok(())
        }

        pub(crate) fn sync_all(&self) -> Result<(), Errno> {
            let ok = unsafe { FlushFileBuffers(self.handle.raw()) };
            if ok == 0 {
                return Err(win32_err_to_wasi(last_win32_err()));
            }
            Ok(())
        }

        pub(crate) fn sync_data(&self) -> Result<(), Errno> {
            self.sync_all()
        }
    }

    // =========================================================================
    // Windows `poll_oneoff` stdio/handle readiness (`PeekNamedPipe`/`WaitForSingleObject`/`Sleep`)
    // =========================================================================

    /// Standard stream handle selector for Windows `poll_oneoff`.
    #[derive(Clone, Copy)]
    pub(crate) enum WinStdHandleKind {
        Stdin,
        Stdout,
        Stderr,
    }

    /// Single Windows stdio poll subscription.
    #[derive(Clone, Copy)]
    pub(crate) struct WinPollItem {
        pub(crate) userdata: u64,
        pub(crate) event_type: u8,
        pub(crate) kind: WinStdHandleKind,
    }

    /// Result of polling a single Windows stdio handle.
    #[derive(Clone, Copy)]
    pub(crate) struct WinPollReady {
        pub(crate) userdata: u64,
        pub(crate) error: Errno,
        pub(crate) event_type: u8,
        pub(crate) nbytes: u64,
        pub(crate) flags: u16,
    }

    fn resolve_std_handle(kind: WinStdHandleKind) -> *mut c_void {
        let id = match kind {
            WinStdHandleKind::Stdin => STD_INPUT_HANDLE,
            WinStdHandleKind::Stdout => STD_OUTPUT_HANDLE,
            WinStdHandleKind::Stderr => STD_ERROR_HANDLE,
        };
        unsafe { GetStdHandle(id) }
    }

    fn check_windows_handle_once(item: WinPollItem, wait_ms: u32) -> Option<WinPollReady> {
        let h = resolve_std_handle(item.kind);
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            return Some(WinPollReady {
                userdata: item.userdata,
                error: Errno::Badf,
                event_type: item.event_type,
                nbytes: 0,
                flags: 0,
            });
        }
        let ftype = unsafe { GetFileType(h) };
        if ftype == 0 && last_win32_err() != ERROR_SUCCESS {
            return Some(WinPollReady {
                userdata: item.userdata,
                error: Errno::Badf,
                event_type: item.event_type,
                nbytes: 0,
                flags: 0,
            });
        }

        if item.event_type == poll::EVENTTYPE_FD_WRITE {
            let budget = if ftype == FILE_TYPE_PIPE {
                4096u64
            } else {
                64 * 1024u64
            };
            return Some(WinPollReady {
                userdata: item.userdata,
                error: Errno::Success,
                event_type: poll::EVENTTYPE_FD_WRITE,
                nbytes: budget,
                flags: 0,
            });
        }

        // EVENTTYPE_FD_READ
        match ftype {
            FILE_TYPE_DISK => {
                let mut pos: i64 = 0;
                let mut size: i64 = 0;
                let ok_pos = unsafe { SetFilePointerEx(h, 0, &mut pos, FILE_CURRENT) };
                let ok_sz = unsafe { GetFileSizeEx(h, &mut size) };
                let rem = if ok_pos != 0 && ok_sz != 0 && size >= pos {
                    (size - pos) as u64
                } else {
                    0
                };
                Some(WinPollReady {
                    userdata: item.userdata,
                    error: Errno::Success,
                    event_type: poll::EVENTTYPE_FD_READ,
                    nbytes: rem,
                    flags: if rem == 0 {
                        poll::EVENTRWFLAGS_FD_READWRITE_HANGUP
                    } else {
                        0
                    },
                })
            }
            FILE_TYPE_PIPE => {
                let mut avail: u32 = 0;
                let ok = unsafe {
                    PeekNamedPipe(
                        h,
                        ptr::null_mut(),
                        0,
                        ptr::null_mut(),
                        &mut avail,
                        ptr::null_mut(),
                    )
                };
                if ok != 0 {
                    if avail > 0 {
                        Some(WinPollReady {
                            userdata: item.userdata,
                            error: Errno::Success,
                            event_type: poll::EVENTTYPE_FD_READ,
                            nbytes: u64::from(avail),
                            flags: 0,
                        })
                    } else {
                        None
                    }
                } else {
                    let err = last_win32_err();
                    if err == ERROR_BROKEN_PIPE || err == ERROR_PIPE_NOT_CONNECTED {
                        Some(WinPollReady {
                            userdata: item.userdata,
                            error: Errno::Success,
                            event_type: poll::EVENTTYPE_FD_READ,
                            nbytes: 0,
                            flags: poll::EVENTRWFLAGS_FD_READWRITE_HANGUP,
                        })
                    } else {
                        Some(WinPollReady {
                            userdata: item.userdata,
                            error: win32_err_to_wasi(err),
                            event_type: poll::EVENTTYPE_FD_READ,
                            nbytes: 0,
                            flags: 0,
                        })
                    }
                }
            }
            FILE_TYPE_CHAR => {
                let rc = unsafe { WaitForSingleObject(h, wait_ms) };
                match rc {
                    WAIT_OBJECT_0 => Some(WinPollReady {
                        userdata: item.userdata,
                        error: Errno::Success,
                        event_type: poll::EVENTTYPE_FD_READ,
                        nbytes: 1,
                        flags: 0,
                    }),
                    WAIT_TIMEOUT => None,
                    WAIT_FAILED => Some(WinPollReady {
                        userdata: item.userdata,
                        error: win32_err_to_wasi(last_win32_err()),
                        event_type: poll::EVENTTYPE_FD_READ,
                        nbytes: 0,
                        flags: 0,
                    }),
                    _ => None,
                }
            }
            _ => Some(WinPollReady {
                userdata: item.userdata,
                error: Errno::Success,
                event_type: poll::EVENTTYPE_FD_READ,
                nbytes: 1,
                flags: 0,
            }),
        }
    }

    /// Polls Windows inherited stdio handles using `PeekNamedPipe`, `WaitForSingleObject`, and
    /// bounded `Sleep` backoff until at least one handle is ready or `timeout_ns` elapses.
    pub(crate) fn poll_windows_handles(
        items: &[WinPollItem],
        timeout_ns: Option<u64>,
    ) -> Vec<WinPollReady> {
        if items.is_empty() {
            return Vec::new();
        }
        let deadline = timeout_ns.map(|ns| Instant::now() + Duration::from_nanos(ns));
        loop {
            let mut ready = Vec::new();
            let single_wait_ms = if items.len() == 1 {
                match (timeout_ns, deadline) {
                    (Some(0), _) => 0,
                    (Some(_), Some(dl)) => {
                        let rem = dl.saturating_duration_since(Instant::now()).as_nanos();
                        rem.div_ceil(1_000_000).min(10) as u32
                    }
                    _ => 10,
                }
            } else {
                0
            };

            for &item in items {
                if let Some(ev) = check_windows_handle_once(item, single_wait_ms) {
                    ready.push(ev);
                }
            }
            if !ready.is_empty() {
                return ready;
            }
            match (timeout_ns, deadline) {
                (Some(0), _) => return ready,
                (Some(_), Some(dl)) => {
                    let now = Instant::now();
                    if now >= dl {
                        return ready;
                    }
                    let rem_ms = dl
                        .saturating_duration_since(now)
                        .as_nanos()
                        .div_ceil(1_000_000)
                        .min(10) as u32;
                    unsafe { Sleep(rem_ms.max(1)) };
                }
                _ => unsafe { Sleep(5) },
            }
        }
    }

    /// Sleeps for `wait_ns` nanoseconds using Win32 `Sleep` (handling durations `> u32::MAX` ms).
    pub(crate) fn windows_sleep_ns(wait_ns: u64) {
        if wait_ns == 0 {
            return;
        }
        let mut remaining_ms = wait_ns.div_ceil(1_000_000);
        while remaining_ms > 0 {
            let chunk = remaining_ms.min(u64::from(u32::MAX - 1)) as u32;
            unsafe { Sleep(chunk) };
            remaining_ms -= u64::from(chunk);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_u16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn normalizes_valid_relative_windows_guest_paths() {
        let p = normalize_windows_guest_path("sub/dir/file.txt").unwrap();
        assert_eq!(p.components, vec!["sub", "dir", "file.txt"]);
        assert!(!p.trailing_slash);
        assert!(!p.ends_with_dot);
        assert!(!p.ends_with_dotdot);
        assert!(!p.must_be_dir());

        let dot = normalize_windows_guest_path(".").unwrap();
        assert!(dot.is_self_dir());
        assert!(dot.ends_with_dot);
        assert!(dot.must_be_dir());

        let nested = normalize_windows_guest_path("./a/b/../c/./d/").unwrap();
        assert_eq!(nested.components, vec!["a", "c", "d"]);
        assert!(nested.trailing_slash);
        assert!(nested.must_be_dir());

        let child_dot = normalize_windows_guest_path("child/.").unwrap();
        assert_eq!(child_dot.components, vec!["child"]);
        assert!(child_dot.ends_with_dot);
        assert!(child_dot.must_be_dir());

        let child_dotdot = normalize_windows_guest_path("child/..").unwrap();
        assert!(child_dotdot.is_self_dir());
        assert!(child_dotdot.ends_with_dotdot);
        assert!(child_dotdot.must_be_dir());

        // Names merely starting with reserved prefixes (not exact stem) are allowed.
        assert_eq!(
            normalize_windows_guest_path("console/nullify/com10.txt")
                .unwrap()
                .components,
            vec!["console", "nullify", "com10.txt"]
        );
    }

    #[test]
    fn rejects_dotdot_escapes_drive_prefixes_unc_and_extended_paths() {
        for escape in [
            "..",
            "../secret.txt",
            "sub/../../secret.txt",
            "a/b/../../../c",
            r"sub\..\..\secret.txt",
            "/etc/passwd",
            r"\Windows\System32",
            r"\\server\share\file.txt",
            r"\\?\C:\Windows\win.ini",
            r"\\.\PhysicalDrive0",
            r"C:\Windows\win.ini",
            "C:/secret.txt",
            "c:relative.txt",
            "Z:",
        ] {
            assert_eq!(
                normalize_windows_guest_path(escape),
                Err(Errno::NotCapable),
                "must reject escape path `{escape}` with NotCapable"
            );
        }
    }

    #[test]
    fn rejects_nul_device_names_ads_and_forbidden_ntfs_chars() {
        assert_eq!(normalize_windows_guest_path(""), Err(Errno::NoEnt));

        for invalid in [
            "foo\0bar",
            "sub/file\0.txt",
            // Reserved DOS device names (plain, mixed case, with extension, trailing space/dot)
            "CON",
            "con",
            "sub/Con.txt",
            "NUL",
            "nul.log",
            "NUL . ",
            "PRN",
            "AUX",
            "COM1",
            "com9.bin",
            "LPT1",
            "lpt9.dat",
            "CONIN$",
            "conout$",
            "sub/COM\u{00B9}",
            // NTFS Alternate Data Streams
            ":stream",
            "file.txt:hidden",
            "sub/data.bin:$DATA",
            // Forbidden NTFS wildcard / control characters
            "bad<name>",
            "bad\"quote",
            "bad|pipe",
            "bad?q",
            "bad*star",
            "ctrl\x07bell",
        ] {
            assert_eq!(
                normalize_windows_guest_path(invalid),
                Err(Errno::Inval),
                "must reject hazardous Windows path `{invalid}` with Inval"
            );
        }
    }

    #[test]
    fn validates_windows_symlink_targets() {
        assert_eq!(
            validate_windows_symlink_target("sub/renamed.txt").unwrap(),
            r"sub\renamed.txt"
        );
        assert_eq!(
            validate_windows_symlink_target("../sibling.txt").unwrap(),
            r"..\sibling.txt"
        );
        for bad in ["", "/abs", r"\abs", r"\\server\share", r"C:\abs", "C:rel"] {
            assert_eq!(validate_windows_symlink_target(bad), Err(Errno::NotCapable));
        }
        for invalid in ["foo\0bar", "CON", "file.txt:ads"] {
            assert_eq!(validate_windows_symlink_target(invalid), Err(Errno::Inval));
        }
    }

    #[test]
    fn final_path_confinement_enforces_strict_component_boundaries() {
        let root = to_u16(r"\\?\C:\sandbox\jail");
        assert!(is_path_within_root_u16(
            &root,
            &to_u16(r"\\?\C:\sandbox\jail")
        ));
        assert!(is_path_within_root_u16(
            &root,
            &to_u16(r"\\?\C:\sandbox\jail\")
        ));
        assert!(is_path_within_root_u16(
            &root,
            &to_u16(r"\\?\c:\SANDBOX\jail\sub\ok.txt")
        ));
        // Sibling prefix attack MUST be rejected!
        assert!(!is_path_within_root_u16(
            &root,
            &to_u16(r"\\?\C:\sandbox\jail2\secret.txt")
        ));
        assert!(!is_path_within_root_u16(
            &root,
            &to_u16(r"\\?\C:\sandbox\secret.txt")
        ));
        assert!(!is_path_within_root_u16(
            &root,
            &to_u16(r"\\?\D:\sandbox\jail\ok.txt")
        ));

        // Drive root edge case (`\\?\C:\`)
        let drive_root = to_u16(r"\\?\C:\");
        assert!(is_path_within_root_u16(&drive_root, &to_u16(r"\\?\C:\")));
        assert!(is_path_within_root_u16(
            &drive_root,
            &to_u16(r"\\?\C:\sub\file.txt")
        ));
        assert!(!is_path_within_root_u16(
            &drive_root,
            &to_u16(r"\\?\D:\sub\file.txt")
        ));
    }

    #[test]
    fn filetime_unix_ns_roundtrips_cleanly() {
        let ts = 1_700_000_123_456_789_100u64;
        let (lo, hi) = unix_ns_to_filetime(ts);
        assert_eq!(filetime_to_unix_ns(lo, hi), ts);
        assert_eq!(filetime_to_unix_ns(0, 0), 0);
    }
}
