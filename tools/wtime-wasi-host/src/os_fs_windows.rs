//! Native Windows x86-64 handle-anchored confined filesystem sandbox and handle polling.
//!
//! Zero external dependencies: uses only direct `#[link(name = "kernel32")]` and
//! `#[link(name = "ntdll")]` FFI.
//!
//! # Security Architecture
//!
//! 1. **Non-cancelling component tokenization & Windows hazard rejection** (pure Rust, unit-tested
//!    on all hosts):
//!    Every guest relative path is tokenized into an ordered sequence of raw components
//!    (`CurDir`, `ParentDir`, `Normal`) **without** lexically cancelling `a/..` (so `missing/../x`
//!    and `regular-file/../x` faithfully surface `ENOENT` and `ENOTDIR`), while rejecting:
//!    - empty paths (`ENOENT`) and NUL bytes (`EINVAL`),
//!    - leading `/` or `\`, UNC paths (`\\server\share`), extended/device prefixes (`\\?\`, `\\.\`),
//!      drive prefixes (`C:\`, `C:foo`), and leading `..` escapes (`ENOTCAPABLE`),
//!    - NTFS Alternate Data Streams (`:stream`, `file.txt:$DATA`) (`EINVAL`),
//!    - reserved DOS device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`..`COM9`, `LPT1`..`LPT9`,
//!      `COM¹`/`²`/`³`, `LPT¹`/`²`/`³`, `CONIN$`, `CONOUT$`, case-insensitively with or without
//!      extensions or trailing spaces/dots) (`EINVAL`),
//!    - forbidden NTFS control and wildcard characters (`<`, `>`, `"`, `|`, `?`, `*`, `< 0x20`).
//! 2. **Kernel handle-anchored traversal & mutations (zero pathname reconstruction)**:
//!    Each preopened directory and opened subdirectory retains an open Win32/NT directory `HANDLE`.
//!    Every path lookup walks component by component against a stack of open directory handles
//!    rooted at the preopen `HANDLE` using `NtCreateFile` with `OBJECT_ATTRIBUTES.RootDirectory`
//!    and `FILE_OPEN_REPARSE_POINT` (omitting `OBJ_CASE_INSENSITIVE` whenever
//!    `GetFileInformationByHandleEx(FileCaseSensitiveInfo)` reports
//!    `FILE_CS_FLAG_CASE_SENSITIVE_DIR`). `".."` is never passed to the kernel: it pops the
//!    retained handle stack and fails with `ENOTCAPABLE` at the preopen boundary. Relative
//!    symlinks are re-walked through the same handle stack with a strict hop limit, while absolute
//!    symlinks, mount points/junctions, and unknown name-surrogate reparse points are refused.
//!    All mutations (`create_dir`, `open_path`, `remove_dir`, `unlink_file`, `rename_to`,
//!    `link_to`, `symlink`) execute atomically against verified parent handles via `NtCreateFile`,
//!    `SetFileInformationByHandle(FileDispositionInfo[Ex])`,
//!    `NtSetInformationFile(FileRenameInformation[Ex] / FileLinkInformation)`, and
//!    `DeviceIoControl(FSCTL_SET_REPARSE_POINT)`.

use std::collections::VecDeque;

use crate::types::{Errno, fdflags, poll};

/// Windows FILETIME epoch (`1601-01-01T00:00:00Z`) to Unix epoch (`1970-01-01T00:00:00Z`)
/// offset in 100-nanosecond ticks (`11_644_473_600 * 10_000_000`).
pub(crate) const WINDOWS_EPOCH_OFFSET_100NS: u64 = 116_444_736_000_000_000;

/// Maximum symlink indirections allowed during component-by-component traversal.
pub(crate) const MAX_SYMLINK_HOPS: usize = 40;

/// `FILE_PIPE_CONNECTED_STATE` from `ntifs.h` (`FILE_PIPE_LOCAL_INFORMATION.NamedPipeState`).
pub(crate) const FILE_PIPE_CONNECTED_STATE: u32 = 3;

/// Single raw path component preserved in exact guest traversal order (no lexical `a/..` erasure).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WindowsPathComponent {
    /// Current directory segment (`.`).
    CurDir,
    /// Parent directory segment (`..`), evaluated by popping the retained open directory stack.
    ParentDir,
    /// Validated single normal filename component (never contains separators, NUL, `:`, or DOS
    /// reserved device names).
    Normal(String),
}

/// Tokenized, hazard-checked relative guest path for handle-anchored Windows traversal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ParsedWindowsPath {
    /// Ordered raw path components (never lexically cancelling `a/..`).
    pub(crate) components: Vec<WindowsPathComponent>,
    /// `true` if the guest path ended with a trailing `/` or `\`.
    pub(crate) trailing_slash: bool,
    /// `true` if the final non-empty segment was `"."` (e.g. `"."`, `"child/."`).
    pub(crate) ends_with_dot: bool,
    /// `true` if the final non-empty segment was `".."` (e.g. `"child/.."`).
    pub(crate) ends_with_dotdot: bool,
    /// `true` if lexical depth ever dipped below `0` (used to map missing-entry errors on obvious
    /// `..` escapes such as `missing/../../x` to `Errno::NotCapable`, matching Unix `os_fs.rs`).
    pub(crate) lexically_escapes: bool,
}

impl ParsedWindowsPath {
    /// Returns `true` if the path consists exclusively of `"."` segments (e.g. `"."`, `"./."`).
    #[inline]
    pub(crate) fn is_pure_self_dir(&self) -> bool {
        self.components
            .iter()
            .all(|c| matches!(c, WindowsPathComponent::CurDir))
    }

    /// Returns `true` if the guest path syntax requires the resolved target to be a directory.
    #[cfg(test)]
    #[inline]
    pub(crate) fn must_be_dir(&self) -> bool {
        self.is_pure_self_dir()
            || self.trailing_slash
            || self.ends_with_dot
            || self.ends_with_dotdot
    }
}

/// Returns `true` if `component` matches a reserved Windows DOS device name (case-insensitively),
/// including ASCII digit and superscript (`¹`, `²`, `³`) `COM`/`LPT` forms, with or without
/// extensions (`CON.txt`, `Com¹.log`, `lpt¹ .bak`) or trailing spaces/dots (`NUL . `).
pub(crate) fn is_reserved_windows_device_name(component: &str) -> bool {
    const COM_SUP1: &[u8] = "COM\u{00B9}".as_bytes();
    const COM_SUP2: &[u8] = "COM\u{00B2}".as_bytes();
    const COM_SUP3: &[u8] = "COM\u{00B3}".as_bytes();
    const LPT_SUP1: &[u8] = "LPT\u{00B9}".as_bytes();
    const LPT_SUP2: &[u8] = "LPT\u{00B2}".as_bytes();
    const LPT_SUP3: &[u8] = "LPT\u{00B3}".as_bytes();

    let trimmed = component.trim_end_matches([' ', '.']);
    if trimmed.is_empty() {
        return false;
    }
    let stem = trimmed
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches([' ', '.']);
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
            | COM_SUP1
            | COM_SUP2
            | COM_SUP3
            | LPT_SUP1
            | LPT_SUP2
            | LPT_SUP3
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

/// Tokenizes and validates a WASI relative guest path for handle-anchored Windows traversal.
///
/// Unlike lexical normalization, this **never** cancels `a/..`: every `Normal`, `ParentDir`, and
/// `CurDir` segment is preserved in exact traversal order so missing or non-directory intermediate
/// segments (`missing/../x`, `regular-file/../x`) produce accurate `ENOENT`/`ENOTDIR` errors.
///
/// Rejects:
/// - empty paths (`Errno::NoEnt`),
/// - NUL bytes (`Errno::Inval`),
/// - absolute / rooted / UNC / device prefixes (`/`, `\`, `\\server\share`, `\\?\`, `\\.\`),
///   drive prefixes (`C:\`, `C:foo`), and leading `..` escapes (`Errno::NotCapable`),
/// - alternate data streams (`:stream`), reserved DOS device names (`CON`, `NUL`, `COM1`,
///   `Com¹`, `LPT².log`, ...), and forbidden NTFS characters (`Errno::Inval`).
pub(crate) fn parse_windows_guest_path(guest_path: &str) -> Result<ParsedWindowsPath, Errno> {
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
    let mut components: Vec<WindowsPathComponent> = Vec::new();
    let mut ends_with_dot = false;
    let mut ends_with_dotdot = false;
    let mut seen_normal = false;
    let mut depth: isize = 0;
    let mut lexically_escapes = false;

    for seg in guest_path.split(['/', '\\']) {
        if seg.is_empty() {
            continue;
        }
        if seg == "." {
            components.push(WindowsPathComponent::CurDir);
            ends_with_dot = true;
            ends_with_dotdot = false;
            continue;
        }
        if seg == ".." {
            if !seen_normal {
                // First non-`.` segment is `..`: unconditionally escapes the capability root.
                return Err(Errno::NotCapable);
            }
            depth -= 1;
            if depth < 0 {
                lexically_escapes = true;
            }
            components.push(WindowsPathComponent::ParentDir);
            ends_with_dot = false;
            ends_with_dotdot = true;
            continue;
        }
        validate_windows_component(seg)?;
        seen_normal = true;
        depth += 1;
        components.push(WindowsPathComponent::Normal(seg.to_owned()));
        ends_with_dot = false;
        ends_with_dotdot = false;
    }

    Ok(ParsedWindowsPath {
        components,
        trailing_slash,
        ends_with_dot,
        ends_with_dotdot,
        lexically_escapes,
    })
}

/// Parses a relative symlink target encountered during traversal into raw traversal components.
///
/// Unlike [`parse_windows_guest_path`], a symlink target *may* begin with `..` (e.g.
/// `../sibling.txt` inside a subdirectory), which is then bounded by the active open directory
/// handle stack so any attempt to pop past the preopen root fails with `Errno::NotCapable`.
pub(crate) fn parse_windows_symlink_target_steps(
    target: &str,
) -> Result<(Vec<WindowsPathComponent>, bool), Errno> {
    if target.is_empty() {
        return Err(Errno::NoEnt);
    }
    let bytes = target.as_bytes();
    if bytes.contains(&0) {
        return Err(Errno::Inval);
    }
    if bytes[0] == b'/' || bytes[0] == b'\\' {
        return Err(Errno::NotCapable);
    }
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(Errno::NotCapable);
    }
    let trailing_slash = target.ends_with('/') || target.ends_with('\\');
    let mut steps = Vec::new();
    for seg in target.split(['/', '\\']) {
        if seg.is_empty() {
            continue;
        }
        if seg == "." {
            steps.push(WindowsPathComponent::CurDir);
            continue;
        }
        if seg == ".." {
            steps.push(WindowsPathComponent::ParentDir);
            continue;
        }
        validate_windows_component(seg)?;
        steps.push(WindowsPathComponent::Normal(seg.to_owned()));
    }
    Ok((steps, trailing_slash))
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

/// Checks whether a canonical UTF-16 path `candidate` lies strictly within (or equal to) `root` on
/// a strict `\` component boundary.
///
/// When `case_sensitive` is `true` (e.g. directories with `FILE_CS_FLAG_CASE_SENSITIVE_DIR` or
/// whenever ancestor case sensitivity is unknown), UTF-16 code units are matched **exactly** so
/// distinct case-sensitive directories (`jail` vs `JAIL`) are never folded together.
#[cfg(test)]
pub(crate) fn is_path_within_root_u16(
    root: &[u16],
    candidate: &[u16],
    case_sensitive: bool,
) -> bool {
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
        let eq = if case_sensitive {
            r == c
        } else {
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
            rl == cl
        };
        if !eq {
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

/// Classifies outbound write readiness for a Windows named/anonymous pipe from
/// `FILE_PIPE_LOCAL_INFORMATION` (`NamedPipeState`, `WriteQuotaAvailable`).
///
/// - Disconnected/closing pipes (`named_pipe_state != FILE_PIPE_CONNECTED_STATE`) report hangup.
/// - Connected pipes with `write_quota_available > 0` report ready with that exact quota.
/// - Connected pipes with `write_quota_available == 0` (full outbound buffer) remain pending (`None`).
#[inline]
pub(crate) const fn classify_pipe_write_readiness(
    named_pipe_state: u32,
    write_quota_available: u32,
) -> Option<(u64, u16)> {
    if named_pipe_state != FILE_PIPE_CONNECTED_STATE {
        return Some((0, poll::EVENTRWFLAGS_FD_READWRITE_HANGUP));
    }
    if write_quota_available > 0 {
        return Some((write_quota_available as u64, 0));
    }
    None
}

/// Validates a dynamic `fd_fdstat_set_flags` update on a Windows file handle and returns
/// `(new_append, new_sync_write)`.
///
/// - `fdflags::RSYNC` is unsupported on Windows and fails with `Errno::NotSup`.
/// - If the handle was opened with `FILE_WRITE_THROUGH` (`SYNC`/`DSYNC`), Windows cannot disable
///   write-through dynamically on an existing handle, so clearing both `SYNC` and `DSYNC` returns
///   `Errno::NotSup` before mutating any descriptor state.
/// - Otherwise, enabling/disabling `SYNC`/`DSYNC` toggles `sync_write`, causing `write`/`pwrite`
///   to call `FlushFileBuffers` after each write when enabled.
#[inline]
pub(crate) const fn validate_windows_fdflags_update(
    opened_write_through: bool,
    new_flags: u16,
) -> Result<(bool, bool), Errno> {
    if (new_flags & fdflags::RSYNC) != 0 {
        return Err(Errno::NotSup);
    }
    let want_sync = (new_flags & (fdflags::SYNC | fdflags::DSYNC)) != 0;
    if opened_write_through && !want_sync {
        return Err(Errno::NotSup);
    }
    let want_append = (new_flags & fdflags::APPEND) != 0;
    Ok((want_append, want_sync))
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

// =========================================================================
// Shared handle-stack traversal state machine (used by real Windows NTAPI
// backend AND exercised directly in Linux unit tests via an in-memory mock)
// =========================================================================

enum StepDirResult<H> {
    /// Opened child is a real directory inside `parent`.
    Dir(H),
    /// Child is a relative symlink whose target must be expanded against the handle stack.
    RelativeSymlink(String),
    /// Child is an escaping or unsupported reparse point (absolute symlink, mount point, or
    /// unknown name surrogate).
    BlockedReparse,
    /// Child exists but is not a directory.
    NotDir,
    /// Child does not exist.
    NotFound,
    /// Other OS error.
    Err(Errno),
}

enum ProbeLeafResult {
    /// Child is a relative symlink.
    RelativeSymlink(String),
    /// Child is an absolute symlink, mount point/junction, or unknown name surrogate.
    BlockedReparse,
    /// Child is not a symlink/name-surrogate (or does not exist yet).
    NotSymlink,
    /// Other OS error.
    Err(Errno),
}

trait WalkBackend {
    type Handle;
    type Borrowed<'a>: Copy
    where
        Self: 'a;

    fn borrow_root(&self) -> Self::Borrowed<'_>;
    fn borrow_owned(h: &Self::Handle) -> Self::Borrowed<'_>;
    fn open_dir_step(&self, parent: Self::Borrowed<'_>, name: &str) -> StepDirResult<Self::Handle>;
    fn probe_leaf_reparse(&self, parent: Self::Borrowed<'_>, name: &str) -> ProbeLeafResult;
}

enum WalkTarget<H> {
    /// Path consisted solely of `.` segments referring to the capability root itself.
    SelfDir,
    /// Path ended on a confined directory (e.g. `child/.`, `child/..`, `sub/`).
    ResolvedDir {
        #[cfg(test)]
        dir: Option<H>,
        ends_with_dot: bool,
    },
    /// Path resolved to a verified parent directory handle + single validated leaf name.
    /// `dir_stack` holds the full ancestor chain beneath root (last element is the immediate parent,
    /// or empty if root is the immediate parent).
    Child {
        dir_stack: Vec<H>,
        leaf: String,
        trailing_slash: bool,
    },
}

fn prepend_symlink_steps(
    queue: &mut VecDeque<WindowsPathComponent>,
    target: &str,
    ends_with_dot: &mut bool,
    ends_with_dotdot: &mut bool,
) -> Result<bool, Errno> {
    let (mut steps, target_trailing_slash) = parse_windows_symlink_target_steps(target)?;
    let queue_was_empty = queue.is_empty();
    if queue_was_empty {
        if target_trailing_slash {
            steps.push(WindowsPathComponent::CurDir);
        }
        match steps.last() {
            Some(WindowsPathComponent::CurDir) => {
                *ends_with_dot = true;
                *ends_with_dotdot = false;
            }
            Some(WindowsPathComponent::ParentDir) => {
                *ends_with_dot = false;
                *ends_with_dotdot = true;
            }
            _ => {
                *ends_with_dot = false;
                *ends_with_dotdot = false;
            }
        }
    }
    for step in steps.into_iter().rev() {
        queue.push_front(step);
    }
    Ok(target_trailing_slash)
}

/// Walks `guest_path` strictly component by component over a stack of open directory handles
/// rooted at `backend.borrow_root()`, never passing `..` to the OS and never lexically erasing
/// `a/..`.
fn walk_to_target_with<B: WalkBackend>(
    backend: &B,
    guest_path: &str,
    follow_final_symlink: bool,
    must_be_dir: bool,
    descend_trailing_slash: bool,
) -> Result<WalkTarget<B::Handle>, Errno> {
    let parsed = parse_windows_guest_path(guest_path)?;
    if parsed.is_pure_self_dir() {
        return Ok(WalkTarget::SelfDir);
    }

    let mut queue: VecDeque<WindowsPathComponent> = parsed.components.into_iter().collect();
    let mut trailing_slash = parsed.trailing_slash;
    let mut ends_with_dot = parsed.ends_with_dot;
    let mut ends_with_dotdot = parsed.ends_with_dotdot;
    let lexically_escapes = parsed.lexically_escapes;
    let mut dir_stack: Vec<B::Handle> = Vec::new();
    let mut symlink_hops = MAX_SYMLINK_HOPS;

    while let Some(step) = queue.pop_front() {
        let is_last = queue.is_empty();
        match step {
            WindowsPathComponent::CurDir => {}
            WindowsPathComponent::ParentDir => {
                if dir_stack.pop().is_none() {
                    return Err(Errno::NotCapable);
                }
            }
            WindowsPathComponent::Normal(name) => {
                let descend_as_dir =
                    !is_last || must_be_dir || (descend_trailing_slash && trailing_slash);

                if descend_as_dir {
                    let step_res = {
                        let cur_dir = dir_stack
                            .last()
                            .map_or_else(|| backend.borrow_root(), B::borrow_owned);
                        backend.open_dir_step(cur_dir, &name)
                    };
                    match step_res {
                        StepDirResult::Dir(next_h) => {
                            dir_stack.push(next_h);
                        }
                        StepDirResult::RelativeSymlink(target) => {
                            if is_last && !follow_final_symlink && !must_be_dir {
                                return Err(Errno::Loop);
                            }
                            if symlink_hops == 0 {
                                return Err(Errno::Loop);
                            }
                            symlink_hops -= 1;
                            let target_slash = prepend_symlink_steps(
                                &mut queue,
                                &target,
                                &mut ends_with_dot,
                                &mut ends_with_dotdot,
                            )?;
                            if is_last && (trailing_slash || target_slash) {
                                trailing_slash = true;
                            }
                        }
                        StepDirResult::BlockedReparse => {
                            if is_last && !follow_final_symlink && !must_be_dir {
                                return Err(Errno::Loop);
                            }
                            return Err(Errno::NotCapable);
                        }
                        StepDirResult::NotDir => return Err(Errno::NotDir),
                        StepDirResult::NotFound => {
                            return Err(if lexically_escapes {
                                Errno::NotCapable
                            } else {
                                Errno::NoEnt
                            });
                        }
                        StepDirResult::Err(e) => return Err(e),
                    }
                } else {
                    if follow_final_symlink {
                        let probe_res = {
                            let cur_dir = dir_stack
                                .last()
                                .map_or_else(|| backend.borrow_root(), B::borrow_owned);
                            backend.probe_leaf_reparse(cur_dir, &name)
                        };
                        match probe_res {
                            ProbeLeafResult::RelativeSymlink(target) => {
                                if symlink_hops == 0 {
                                    return Err(Errno::Loop);
                                }
                                symlink_hops -= 1;
                                let target_slash = prepend_symlink_steps(
                                    &mut queue,
                                    &target,
                                    &mut ends_with_dot,
                                    &mut ends_with_dotdot,
                                )?;
                                if target_slash {
                                    trailing_slash = true;
                                }
                                continue;
                            }
                            ProbeLeafResult::BlockedReparse => {
                                return Err(Errno::NotCapable);
                            }
                            ProbeLeafResult::NotSymlink => {}
                            ProbeLeafResult::Err(e) => return Err(e),
                        }
                    }
                    return Ok(WalkTarget::Child {
                        dir_stack,
                        leaf: name,
                        trailing_slash,
                    });
                }
            }
        }
    }

    #[cfg(test)]
    let dir = dir_stack.pop();
    Ok(WalkTarget::ResolvedDir {
        #[cfg(test)]
        dir,
        ends_with_dot: ends_with_dot && !ends_with_dotdot,
    })
}

/// Checks whether a relative symlink target currently resolves to an existing directory inside
/// the capability root starting from `base_stack` (where `base_stack` holds open directory handles
/// beneath `backend.borrow_root()`).
#[cfg(any(test, windows))]
fn target_resolves_to_dir_from_stack<B: WalkBackend>(
    backend: &B,
    base_stack: &[B::Handle],
    link_target: &str,
) -> bool {
    let Ok((steps, _)) = parse_windows_symlink_target_steps(link_target) else {
        return false;
    };
    let mut queue: VecDeque<WindowsPathComponent> = steps.into_iter().collect();
    let mut base_depth = base_stack.len();
    let mut extra_stack: Vec<B::Handle> = Vec::new();
    let mut symlink_hops = MAX_SYMLINK_HOPS;
    let mut dummy_dot = false;
    let mut dummy_dotdot = false;

    while let Some(step) = queue.pop_front() {
        match step {
            WindowsPathComponent::CurDir => {}
            WindowsPathComponent::ParentDir => {
                if extra_stack.pop().is_some() {
                    continue;
                }
                if base_depth == 0 {
                    return false;
                }
                base_depth -= 1;
            }
            WindowsPathComponent::Normal(name) => {
                let cur = if let Some(h) = extra_stack.last() {
                    B::borrow_owned(h)
                } else if base_depth > 0 {
                    B::borrow_owned(&base_stack[base_depth - 1])
                } else {
                    backend.borrow_root()
                };
                match backend.open_dir_step(cur, &name) {
                    StepDirResult::Dir(next_h) => extra_stack.push(next_h),
                    StepDirResult::RelativeSymlink(target) => {
                        if symlink_hops == 0 {
                            return false;
                        }
                        symlink_hops -= 1;
                        if prepend_symlink_steps(
                            &mut queue,
                            &target,
                            &mut dummy_dot,
                            &mut dummy_dotdot,
                        )
                        .is_err()
                        {
                            return false;
                        }
                    }
                    _ => return false,
                }
            }
        }
    }
    true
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
    use crate::types::{FileType, fstflags};

    const INVALID_HANDLE_VALUE: *mut c_void = (-1isize) as *mut c_void;

    // Desired access masks
    const DELETE: u32 = 0x0001_0000;
    const READ_CONTROL: u32 = 0x0002_0000;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const FILE_LIST_DIRECTORY: u32 = 0x0000_0001;
    const FILE_READ_DATA: u32 = 0x0000_0001;
    const FILE_WRITE_DATA: u32 = 0x0000_0002;
    const FILE_APPEND_DATA: u32 = 0x0000_0004;
    const FILE_READ_EA: u32 = 0x0000_0008;
    const FILE_WRITE_EA: u32 = 0x0000_0010;
    const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
    const FILE_WRITE_ATTRIBUTES: u32 = 0x0000_0100;
    const FILE_GENERIC_READ: u32 =
        READ_CONTROL | FILE_READ_DATA | FILE_READ_ATTRIBUTES | FILE_READ_EA | SYNCHRONIZE;
    const FILE_GENERIC_WRITE: u32 = READ_CONTROL
        | FILE_WRITE_DATA
        | FILE_WRITE_ATTRIBUTES
        | FILE_WRITE_EA
        | FILE_APPEND_DATA
        | SYNCHRONIZE;

    // Share mode
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

    // Win32 CreateFileW disposition/flags (used ONLY for initial preopen_dir host path)
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

    // NT OBJECT_ATTRIBUTES flags
    const OBJ_CASE_INSENSITIVE: u32 = 0x0000_0040;

    // NT NtCreateFile CreateDisposition values
    const FILE_OPEN: u32 = 0x0000_0001;
    const FILE_CREATE: u32 = 0x0000_0002;
    const FILE_OPEN_IF: u32 = 0x0000_0003;

    // NT NtCreateFile CreateOptions values
    const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
    const FILE_WRITE_THROUGH: u32 = 0x0000_0002;
    const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x0000_0020;
    const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;
    const FILE_OPEN_FOR_BACKUP_INTENT: u32 = 0x0000_4000;
    const FILE_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

    // File attributes
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

    // SetFilePointerEx move methods
    const FILE_BEGIN: u32 = 0;
    const FILE_CURRENT: u32 = 1;
    const FILE_END: u32 = 2;

    // Win32 FILE_INFO_BY_HANDLE_CLASS values (Get/SetFileInformationByHandle)
    const FILE_DISPOSITION_INFO_CLASS: i32 = 4;
    const FILE_END_OF_FILE_INFO_CLASS: i32 = 6;
    const FILE_ID_BOTH_DIRECTORY_INFO_CLASS: i32 = 10;
    const FILE_FULL_DIRECTORY_INFO_CLASS: i32 = 14;
    const FILE_ID_INFO_CLASS: i32 = 18;
    const FILE_DISPOSITION_INFO_EX_CLASS: i32 = 21;
    const FILE_CASE_SENSITIVE_INFO_CLASS: i32 = 23;

    // FileCaseSensitiveInfo flag
    const FILE_CS_FLAG_CASE_SENSITIVE_DIR: u32 = 0x0000_0001;

    // FileDispositionInfoEx flags
    const FILE_DISPOSITION_FLAG_DELETE: u32 = 0x0000_0001;
    const FILE_DISPOSITION_FLAG_POSIX_SEMANTICS: u32 = 0x0000_0002;

    // NT FILE_INFORMATION_CLASS values (NtQueryInformationFile / NtSetInformationFile)
    const NT_FILE_RENAME_INFORMATION: u32 = 10;
    const NT_FILE_LINK_INFORMATION: u32 = 11;
    const NT_FILE_PIPE_LOCAL_INFORMATION: u32 = 24;
    const NT_FILE_RENAME_INFORMATION_EX: u32 = 65;

    // FileRenameInformationEx flags
    const FILE_RENAME_FLAG_REPLACE_IF_EXISTS: u32 = 0x0000_0001;
    const FILE_RENAME_FLAG_POSIX_SEMANTICS: u32 = 0x0000_0002;

    // Reparse point constants
    const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;
    const FSCTL_GET_REPARSE_POINT: u32 = 0x0009_00A8;
    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
    const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
    const REPARSE_TAG_NAME_SURROGATE_BIT: u32 = 0x2000_0000;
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

    // Key NTSTATUS codes
    const STATUS_INVALID_INFO_CLASS: i32 = 0xC000_0003_u32 as i32;
    const STATUS_INVALID_HANDLE: i32 = 0xC000_0008_u32 as i32;
    const STATUS_INVALID_PARAMETER: i32 = 0xC000_000D_u32 as i32;
    const STATUS_NOT_SUPPORTED: i32 = 0xC000_00BB_u32 as i32;
    const STATUS_ACCESS_DENIED: i32 = 0xC000_0022_u32 as i32;
    const STATUS_OBJECT_NAME_INVALID: i32 = 0xC000_0033_u32 as i32;
    const STATUS_OBJECT_NAME_NOT_FOUND: i32 = 0xC000_0034_u32 as i32;
    const STATUS_OBJECT_NAME_COLLISION: i32 = 0xC000_0035_u32 as i32;
    const STATUS_OBJECT_PATH_INVALID: i32 = 0xC000_0039_u32 as i32;
    const STATUS_OBJECT_PATH_NOT_FOUND: i32 = 0xC000_003A_u32 as i32;
    const STATUS_NAME_TOO_LONG: i32 = 0xC000_0106_u32 as i32;
    const STATUS_PIPE_DISCONNECTED: i32 = 0xC000_00B0_u32 as i32;
    const STATUS_PIPE_CLOSING: i32 = 0xC000_00B1_u32 as i32;
    const STATUS_FILE_IS_A_DIRECTORY: i32 = 0xC000_00BA_u32 as i32;
    const STATUS_NOT_SAME_DEVICE: i32 = 0xC000_00D4_u32 as i32;
    const STATUS_DIRECTORY_NOT_EMPTY: i32 = 0xC000_0101_u32 as i32;
    const STATUS_NOT_A_DIRECTORY: i32 = 0xC000_0103_u32 as i32;
    const STATUS_PIPE_BROKEN: i32 = 0xC000_014B_u32 as i32;
    const STATUS_TOO_MANY_LINKS: i32 = 0xC000_0265_u32 as i32;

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
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    const ERROR_INVALID_NAME: u32 = 123;
    const ERROR_DIR_NOT_EMPTY: u32 = 145;
    const ERROR_ALREADY_EXISTS: u32 = 183;
    const ERROR_FILENAME_EXCED_RANGE: u32 = 206;
    const ERROR_PIPE_NOT_CONNECTED: u32 = 233;
    const ERROR_MORE_DATA: u32 = 234;
    const ERROR_DIRECTORY: u32 = 267;
    const ERROR_OPERATION_ABORTED: u32 = 995;
    const ERROR_TOO_MANY_LINKS: u32 = 1142;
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
    struct FileEndOfFileInfo {
        end_of_file: i64,
    }

    const _: () = {
        assert!(size_of::<FileEndOfFileInfo>() == 8);
    };

    #[repr(C)]
    struct FileDispositionInfo {
        delete_file: u8,
    }

    const _: () = {
        assert!(size_of::<FileDispositionInfo>() == 1);
    };

    #[repr(C)]
    struct FileDispositionInfoEx {
        flags: u32,
    }

    const _: () = {
        assert!(size_of::<FileDispositionInfoEx>() == 4);
    };

    #[repr(C)]
    #[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
    struct FileIdInfo {
        volume_serial_number: u64,
        file_id: [u8; 16],
    }

    const _: () = {
        assert!(size_of::<FileIdInfo>() == 24);
        assert!(offset_of!(FileIdInfo, file_id) == 8);
    };

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct FileCaseSensitiveInfo {
        flags: u32,
    }

    const _: () = {
        assert!(size_of::<FileCaseSensitiveInfo>() == 4);
    };

    #[repr(C)]
    struct FileRenameOrLinkInfo {
        flags_or_replace: u32,
        root_directory: *mut c_void,
        file_name_length: u32,
        file_name: [u16; 1],
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(offset_of!(FileRenameOrLinkInfo, root_directory) == 8);
        assert!(offset_of!(FileRenameOrLinkInfo, file_name_length) == 16);
        assert!(offset_of!(FileRenameOrLinkInfo, file_name) == 20);
        assert!(size_of::<FileRenameOrLinkInfo>() == 24);
    };

    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *mut u16,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(size_of::<UnicodeString>() == 16);
        assert!(offset_of!(UnicodeString, buffer) == 8);
    };

    #[repr(C)]
    struct ObjectAttributes {
        length: u32,
        root_directory: *mut c_void,
        object_name: *mut UnicodeString,
        attributes: u32,
        security_descriptor: *mut c_void,
        security_quality_of_service: *mut c_void,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(size_of::<ObjectAttributes>() == 48);
        assert!(offset_of!(ObjectAttributes, root_directory) == 8);
        assert!(offset_of!(ObjectAttributes, object_name) == 16);
        assert!(offset_of!(ObjectAttributes, attributes) == 24);
    };

    #[repr(C)]
    struct IoStatusBlock {
        status_or_pointer: usize,
        information: usize,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(size_of::<IoStatusBlock>() == 16);
        assert!(offset_of!(IoStatusBlock, information) == 8);
    };

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct FilePipeLocalInformation {
        named_pipe_type: u32,
        named_pipe_configuration: u32,
        maximum_instances: u32,
        current_instances: u32,
        inbound_quota: u32,
        read_data_available: u32,
        outbound_quota: u32,
        write_quota_available: u32,
        named_pipe_state: u32,
        named_pipe_end: u32,
    }

    const _: () = {
        assert!(size_of::<FilePipeLocalInformation>() == 40);
        assert!(offset_of!(FilePipeLocalInformation, write_quota_available) == 28);
        assert!(offset_of!(FilePipeLocalInformation, named_pipe_state) == 32);
    };

    #[repr(C)]
    struct FileIdBothDirInfo {
        next_entry_offset: u32,
        file_index: u32,
        creation_time: i64,
        last_access_time: i64,
        last_write_time: i64,
        change_time: i64,
        end_of_file: i64,
        allocation_size: i64,
        file_attributes: u32,
        file_name_length: u32,
        ea_size: u32,
        short_name_length: i8,
        short_name: [u16; 12],
        file_id: i64,
        file_name: [u16; 1],
    }

    const _: () = {
        assert!(offset_of!(FileIdBothDirInfo, file_attributes) == 0x38);
        assert!(offset_of!(FileIdBothDirInfo, file_name_length) == 0x3C);
        assert!(offset_of!(FileIdBothDirInfo, ea_size) == 0x40);
        assert!(offset_of!(FileIdBothDirInfo, file_id) == 0x60);
        assert!(offset_of!(FileIdBothDirInfo, file_name) == 0x68);
    };

    #[repr(C)]
    struct FileFullDirInfo {
        next_entry_offset: u32,
        file_index: u32,
        creation_time: i64,
        last_access_time: i64,
        last_write_time: i64,
        change_time: i64,
        end_of_file: i64,
        allocation_size: i64,
        file_attributes: u32,
        file_name_length: u32,
        ea_size: u32,
        file_name: [u16; 1],
    }

    const _: () = {
        assert!(offset_of!(FileFullDirInfo, file_attributes) == 0x38);
        assert!(offset_of!(FileFullDirInfo, file_name_length) == 0x3C);
        assert!(offset_of!(FileFullDirInfo, ea_size) == 0x40);
        assert!(offset_of!(FileFullDirInfo, file_name) == 0x44);
    };

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtCreateFile(
            file_handle: *mut *mut c_void,
            desired_access: u32,
            object_attributes: *mut ObjectAttributes,
            io_status_block: *mut IoStatusBlock,
            allocation_size: *mut i64,
            file_attributes: u32,
            share_access: u32,
            create_disposition: u32,
            create_options: u32,
            ea_buffer: *mut c_void,
            ea_length: u32,
        ) -> i32;
        fn NtQueryInformationFile(
            file_handle: *mut c_void,
            io_status_block: *mut IoStatusBlock,
            file_information: *mut c_void,
            length: u32,
            file_information_class: u32,
        ) -> i32;
        fn NtSetInformationFile(
            file_handle: *mut c_void,
            io_status_block: *mut IoStatusBlock,
            file_information: *mut c_void,
            length: u32,
            file_information_class: u32,
        ) -> i32;
        fn RtlNtStatusToDosError(status: i32) -> u32;
    }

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
        fn GetFileInformationByHandle(
            h_file: *mut c_void,
            lp_file_information: *mut ByHandleFileInformation,
        ) -> i32;
        fn GetFileInformationByHandleEx(
            h_file: *mut c_void,
            file_information_class: i32,
            lp_file_information: *mut c_void,
            dw_buffer_size: u32,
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
            ERROR_TOO_MANY_LINKS => Errno::MLink,
            ERROR_CANT_RESOLVE_FILENAME => Errno::Loop,
            _ => Errno::Io,
        }
    }

    fn ntstatus_to_wasi(status: i32) -> Errno {
        match status {
            STATUS_FILE_IS_A_DIRECTORY => Errno::IsDir,
            STATUS_NOT_A_DIRECTORY => Errno::NotDir,
            STATUS_DIRECTORY_NOT_EMPTY => Errno::NotEmpty,
            STATUS_OBJECT_NAME_COLLISION => Errno::Exist,
            STATUS_OBJECT_NAME_NOT_FOUND | STATUS_OBJECT_PATH_NOT_FOUND => Errno::NoEnt,
            STATUS_OBJECT_NAME_INVALID | STATUS_OBJECT_PATH_INVALID => Errno::Inval,
            STATUS_NAME_TOO_LONG => Errno::NameTooLong,
            STATUS_NOT_SAME_DEVICE => Errno::Xdev,
            STATUS_TOO_MANY_LINKS => Errno::MLink,
            STATUS_PIPE_BROKEN | STATUS_PIPE_CLOSING | STATUS_PIPE_DISCONNECTED => Errno::Pipe,
            _ => {
                let dos = unsafe { RtlNtStatusToDosError(status) };
                win32_err_to_wasi(dos)
            }
        }
    }

    /// Owned Win32/NT `HANDLE` that closes deterministically on `Drop`.
    #[derive(Debug)]
    struct WinHandle(*mut c_void);

    // SAFETY: Win32/NT file and directory handles are kernel object handles safe to move across threads.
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

    fn get_file_info(handle: *mut c_void) -> Result<ByHandleFileInformation, Errno> {
        let mut info = MaybeUninit::<ByHandleFileInformation>::uninit();
        let ok = unsafe { GetFileInformationByHandle(handle, info.as_mut_ptr()) };
        if ok == 0 {
            return Err(win32_err_to_wasi(last_win32_err()));
        }
        Ok(unsafe { info.assume_init() })
    }

    /// Queries the `(VolumeSerialNumber, 128-bit FileId)` identity of `handle` via
    /// `GetFileInformationByHandleEx(FileIdInfo)`, falling back to `ByHandleFileInformation`
    /// on filesystems that do not support `FileIdInfo`.
    fn get_file_id_info(handle: *mut c_void) -> Result<FileIdInfo, Errno> {
        let mut id = FileIdInfo::default();
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FILE_ID_INFO_CLASS,
                std::ptr::addr_of_mut!(id).cast::<c_void>(),
                size_of::<FileIdInfo>() as u32,
            )
        };
        if ok != 0 {
            return Ok(id);
        }
        let err = last_win32_err();
        if matches!(
            err,
            ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED | ERROR_INVALID_FUNCTION
        ) {
            let basic = get_file_info(handle)?;
            let mut file_id = [0u8; 16];
            file_id[0..4].copy_from_slice(&basic.n_file_index_low.to_le_bytes());
            file_id[4..8].copy_from_slice(&basic.n_file_index_high.to_le_bytes());
            return Ok(FileIdInfo {
                volume_serial_number: u64::from(basic.dw_volume_serial_number),
                file_id,
            });
        }
        Err(win32_err_to_wasi(err))
    }

    /// Returns `true` if `dir_handle` has NTFS per-directory case sensitivity enabled
    /// (`FILE_CS_FLAG_CASE_SENSITIVE_DIR`).
    fn dir_is_case_sensitive(dir_handle: *mut c_void) -> bool {
        let mut info = FileCaseSensitiveInfo::default();
        let ok = unsafe {
            GetFileInformationByHandleEx(
                dir_handle,
                FILE_CASE_SENSITIVE_INFO_CLASS,
                std::ptr::addr_of_mut!(info).cast::<c_void>(),
                size_of::<FileCaseSensitiveInfo>() as u32,
            )
        };
        ok != 0 && (info.flags & FILE_CS_FLAG_CASE_SENSITIVE_DIR) != 0
    }

    /// Opens or creates a single component relative to `root_dir` via `NtCreateFile` without ever
    /// constructing a full pathname. Passing `component = ""` reopens `root_dir` itself.
    fn nt_open_relative(
        root_dir: *mut c_void,
        component: &str,
        desired_access: u32,
        file_attributes: u32,
        create_disposition: u32,
        create_options: u32,
    ) -> Result<WinHandle, i32> {
        let mut wide: Vec<u16> = component.encode_utf16().collect();
        let byte_len = wide
            .len()
            .checked_mul(2)
            .ok_or(STATUS_OBJECT_NAME_INVALID)?;
        let byte_len_u16 = u16::try_from(byte_len).map_err(|_| STATUS_NAME_TOO_LONG)?;
        let buf_ptr = if wide.is_empty() {
            ptr::null_mut()
        } else {
            wide.as_mut_ptr()
        };
        let mut name = UnicodeString {
            length: byte_len_u16,
            maximum_length: byte_len_u16,
            buffer: buf_ptr,
        };
        let obj_attrs = if wide.is_empty() || dir_is_case_sensitive(root_dir) {
            0
        } else {
            OBJ_CASE_INSENSITIVE
        };
        let mut oa = ObjectAttributes {
            length: size_of::<ObjectAttributes>() as u32,
            root_directory: root_dir,
            object_name: &mut name,
            attributes: obj_attrs,
            security_descriptor: ptr::null_mut(),
            security_quality_of_service: ptr::null_mut(),
        };
        let mut iosb = IoStatusBlock {
            status_or_pointer: 0,
            information: 0,
        };
        let mut handle: *mut c_void = ptr::null_mut();
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                desired_access | SYNCHRONIZE,
                &mut oa,
                &mut iosb,
                ptr::null_mut(),
                file_attributes,
                SHARE_ALL,
                create_disposition,
                create_options | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_FOR_BACKUP_INTENT,
                ptr::null_mut(),
                0,
            )
        };
        if status < 0 {
            return Err(status);
        }
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(STATUS_INVALID_HANDLE);
        }
        Ok(WinHandle(handle))
    }

    /// Marks an open handle for deletion via `SetFileInformationByHandle(FileDispositionInfoEx)`
    /// (POSIX semantics), falling back to `FileDispositionInfo` on filesystems/OS builds where
    /// `FileDispositionInfoEx` is unsupported.
    fn delete_handle(handle: *mut c_void) -> Result<(), Errno> {
        let mut ex = FileDispositionInfoEx {
            flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
        };
        let ok = unsafe {
            SetFileInformationByHandle(
                handle,
                FILE_DISPOSITION_INFO_EX_CLASS,
                std::ptr::addr_of_mut!(ex).cast::<c_void>(),
                size_of::<FileDispositionInfoEx>() as u32,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        let err = last_win32_err();
        if matches!(
            err,
            ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED | ERROR_INVALID_FUNCTION
        ) {
            let mut basic = FileDispositionInfo { delete_file: 1 };
            let ok2 = unsafe {
                SetFileInformationByHandle(
                    handle,
                    FILE_DISPOSITION_INFO_CLASS,
                    std::ptr::addr_of_mut!(basic).cast::<c_void>(),
                    size_of::<FileDispositionInfo>() as u32,
                )
            };
            if ok2 != 0 {
                return Ok(());
            }
            return Err(win32_err_to_wasi(last_win32_err()));
        }
        Err(win32_err_to_wasi(err))
    }

    /// Builds an 8-byte-aligned `FILE_RENAME_INFORMATION` / `FILE_LINK_INFORMATION` payload
    /// anchored to `dst_parent` with single-component `dst_leaf`.
    fn build_rename_or_link_buffer(
        flags_or_replace: u32,
        dst_parent: *mut c_void,
        dst_leaf: &str,
    ) -> Result<(Vec<u64>, u32), Errno> {
        let wide: Vec<u16> = dst_leaf.encode_utf16().collect();
        let name_bytes = wide.len().checked_mul(2).ok_or(Errno::NameTooLong)?;
        let name_bytes_u32 = u32::try_from(name_bytes).map_err(|_| Errno::NameTooLong)?;
        let name_offset = offset_of!(FileRenameOrLinkInfo, file_name);
        let total_len = name_offset
            .checked_add(name_bytes)
            .ok_or(Errno::NameTooLong)?
            .max(size_of::<FileRenameOrLinkInfo>());
        let total_len_u32 = u32::try_from(total_len).map_err(|_| Errno::NameTooLong)?;
        let mut storage = vec![0u64; total_len.div_ceil(size_of::<u64>())];
        let base = storage.as_mut_ptr().cast::<u8>();
        // SAFETY: `storage` is 8-byte aligned and at least `total_len >= size_of::<FileRenameOrLinkInfo>()`
        // bytes long; each field write targets its exact `#[repr(C)]` offset.
        unsafe {
            let hdr = base.cast::<FileRenameOrLinkInfo>();
            ptr::addr_of_mut!((*hdr).flags_or_replace).write(flags_or_replace);
            ptr::addr_of_mut!((*hdr).root_directory).write(dst_parent);
            ptr::addr_of_mut!((*hdr).file_name_length).write(name_bytes_u32);
            let dst_name = base.add(name_offset).cast::<u16>();
            ptr::copy_nonoverlapping(wide.as_ptr(), dst_name, wide.len());
        }
        Ok((storage, total_len_u32))
    }

    /// Reads the reparse tag and (if `IO_REPARSE_TAG_SYMLINK`) relative symlink payload via
    /// `DeviceIoControl(FSCTL_GET_REPARSE_POINT)`.
    enum ReparseInfo {
        Symlink {
            relative: bool,
            target_utf8: Vec<u8>,
        },
        MountPoint,
        NameSurrogate,
        NonSurrogate,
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
            if (tag & REPARSE_TAG_NAME_SURROGATE_BIT) != 0 {
                return Ok(ReparseInfo::NameSurrogate);
            }
            return Ok(ReparseInfo::NonSurrogate);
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

    /// Real Windows `NtCreateFile(RootDirectory, FILE_OPEN_REPARSE_POINT)` traversal backend.
    struct NtWalkBackend {
        root: *mut c_void,
    }

    impl WalkBackend for NtWalkBackend {
        type Handle = WinHandle;
        type Borrowed<'a> = *mut c_void;

        fn borrow_root(&self) -> Self::Borrowed<'_> {
            self.root
        }

        fn borrow_owned(h: &Self::Handle) -> Self::Borrowed<'_> {
            h.raw()
        }

        fn open_dir_step(
            &self,
            parent: Self::Borrowed<'_>,
            name: &str,
        ) -> StepDirResult<Self::Handle> {
            match nt_open_relative(
                parent,
                name,
                FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                0,
                FILE_OPEN,
                FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT,
            ) {
                Ok(h) => {
                    let info = match get_file_info(h.raw()) {
                        Ok(i) => i,
                        Err(e) => return StepDirResult::Err(e),
                    };
                    if (info.dw_file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                        match query_reparse_info(h.raw()) {
                            Ok(ReparseInfo::Symlink {
                                relative: true,
                                target_utf8,
                            }) => {
                                let target = String::from_utf8_lossy(&target_utf8).into_owned();
                                return StepDirResult::RelativeSymlink(target);
                            }
                            Ok(
                                ReparseInfo::Symlink {
                                    relative: false, ..
                                }
                                | ReparseInfo::MountPoint
                                | ReparseInfo::NameSurrogate,
                            ) => return StepDirResult::BlockedReparse,
                            Ok(ReparseInfo::NonSurrogate) => {}
                            Err(e) => return StepDirResult::Err(e),
                        }
                    }
                    StepDirResult::Dir(h)
                }
                Err(STATUS_NOT_A_DIRECTORY) => {
                    // File-typed symlinks fail `FILE_DIRECTORY_FILE`; probe with
                    // `FILE_OPEN_REPARSE_POINT` to see if `name` is a symlink before reporting `NotDir`.
                    match self.probe_leaf_reparse(parent, name) {
                        ProbeLeafResult::RelativeSymlink(target) => {
                            StepDirResult::RelativeSymlink(target)
                        }
                        ProbeLeafResult::BlockedReparse => StepDirResult::BlockedReparse,
                        ProbeLeafResult::NotSymlink => StepDirResult::NotDir,
                        ProbeLeafResult::Err(e) => StepDirResult::Err(e),
                    }
                }
                Err(STATUS_OBJECT_NAME_NOT_FOUND | STATUS_OBJECT_PATH_NOT_FOUND) => {
                    StepDirResult::NotFound
                }
                Err(status) => StepDirResult::Err(ntstatus_to_wasi(status)),
            }
        }

        fn probe_leaf_reparse(&self, parent: Self::Borrowed<'_>, name: &str) -> ProbeLeafResult {
            match nt_open_relative(
                parent,
                name,
                FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                0,
                FILE_OPEN,
                FILE_OPEN_REPARSE_POINT,
            ) {
                Ok(h) => {
                    let info = match get_file_info(h.raw()) {
                        Ok(i) => i,
                        Err(e) => return ProbeLeafResult::Err(e),
                    };
                    if (info.dw_file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) == 0 {
                        return ProbeLeafResult::NotSymlink;
                    }
                    match query_reparse_info(h.raw()) {
                        Ok(ReparseInfo::Symlink {
                            relative: true,
                            target_utf8,
                        }) => ProbeLeafResult::RelativeSymlink(
                            String::from_utf8_lossy(&target_utf8).into_owned(),
                        ),
                        Ok(
                            ReparseInfo::Symlink {
                                relative: false, ..
                            }
                            | ReparseInfo::MountPoint
                            | ReparseInfo::NameSurrogate,
                        ) => ProbeLeafResult::BlockedReparse,
                        Ok(ReparseInfo::NonSurrogate) => ProbeLeafResult::NotSymlink,
                        Err(e) => ProbeLeafResult::Err(e),
                    }
                }
                Err(STATUS_OBJECT_NAME_NOT_FOUND | STATUS_OBJECT_PATH_NOT_FOUND) => {
                    ProbeLeafResult::NotSymlink
                }
                Err(status) => ProbeLeafResult::Err(ntstatus_to_wasi(status)),
            }
        }
    }

    enum OpenedConfined {
        SelfDir,
        Dir {
            handle: WinHandle,
            info: ByHandleFileInformation,
        },
        Leaf {
            handle: WinHandle,
            info: ByHandleFileInformation,
            opened_reparse: bool,
        },
    }

    /// Reopens `source` directly via `NtCreateFile(RootDirectory = source, "")` and verifies
    /// `GetFileInformationByHandleEx(FileIdInfo)` matches `source`.
    fn reopen_handle_verified(
        source: *mut c_void,
        desired_access: u32,
        create_options: u32,
    ) -> Result<WinHandle, Errno> {
        let src_id = get_file_id_info(source)?;
        let reopened = nt_open_relative(
            source,
            "",
            desired_access,
            0,
            FILE_OPEN,
            create_options | FILE_OPEN_REPARSE_POINT,
        )
        .map_err(ntstatus_to_wasi)?;
        let new_id = get_file_id_info(reopened.raw())?;
        if new_id != src_id {
            return Err(Errno::NotCapable);
        }
        Ok(reopened)
    }

    /// Retained Win32/NT directory capability handle anchoring every confined operation.
    #[derive(Debug)]
    pub(crate) struct OsDir {
        handle: WinHandle,
    }

    impl OsDir {
        /// Opens a host directory for a preopened WASI directory capability.
        pub(crate) fn open_preopen(host_path: &Path) -> io::Result<Self> {
            let wide = encode_wide_nul(host_path)?;
            let raw = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                    SHARE_ALL,
                    ptr::null_mut(),
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS,
                    ptr::null_mut(),
                )
            };
            if raw.is_null() || raw == INVALID_HANDLE_VALUE {
                return Err(io::Error::from_raw_os_error(last_win32_err() as i32));
            }
            let handle = WinHandle(raw);
            let info = get_file_info(handle.raw()).map_err(|_| {
                io::Error::other("GetFileInformationByHandle failed on preopened_dir")
            })?;
            if (info.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    "preopened_dir host_path is not a directory",
                ));
            }
            Ok(Self { handle })
        }

        #[inline]
        fn walk_backend(&self) -> NtWalkBackend {
            NtWalkBackend {
                root: self.handle.raw(),
            }
        }

        fn reopen_self_dir(&self) -> Result<Self, Errno> {
            let h = reopen_handle_verified(
                self.handle.raw(),
                FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                FILE_DIRECTORY_FILE,
            )?;
            Ok(Self { handle: h })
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
            let h = reopen_handle_verified(
                self.handle.raw(),
                FILE_WRITE_ATTRIBUTES | SYNCHRONIZE,
                FILE_DIRECTORY_FILE,
            )?;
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

        /// Opens an incremental handle-anchored directory streaming cursor backed by
        /// `GetFileInformationByHandleEx(FileIdBothDirectoryInfo)` on a freshly reopened handle.
        pub(crate) fn open_cursor(&self) -> Result<OsDirCursor, Errno> {
            let h = reopen_handle_verified(
                self.handle.raw(),
                FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                FILE_DIRECTORY_FILE,
            )?;
            Ok(OsDirCursor {
                handle: Some(h),
                buf: Vec::new(),
                buf_pos: 0,
                buf_valid: false,
                eof: false,
                use_full_info_fallback: false,
            })
        }

        /// Opens an existing file, directory, or symlink strictly confined beneath `self.handle`,
        /// performing symlink re-walks inside the loop so concurrent swaps can never escape.
        fn open_confined_existing(
            &self,
            guest_path: &str,
            follow_symlinks: bool,
            desired_access: u32,
        ) -> Result<OpenedConfined, Errno> {
            let parsed = parse_windows_guest_path(guest_path)?;
            if parsed.is_pure_self_dir() {
                return Ok(OpenedConfined::SelfDir);
            }

            let backend = self.walk_backend();
            let mut queue: VecDeque<WindowsPathComponent> = parsed.components.into_iter().collect();
            let mut trailing_slash = parsed.trailing_slash;
            let mut ends_with_dot = parsed.ends_with_dot;
            let mut ends_with_dotdot = parsed.ends_with_dotdot;
            let lexically_escapes = parsed.lexically_escapes;
            let mut dir_stack: Vec<WinHandle> = Vec::new();
            let mut symlink_hops = MAX_SYMLINK_HOPS;

            while let Some(step) = queue.pop_front() {
                let is_last = queue.is_empty();
                match step {
                    WindowsPathComponent::CurDir => {}
                    WindowsPathComponent::ParentDir => {
                        if dir_stack.pop().is_none() {
                            return Err(Errno::NotCapable);
                        }
                    }
                    WindowsPathComponent::Normal(name) => {
                        let cur_dir = dir_stack.last().map_or(self.handle.raw(), WinHandle::raw);
                        if !is_last {
                            match backend.open_dir_step(cur_dir, &name) {
                                StepDirResult::Dir(next_h) => dir_stack.push(next_h),
                                StepDirResult::RelativeSymlink(target) => {
                                    if symlink_hops == 0 {
                                        return Err(Errno::Loop);
                                    }
                                    symlink_hops -= 1;
                                    let _ = prepend_symlink_steps(
                                        &mut queue,
                                        &target,
                                        &mut ends_with_dot,
                                        &mut ends_with_dotdot,
                                    )?;
                                }
                                StepDirResult::BlockedReparse => return Err(Errno::NotCapable),
                                StepDirResult::NotDir => return Err(Errno::NotDir),
                                StepDirResult::NotFound => {
                                    return Err(if lexically_escapes {
                                        Errno::NotCapable
                                    } else {
                                        Errno::NoEnt
                                    });
                                }
                                StepDirResult::Err(e) => return Err(e),
                            }
                            continue;
                        }

                        // Final component: ALWAYS open with `FILE_OPEN_REPARSE_POINT`.
                        let effective_follow = follow_symlinks || trailing_slash;
                        let h = match nt_open_relative(
                            cur_dir,
                            &name,
                            desired_access | FILE_READ_ATTRIBUTES,
                            0,
                            FILE_OPEN,
                            FILE_OPEN_REPARSE_POINT,
                        ) {
                            Ok(h) => h,
                            Err(STATUS_ACCESS_DENIED) if effective_follow => {
                                // A symlink itself may deny `FILE_WRITE_ATTRIBUTES` while its target
                                // allows it; probe read-attributes to check if we should follow it.
                                match backend.probe_leaf_reparse(cur_dir, &name) {
                                    ProbeLeafResult::RelativeSymlink(target) => {
                                        if symlink_hops == 0 {
                                            return Err(Errno::Loop);
                                        }
                                        symlink_hops -= 1;
                                        let target_slash = prepend_symlink_steps(
                                            &mut queue,
                                            &target,
                                            &mut ends_with_dot,
                                            &mut ends_with_dotdot,
                                        )?;
                                        if target_slash {
                                            trailing_slash = true;
                                        }
                                        continue;
                                    }
                                    ProbeLeafResult::BlockedReparse => {
                                        return Err(Errno::NotCapable);
                                    }
                                    _ => return Err(Errno::Acces),
                                }
                            }
                            Err(STATUS_OBJECT_NAME_NOT_FOUND | STATUS_OBJECT_PATH_NOT_FOUND)
                                if lexically_escapes =>
                            {
                                return Err(Errno::NotCapable);
                            }
                            Err(status) => return Err(ntstatus_to_wasi(status)),
                        };

                        let info = get_file_info(h.raw())?;
                        if (info.dw_file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                            match query_reparse_info(h.raw())? {
                                ReparseInfo::Symlink {
                                    relative,
                                    target_utf8,
                                } => {
                                    if effective_follow {
                                        drop(h);
                                        if !relative {
                                            return Err(Errno::NotCapable);
                                        }
                                        if symlink_hops == 0 {
                                            return Err(Errno::Loop);
                                        }
                                        symlink_hops -= 1;
                                        let target = String::from_utf8_lossy(&target_utf8);
                                        let target_slash = prepend_symlink_steps(
                                            &mut queue,
                                            &target,
                                            &mut ends_with_dot,
                                            &mut ends_with_dotdot,
                                        )?;
                                        if target_slash {
                                            trailing_slash = true;
                                        }
                                        continue;
                                    }
                                    return Ok(OpenedConfined::Leaf {
                                        handle: h,
                                        info,
                                        opened_reparse: true,
                                    });
                                }
                                ReparseInfo::MountPoint | ReparseInfo::NameSurrogate => {
                                    if effective_follow {
                                        return Err(Errno::NotCapable);
                                    }
                                    return Ok(OpenedConfined::Leaf {
                                        handle: h,
                                        info,
                                        opened_reparse: true,
                                    });
                                }
                                ReparseInfo::NonSurrogate => {}
                            }
                        }

                        if trailing_slash
                            && (info.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) == 0
                        {
                            return Err(Errno::NotDir);
                        }
                        return Ok(OpenedConfined::Leaf {
                            handle: h,
                            info,
                            opened_reparse: !effective_follow,
                        });
                    }
                }
            }

            if let Some(dir_h) = dir_stack.pop() {
                let info = get_file_info(dir_h.raw())?;
                Ok(OpenedConfined::Dir {
                    handle: dir_h,
                    info,
                })
            } else {
                Ok(OpenedConfined::SelfDir)
            }
        }

        /// Opens or creates a file or subdirectory strictly confined beneath this directory
        /// capability using handle-anchored `NtCreateFile(RootDirectory, FILE_OPEN_REPARSE_POINT)`.
        pub(crate) fn open_path(
            &self,
            guest_path: &str,
            opts: OpenPathOptions,
        ) -> Result<OpenedPath, Errno> {
            if (opts.fdflags & fdflags::RSYNC) != 0 {
                return Err(Errno::NotSup);
            }
            let parsed = parse_windows_guest_path(guest_path)?;
            if parsed.is_pure_self_dir() {
                if opts.want_creat && opts.want_excl {
                    return Err(Errno::Exist);
                }
                if !opts.want_dir && (opts.want_creat || opts.want_trunc || opts.open_write) {
                    return Err(Errno::IsDir);
                }
                return Ok(OpenedPath::Dir(self.reopen_self_dir()?));
            }

            let backend = self.walk_backend();
            let mut queue: VecDeque<WindowsPathComponent> = parsed.components.into_iter().collect();
            let mut trailing_slash = parsed.trailing_slash;
            let mut ends_with_dot = parsed.ends_with_dot;
            let mut ends_with_dotdot = parsed.ends_with_dotdot;
            let lexically_escapes = parsed.lexically_escapes;
            let mut dir_stack: Vec<WinHandle> = Vec::new();
            let mut symlink_hops = MAX_SYMLINK_HOPS;

            while let Some(step) = queue.pop_front() {
                let is_last = queue.is_empty();
                match step {
                    WindowsPathComponent::CurDir => {}
                    WindowsPathComponent::ParentDir => {
                        if dir_stack.pop().is_none() {
                            return Err(Errno::NotCapable);
                        }
                    }
                    WindowsPathComponent::Normal(name) => {
                        let cur_dir = dir_stack.last().map_or(self.handle.raw(), WinHandle::raw);
                        if !is_last {
                            match backend.open_dir_step(cur_dir, &name) {
                                StepDirResult::Dir(next_h) => dir_stack.push(next_h),
                                StepDirResult::RelativeSymlink(target) => {
                                    if symlink_hops == 0 {
                                        return Err(Errno::Loop);
                                    }
                                    symlink_hops -= 1;
                                    let _ = prepend_symlink_steps(
                                        &mut queue,
                                        &target,
                                        &mut ends_with_dot,
                                        &mut ends_with_dotdot,
                                    )?;
                                }
                                StepDirResult::BlockedReparse => return Err(Errno::NotCapable),
                                StepDirResult::NotDir => return Err(Errno::NotDir),
                                StepDirResult::NotFound => {
                                    return Err(if lexically_escapes {
                                        Errno::NotCapable
                                    } else {
                                        Errno::NoEnt
                                    });
                                }
                                StepDirResult::Err(e) => return Err(e),
                            }
                            continue;
                        }

                        // Final component: directory-only open (`O_DIRECTORY` or trailing slash).
                        if opts.want_dir || trailing_slash {
                            match backend.open_dir_step(cur_dir, &name) {
                                StepDirResult::Dir(h) => {
                                    if opts.want_creat && opts.want_excl {
                                        return Err(Errno::Exist);
                                    }
                                    if !opts.want_dir
                                        && (opts.want_creat || opts.want_trunc || opts.open_write)
                                    {
                                        return Err(Errno::IsDir);
                                    }
                                    return Ok(OpenedPath::Dir(OsDir { handle: h }));
                                }
                                StepDirResult::RelativeSymlink(target) => {
                                    if !opts.follow_symlinks {
                                        return Err(Errno::Loop);
                                    }
                                    if opts.want_creat && opts.want_excl {
                                        return Err(Errno::Exist);
                                    }
                                    if symlink_hops == 0 {
                                        return Err(Errno::Loop);
                                    }
                                    symlink_hops -= 1;
                                    let _ = prepend_symlink_steps(
                                        &mut queue,
                                        &target,
                                        &mut ends_with_dot,
                                        &mut ends_with_dotdot,
                                    )?;
                                    trailing_slash = true;
                                    continue;
                                }
                                StepDirResult::BlockedReparse => {
                                    return Err(if !opts.follow_symlinks {
                                        Errno::Loop
                                    } else {
                                        Errno::NotCapable
                                    });
                                }
                                StepDirResult::NotDir => return Err(Errno::NotDir),
                                StepDirResult::NotFound => {
                                    return Err(if lexically_escapes {
                                        Errno::NotCapable
                                    } else {
                                        Errno::NoEnt
                                    });
                                }
                                StepDirResult::Err(e) => return Err(e),
                            }
                        }

                        // Final component: atomic handle-anchored file (or read-only dir) open/create.
                        let mut access = FILE_READ_ATTRIBUTES | SYNCHRONIZE;
                        if opts.open_read || !opts.open_write {
                            access |= FILE_GENERIC_READ;
                        }
                        if opts.open_write {
                            access |= FILE_GENERIC_WRITE;
                        }
                        let disposition = if opts.want_creat && opts.want_excl {
                            FILE_CREATE
                        } else if opts.want_creat {
                            FILE_OPEN_IF
                        } else {
                            FILE_OPEN
                        };
                        let opened_write_through =
                            (opts.fdflags & (fdflags::SYNC | fdflags::DSYNC)) != 0;
                        let mut create_options = FILE_OPEN_REPARSE_POINT;
                        if opts.want_creat || opts.want_trunc || opts.open_write {
                            create_options |= FILE_NON_DIRECTORY_FILE;
                        }
                        if opened_write_through {
                            create_options |= FILE_WRITE_THROUGH;
                        }

                        let handle = match nt_open_relative(
                            cur_dir,
                            &name,
                            access,
                            FILE_ATTRIBUTE_NORMAL,
                            disposition,
                            create_options,
                        ) {
                            Ok(h) => h,
                            Err(STATUS_FILE_IS_A_DIRECTORY) => {
                                // Could be a directory symlink or a genuine directory.
                                match backend.probe_leaf_reparse(cur_dir, &name) {
                                    ProbeLeafResult::RelativeSymlink(target) => {
                                        if opts.want_creat && opts.want_excl {
                                            return Err(Errno::Exist);
                                        }
                                        if !opts.follow_symlinks {
                                            return Err(Errno::Loop);
                                        }
                                        if symlink_hops == 0 {
                                            return Err(Errno::Loop);
                                        }
                                        symlink_hops -= 1;
                                        let target_slash = prepend_symlink_steps(
                                            &mut queue,
                                            &target,
                                            &mut ends_with_dot,
                                            &mut ends_with_dotdot,
                                        )?;
                                        if target_slash {
                                            trailing_slash = true;
                                        }
                                        continue;
                                    }
                                    ProbeLeafResult::BlockedReparse => {
                                        return Err(if !opts.follow_symlinks {
                                            Errno::Loop
                                        } else {
                                            Errno::NotCapable
                                        });
                                    }
                                    ProbeLeafResult::NotSymlink => return Err(Errno::IsDir),
                                    ProbeLeafResult::Err(e) => return Err(e),
                                }
                            }
                            Err(STATUS_ACCESS_DENIED) if opts.open_write || opts.want_creat => {
                                // `name` may be a read-only symlink whose target is writable (when
                                // following) or an existing directory (which maps to `Errno::IsDir`).
                                match backend.probe_leaf_reparse(cur_dir, &name) {
                                    ProbeLeafResult::RelativeSymlink(target) => {
                                        if opts.want_creat && opts.want_excl {
                                            return Err(Errno::Exist);
                                        }
                                        if !opts.follow_symlinks {
                                            return Err(Errno::Loop);
                                        }
                                        if symlink_hops == 0 {
                                            return Err(Errno::Loop);
                                        }
                                        symlink_hops -= 1;
                                        let target_slash = prepend_symlink_steps(
                                            &mut queue,
                                            &target,
                                            &mut ends_with_dot,
                                            &mut ends_with_dotdot,
                                        )?;
                                        if target_slash {
                                            trailing_slash = true;
                                        }
                                        continue;
                                    }
                                    ProbeLeafResult::BlockedReparse => {
                                        return Err(if !opts.follow_symlinks {
                                            Errno::Loop
                                        } else {
                                            Errno::NotCapable
                                        });
                                    }
                                    ProbeLeafResult::NotSymlink => {
                                        if let Ok(probe) = nt_open_relative(
                                            cur_dir,
                                            &name,
                                            FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                                            0,
                                            FILE_OPEN,
                                            FILE_OPEN_REPARSE_POINT,
                                        ) && let Ok(pinfo) = get_file_info(probe.raw())
                                            && (pinfo.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY)
                                                != 0
                                        {
                                            return Err(Errno::IsDir);
                                        }
                                        return Err(Errno::Acces);
                                    }
                                    ProbeLeafResult::Err(e) => return Err(e),
                                }
                            }
                            Err(STATUS_ACCESS_DENIED) if !opts.open_write && !opts.want_creat => {
                                // Opening a directory with `FILE_GENERIC_READ` may fail on strict ACLs;
                                // retry with directory-list access if it is a real directory.
                                match backend.open_dir_step(cur_dir, &name) {
                                    StepDirResult::Dir(h) => {
                                        return Ok(OpenedPath::Dir(OsDir { handle: h }));
                                    }
                                    StepDirResult::RelativeSymlink(target) => {
                                        if !opts.follow_symlinks {
                                            return Err(Errno::Loop);
                                        }
                                        if symlink_hops == 0 {
                                            return Err(Errno::Loop);
                                        }
                                        symlink_hops -= 1;
                                        let target_slash = prepend_symlink_steps(
                                            &mut queue,
                                            &target,
                                            &mut ends_with_dot,
                                            &mut ends_with_dotdot,
                                        )?;
                                        if target_slash {
                                            trailing_slash = true;
                                        }
                                        continue;
                                    }
                                    StepDirResult::BlockedReparse => {
                                        return Err(if !opts.follow_symlinks {
                                            Errno::Loop
                                        } else {
                                            Errno::NotCapable
                                        });
                                    }
                                    _ => return Err(Errno::Acces),
                                }
                            }
                            Err(STATUS_OBJECT_NAME_NOT_FOUND | STATUS_OBJECT_PATH_NOT_FOUND)
                                if lexically_escapes =>
                            {
                                return Err(Errno::NotCapable);
                            }
                            Err(status) => return Err(ntstatus_to_wasi(status)),
                        };

                        let info = get_file_info(handle.raw())?;
                        if (info.dw_file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                            match query_reparse_info(handle.raw())? {
                                ReparseInfo::Symlink {
                                    relative,
                                    target_utf8,
                                } => {
                                    drop(handle);
                                    if opts.want_creat && opts.want_excl {
                                        return Err(Errno::Exist);
                                    }
                                    if !opts.follow_symlinks {
                                        return Err(Errno::Loop);
                                    }
                                    if !relative {
                                        return Err(Errno::NotCapable);
                                    }
                                    if symlink_hops == 0 {
                                        return Err(Errno::Loop);
                                    }
                                    symlink_hops -= 1;
                                    let target = String::from_utf8_lossy(&target_utf8);
                                    let target_slash = prepend_symlink_steps(
                                        &mut queue,
                                        &target,
                                        &mut ends_with_dot,
                                        &mut ends_with_dotdot,
                                    )?;
                                    if target_slash {
                                        trailing_slash = true;
                                    }
                                    continue;
                                }
                                ReparseInfo::MountPoint | ReparseInfo::NameSurrogate => {
                                    return Err(if !opts.follow_symlinks {
                                        Errno::Loop
                                    } else {
                                        Errno::NotCapable
                                    });
                                }
                                ReparseInfo::NonSurrogate => {}
                            }
                        }

                        if (info.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                            if opts.want_trunc || opts.open_write || opts.want_creat {
                                return Err(Errno::IsDir);
                            }
                            return Ok(OpenedPath::Dir(OsDir { handle }));
                        }

                        let file = OsFile {
                            handle,
                            append: AtomicBool::new((opts.fdflags & fdflags::APPEND) != 0),
                            sync_write: AtomicBool::new(opened_write_through),
                            opened_write_through,
                        };
                        if opts.want_trunc {
                            file.set_len(0)?;
                        }
                        return Ok(OpenedPath::File(file));
                    }
                }
            }

            // Empty queue (e.g. `child/.`, `child/..`, or symlink resolving to a directory).
            if opts.want_creat && opts.want_excl {
                return Err(Errno::Exist);
            }
            if !opts.want_dir && (opts.want_creat || opts.want_trunc || opts.open_write) {
                return Err(Errno::IsDir);
            }
            if let Some(h) = dir_stack.pop() {
                Ok(OpenedPath::Dir(OsDir { handle: h }))
            } else {
                Ok(OpenedPath::Dir(self.reopen_self_dir()?))
            }
        }

        pub(crate) fn stat_path(
            &self,
            guest_path: &str,
            follow_symlinks: bool,
        ) -> Result<FileStat, Errno> {
            match self.open_confined_existing(
                guest_path,
                follow_symlinks,
                FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            )? {
                OpenedConfined::SelfDir => self.stat_self(),
                OpenedConfined::Dir { handle, info } => {
                    Ok(info_to_filestat(handle.raw(), &info, false))
                }
                OpenedConfined::Leaf {
                    handle,
                    info,
                    opened_reparse,
                } => Ok(info_to_filestat(handle.raw(), &info, opened_reparse)),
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
            match self.open_confined_existing(
                guest_path,
                follow_symlinks,
                FILE_WRITE_ATTRIBUTES | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            )? {
                OpenedConfined::SelfDir => {
                    self.set_times_self(atim_ns, mtim_ns, flags, deterministic_now_ns)
                }
                OpenedConfined::Dir { handle, .. } => {
                    let wr = reopen_handle_verified(
                        handle.raw(),
                        FILE_WRITE_ATTRIBUTES | SYNCHRONIZE,
                        FILE_DIRECTORY_FILE,
                    )?;
                    set_handle_times(wr.raw(), atim_ns, mtim_ns, flags, deterministic_now_ns)
                }
                OpenedConfined::Leaf { handle, .. } => {
                    set_handle_times(handle.raw(), atim_ns, mtim_ns, flags, deterministic_now_ns)
                }
            }
        }

        pub(crate) fn create_dir(&self, guest_path: &str) -> Result<(), Errno> {
            let backend = self.walk_backend();
            match walk_to_target_with(&backend, guest_path, false, false, false)? {
                WalkTarget::SelfDir | WalkTarget::ResolvedDir { .. } => Err(Errno::Exist),
                WalkTarget::Child {
                    dir_stack, leaf, ..
                } => {
                    let parent = dir_stack.last().map_or(self.handle.raw(), WinHandle::raw);
                    let _created = nt_open_relative(
                        parent,
                        &leaf,
                        FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                        FILE_ATTRIBUTE_DIRECTORY,
                        FILE_CREATE,
                        FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT,
                    )
                    .map_err(ntstatus_to_wasi)?;
                    Ok(())
                }
            }
        }

        pub(crate) fn remove_dir(&self, guest_path: &str) -> Result<(), Errno> {
            let backend = self.walk_backend();
            match walk_to_target_with(&backend, guest_path, false, false, false)? {
                WalkTarget::SelfDir
                | WalkTarget::ResolvedDir {
                    ends_with_dot: true,
                    ..
                } => Err(Errno::Inval),
                WalkTarget::ResolvedDir {
                    ends_with_dot: false,
                    ..
                } => Err(Errno::Busy),
                WalkTarget::Child {
                    dir_stack, leaf, ..
                } => {
                    let parent = dir_stack.last().map_or(self.handle.raw(), WinHandle::raw);
                    let h = nt_open_relative(
                        parent,
                        &leaf,
                        DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                        0,
                        FILE_OPEN,
                        FILE_OPEN_REPARSE_POINT,
                    )
                    .map_err(ntstatus_to_wasi)?;
                    let info = get_file_info(h.raw())?;
                    if (info.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
                        return Err(Errno::NotDir);
                    }
                    if (info.dw_file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0
                        && !matches!(query_reparse_info(h.raw())?, ReparseInfo::NonSurrogate)
                    {
                        return Err(Errno::NotDir);
                    }
                    delete_handle(h.raw())
                }
            }
        }

        pub(crate) fn unlink_file(&self, guest_path: &str) -> Result<(), Errno> {
            let backend = self.walk_backend();
            match walk_to_target_with(&backend, guest_path, false, false, false)? {
                WalkTarget::SelfDir | WalkTarget::ResolvedDir { .. } => Err(Errno::IsDir),
                WalkTarget::Child {
                    dir_stack,
                    leaf,
                    trailing_slash,
                } => {
                    let parent = dir_stack.last().map_or(self.handle.raw(), WinHandle::raw);
                    let h = nt_open_relative(
                        parent,
                        &leaf,
                        DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                        0,
                        FILE_OPEN,
                        FILE_OPEN_REPARSE_POINT,
                    )
                    .map_err(ntstatus_to_wasi)?;
                    let info = get_file_info(h.raw())?;
                    let is_dir = (info.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0;
                    let is_surrogate = (info.dw_file_attributes & FILE_ATTRIBUTE_REPARSE_POINT)
                        != 0
                        && !matches!(query_reparse_info(h.raw())?, ReparseInfo::NonSurrogate);
                    if trailing_slash {
                        return Err(if is_dir && !is_surrogate {
                            Errno::IsDir
                        } else {
                            Errno::NotDir
                        });
                    }
                    if is_dir && !is_surrogate {
                        return Err(Errno::IsDir);
                    }
                    delete_handle(h.raw())
                }
            }
        }

        pub(crate) fn rename_to(
            &self,
            old_path: &str,
            new_dir: &OsDir,
            new_path: &str,
        ) -> Result<(), Errno> {
            let old_backend = self.walk_backend();
            let (old_stack, old_leaf, old_trailing_slash) =
                match walk_to_target_with(&old_backend, old_path, false, false, false)? {
                    WalkTarget::SelfDir | WalkTarget::ResolvedDir { .. } => {
                        return Err(Errno::Busy);
                    }
                    WalkTarget::Child {
                        dir_stack,
                        leaf,
                        trailing_slash,
                    } => (dir_stack, leaf, trailing_slash),
                };
            let new_backend = new_dir.walk_backend();
            let (new_stack, new_leaf, new_trailing_slash) =
                match walk_to_target_with(&new_backend, new_path, false, false, false)? {
                    WalkTarget::SelfDir | WalkTarget::ResolvedDir { .. } => {
                        return Err(Errno::Busy);
                    }
                    WalkTarget::Child {
                        dir_stack,
                        leaf,
                        trailing_slash,
                    } => (dir_stack, leaf, trailing_slash),
                };

            let old_parent = old_stack.last().map_or(self.handle.raw(), WinHandle::raw);
            let new_parent = new_stack
                .last()
                .map_or(new_dir.handle.raw(), WinHandle::raw);

            let src_h = nt_open_relative(
                old_parent,
                &old_leaf,
                DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                0,
                FILE_OPEN,
                FILE_OPEN_REPARSE_POINT,
            )
            .map_err(ntstatus_to_wasi)?;
            if old_trailing_slash || new_trailing_slash {
                let info = get_file_info(src_h.raw())?;
                let is_real_dir = (info.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0
                    && ((info.dw_file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) == 0
                        || matches!(query_reparse_info(src_h.raw())?, ReparseInfo::NonSurrogate));
                if !is_real_dir {
                    return Err(Errno::NotDir);
                }
            }

            // Try `FileRenameInformationEx` with POSIX replace semantics first, anchored to
            // `new_parent` with single-component `new_leaf`.
            let (mut ex_buf, ex_len) = build_rename_or_link_buffer(
                FILE_RENAME_FLAG_REPLACE_IF_EXISTS | FILE_RENAME_FLAG_POSIX_SEMANTICS,
                new_parent,
                &new_leaf,
            )?;
            let mut iosb = IoStatusBlock {
                status_or_pointer: 0,
                information: 0,
            };
            let status = unsafe {
                NtSetInformationFile(
                    src_h.raw(),
                    &mut iosb,
                    ex_buf.as_mut_ptr().cast::<c_void>(),
                    ex_len,
                    NT_FILE_RENAME_INFORMATION_EX,
                )
            };
            if status >= 0 {
                return Ok(());
            }
            if matches!(
                status,
                STATUS_INVALID_INFO_CLASS | STATUS_INVALID_PARAMETER | STATUS_NOT_SUPPORTED
            ) {
                let (mut basic_buf, basic_len) =
                    build_rename_or_link_buffer(1, new_parent, &new_leaf)?;
                let mut iosb2 = IoStatusBlock {
                    status_or_pointer: 0,
                    information: 0,
                };
                let status2 = unsafe {
                    NtSetInformationFile(
                        src_h.raw(),
                        &mut iosb2,
                        basic_buf.as_mut_ptr().cast::<c_void>(),
                        basic_len,
                        NT_FILE_RENAME_INFORMATION,
                    )
                };
                if status2 >= 0 {
                    return Ok(());
                }
                return Err(ntstatus_to_wasi(status2));
            }
            Err(ntstatus_to_wasi(status))
        }

        pub(crate) fn link_to(
            &self,
            old_path: &str,
            follow_symlinks: bool,
            new_dir: &OsDir,
            new_path: &str,
        ) -> Result<(), Errno> {
            let src_h = match self.open_confined_existing(
                old_path,
                follow_symlinks,
                FILE_WRITE_ATTRIBUTES | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            )? {
                OpenedConfined::SelfDir | OpenedConfined::Dir { .. } => return Err(Errno::Perm),
                OpenedConfined::Leaf { handle, info, .. } => {
                    if (info.dw_file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                        return Err(Errno::Perm);
                    }
                    handle
                }
            };

            let new_backend = new_dir.walk_backend();
            let (new_stack, new_leaf) =
                match walk_to_target_with(&new_backend, new_path, false, false, false)? {
                    WalkTarget::SelfDir | WalkTarget::ResolvedDir { .. } => {
                        return Err(Errno::Exist);
                    }
                    WalkTarget::Child {
                        trailing_slash: true,
                        ..
                    } => return Err(Errno::NotDir),
                    WalkTarget::Child {
                        dir_stack, leaf, ..
                    } => (dir_stack, leaf),
                };
            let new_parent = new_stack
                .last()
                .map_or(new_dir.handle.raw(), WinHandle::raw);

            // `ReplaceIfExists = 0` so hard-linking onto an existing target fails with `Errno::Exist`.
            let (mut link_buf, link_len) = build_rename_or_link_buffer(0, new_parent, &new_leaf)?;
            let mut iosb = IoStatusBlock {
                status_or_pointer: 0,
                information: 0,
            };
            let status = unsafe {
                NtSetInformationFile(
                    src_h.raw(),
                    &mut iosb,
                    link_buf.as_mut_ptr().cast::<c_void>(),
                    link_len,
                    NT_FILE_LINK_INFORMATION,
                )
            };
            if status < 0 {
                return Err(ntstatus_to_wasi(status));
            }
            Ok(())
        }

        pub(crate) fn readlink(&self, guest_path: &str) -> Result<Vec<u8>, Errno> {
            let backend = self.walk_backend();
            match walk_to_target_with(&backend, guest_path, false, false, false)? {
                WalkTarget::SelfDir | WalkTarget::ResolvedDir { .. } => Err(Errno::Inval),
                WalkTarget::Child {
                    dir_stack,
                    leaf,
                    trailing_slash,
                } => {
                    if trailing_slash {
                        return Err(Errno::Inval);
                    }
                    let parent = dir_stack.last().map_or(self.handle.raw(), WinHandle::raw);
                    let h = nt_open_relative(
                        parent,
                        &leaf,
                        FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                        0,
                        FILE_OPEN,
                        FILE_OPEN_REPARSE_POINT,
                    )
                    .map_err(ntstatus_to_wasi)?;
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
            let backend = self.walk_backend();
            match walk_to_target_with(&backend, link_path, false, false, false)? {
                WalkTarget::SelfDir | WalkTarget::ResolvedDir { .. } => Err(Errno::Exist),
                WalkTarget::Child {
                    trailing_slash: true,
                    ..
                } => Err(Errno::NoEnt),
                WalkTarget::Child {
                    dir_stack, leaf, ..
                } => {
                    let is_dir_target =
                        target_resolves_to_dir_from_stack(&backend, &dir_stack, link_target);
                    let parent = dir_stack.last().map_or(self.handle.raw(), WinHandle::raw);

                    let target_u16: Vec<u16> = target_win.encode_utf16().collect();
                    let target_bytes = target_u16.len().checked_mul(2).ok_or(Errno::NameTooLong)?;
                    let target_bytes_u16 =
                        u16::try_from(target_bytes).map_err(|_| Errno::NameTooLong)?;
                    // REPARSE_DATA_BUFFER:
                    //   0..4:  ReparseTag (IO_REPARSE_TAG_SYMLINK)
                    //   4..6:  ReparseDataLength (12 + 2 * target_bytes)
                    //   6..8:  Reserved (0)
                    //   8..10: SubstituteNameOffset (0)
                    //  10..12: SubstituteNameLength (target_bytes)
                    //  12..14: PrintNameOffset (target_bytes)
                    //  14..16: PrintNameLength (target_bytes)
                    //  16..20: Flags (SYMLINK_FLAG_RELATIVE)
                    //  20..:   SubstituteName UTF-16LE + PrintName UTF-16LE
                    let payload_len = 12usize
                        .checked_add(target_bytes)
                        .and_then(|v| v.checked_add(target_bytes))
                        .ok_or(Errno::NameTooLong)?;
                    let payload_len_u16 =
                        u16::try_from(payload_len).map_err(|_| Errno::NameTooLong)?;
                    let total_len = 8usize.checked_add(payload_len).ok_or(Errno::NameTooLong)?;
                    if total_len > MAXIMUM_REPARSE_DATA_BUFFER_SIZE {
                        return Err(Errno::NameTooLong);
                    }
                    let mut rdb = vec![0u8; total_len];
                    rdb[0..4].copy_from_slice(&IO_REPARSE_TAG_SYMLINK.to_le_bytes());
                    rdb[4..6].copy_from_slice(&payload_len_u16.to_le_bytes());
                    rdb[8..10].copy_from_slice(&0u16.to_le_bytes());
                    rdb[10..12].copy_from_slice(&target_bytes_u16.to_le_bytes());
                    rdb[12..14].copy_from_slice(&target_bytes_u16.to_le_bytes());
                    rdb[14..16].copy_from_slice(&target_bytes_u16.to_le_bytes());
                    rdb[16..20].copy_from_slice(&SYMLINK_FLAG_RELATIVE.to_le_bytes());
                    let mut pos = 20usize;
                    for _ in 0..2 {
                        for &u in &target_u16 {
                            rdb[pos..pos + 2].copy_from_slice(&u.to_le_bytes());
                            pos += 2;
                        }
                    }

                    // Atomically create the placeholder entry relative to `parent`, attach the
                    // relative symlink reparse point, and remove the placeholder on failure.
                    let (attrs, create_opts) = if is_dir_target {
                        (
                            FILE_ATTRIBUTE_DIRECTORY,
                            FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT,
                        )
                    } else {
                        (
                            FILE_ATTRIBUTE_NORMAL,
                            FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT,
                        )
                    };
                    let placeholder = nt_open_relative(
                        parent,
                        &leaf,
                        FILE_WRITE_ATTRIBUTES | FILE_WRITE_DATA | DELETE | SYNCHRONIZE,
                        attrs,
                        FILE_CREATE,
                        create_opts,
                    )
                    .map_err(ntstatus_to_wasi)?;

                    let mut bytes_returned: u32 = 0;
                    let ok = unsafe {
                        DeviceIoControl(
                            placeholder.raw(),
                            FSCTL_SET_REPARSE_POINT,
                            rdb.as_mut_ptr().cast::<c_void>(),
                            rdb.len() as u32,
                            ptr::null_mut(),
                            0,
                            &mut bytes_returned,
                            ptr::null_mut(),
                        )
                    };
                    if ok == 0 {
                        let err = last_win32_err();
                        let _ = delete_handle(placeholder.raw());
                        return Err(win32_err_to_wasi(err));
                    }
                    Ok(())
                }
            }
        }
    }

    // =========================================================================
    // Handle-anchored incremental Windows directory streaming cursor
    // =========================================================================

    /// Bounded incremental Windows directory cursor backed by a reopened directory handle and
    /// `GetFileInformationByHandleEx(FileIdBothDirectoryInfo)` (with `FileFullDirectoryInfo`
    /// fallback). Never reconstructs pathnames and never materializes the full directory.
    pub(crate) struct OsDirCursor {
        handle: Option<WinHandle>,
        buf: Vec<u64>,
        buf_pos: usize,
        buf_valid: bool,
        eof: bool,
        use_full_info_fallback: bool,
    }

    // SAFETY: `OsDirCursor` exclusively owns its reopened directory handle and chunk buffer;
    // callers serialize access via `&mut self` / `Mutex`.
    unsafe impl Send for OsDirCursor {}

    impl OsDirCursor {
        fn close_handle(&mut self) {
            self.handle = None;
            self.buf_valid = false;
            self.buf_pos = 0;
            self.eof = true;
        }

        fn parse_entry_at(&self, offset: usize) -> Option<(u32, Option<DirEntryInfo>)> {
            let bytes: &[u8] = unsafe {
                std::slice::from_raw_parts(
                    self.buf.as_ptr().cast::<u8>(),
                    self.buf.len() * size_of::<u64>(),
                )
            };
            let (name_off, has_file_id) = if self.use_full_info_fallback {
                (offset_of!(FileFullDirInfo, file_name), false)
            } else {
                (offset_of!(FileIdBothDirInfo, file_name), true)
            };
            let end_hdr = offset.checked_add(name_off)?;
            if end_hdr > bytes.len() {
                return None;
            }
            let next_entry_offset = u32::from_le_bytes(bytes[offset..offset + 4].try_into().ok()?);
            let attrs = u32::from_le_bytes(bytes[offset + 0x38..offset + 0x3C].try_into().ok()?);
            let name_len =
                u32::from_le_bytes(bytes[offset + 0x3C..offset + 0x40].try_into().ok()?) as usize;
            let ea_size = u32::from_le_bytes(bytes[offset + 0x40..offset + 0x44].try_into().ok()?);
            let ino = if has_file_id {
                i64::from_le_bytes(bytes[offset + 0x60..offset + 0x68].try_into().ok()?) as u64
            } else {
                0
            };

            let name_start = offset + name_off;
            let name_end = name_start.checked_add(name_len)?;
            if name_end > bytes.len() || (name_len & 1) != 0 {
                return None;
            }
            let mut units = Vec::with_capacity(name_len / 2);
            let (pairs, _) = bytes[name_start..name_end].as_chunks::<2>();
            for &[lo, hi] in pairs {
                units.push(u16::from_le_bytes([lo, hi]));
            }
            let name = std::ffi::OsString::from_wide(&units)
                .to_string_lossy()
                .into_owned();
            if name == "." || name == ".." {
                return Some((next_entry_offset, None));
            }
            let filetype = if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
                && ea_size == IO_REPARSE_TAG_SYMLINK
            {
                FileType::SymbolicLink
            } else if (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                FileType::Directory
            } else {
                FileType::RegularFile
            };
            Some((
                next_entry_offset,
                Some(DirEntryInfo {
                    name: name.into_bytes(),
                    filetype,
                    ino,
                }),
            ))
        }

        pub(crate) fn read_dirent_batch(
            &mut self,
            max_entries: usize,
            max_bytes: usize,
        ) -> Result<(Vec<DirEntryInfo>, bool), Errno> {
            if self.eof {
                return Ok((Vec::new(), true));
            }
            let max_entries = max_entries.max(1);
            let max_bytes = max_bytes.max(1);
            if self.buf.is_empty() {
                self.buf.resize(4096 / size_of::<u64>(), 0);
            }
            let mut batch = Vec::new();
            let mut total_bytes = 0usize;

            loop {
                if !self.buf_valid {
                    let Some(h) = self.handle.as_ref() else {
                        self.eof = true;
                        return Ok((batch, true));
                    };
                    let info_class = if self.use_full_info_fallback {
                        FILE_FULL_DIRECTORY_INFO_CLASS
                    } else {
                        FILE_ID_BOTH_DIRECTORY_INFO_CLASS
                    };
                    let byte_cap = (self.buf.len() * size_of::<u64>()) as u32;
                    let ok = unsafe {
                        GetFileInformationByHandleEx(
                            h.raw(),
                            info_class,
                            self.buf.as_mut_ptr().cast::<c_void>(),
                            byte_cap,
                        )
                    };
                    if ok == 0 {
                        let err = last_win32_err();
                        if err == ERROR_NO_MORE_FILES || err == ERROR_HANDLE_EOF {
                            self.close_handle();
                            return Ok((batch, true));
                        }
                        if !self.use_full_info_fallback
                            && matches!(
                                err,
                                ERROR_INVALID_PARAMETER
                                    | ERROR_NOT_SUPPORTED
                                    | ERROR_INVALID_FUNCTION
                            )
                        {
                            self.use_full_info_fallback = true;
                            continue;
                        }
                        if matches!(err, ERROR_MORE_DATA | ERROR_INSUFFICIENT_BUFFER)
                            && self.buf.len() * size_of::<u64>() < 64 * 1024
                        {
                            self.buf.resize(self.buf.len() * 2, 0);
                            continue;
                        }
                        self.close_handle();
                        return Err(win32_err_to_wasi(err));
                    }
                    self.buf_pos = 0;
                    self.buf_valid = true;
                }

                let Some((next_off, maybe_entry)) = self.parse_entry_at(self.buf_pos) else {
                    self.buf_valid = false;
                    continue;
                };
                if next_off == 0 {
                    self.buf_valid = false;
                } else {
                    let next_pos = self.buf_pos.saturating_add(next_off as usize);
                    if next_pos >= self.buf.len() * size_of::<u64>() {
                        self.buf_valid = false;
                    } else {
                        self.buf_pos = next_pos;
                    }
                }

                let Some(entry) = maybe_entry else {
                    continue;
                };
                total_bytes = total_bytes.saturating_add(24usize.saturating_add(entry.name.len()));
                batch.push(entry);
                if batch.len() >= max_entries || total_bytes >= max_bytes {
                    return Ok((batch, false));
                }
            }
        }

        pub(crate) fn read_batch(
            &mut self,
            max_entries: usize,
            max_bytes: usize,
        ) -> Result<(Vec<DirReadEntry>, bool), Errno> {
            let (raw, eof) = self.read_dirent_batch(max_entries, max_bytes)?;
            let mapped = raw
                .into_iter()
                .map(|entry| DirReadEntry {
                    name: String::from_utf8_lossy(&entry.name).into_owned(),
                    filetype: entry.filetype,
                })
                .collect();
            Ok((mapped, eof))
        }
    }

    impl Drop for OsDirCursor {
        fn drop(&mut self) {
            self.close_handle();
        }
    }

    // =========================================================================
    // Regular file handle with atomic EOF append & dynamic SYNC/DSYNC flushing
    // =========================================================================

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

    /// Retained Win32/NT regular-file handle with `OVERLAPPED` positional I/O, atomic EOF append,
    /// and dynamic `SYNC`/`DSYNC` flush enforcement.
    #[derive(Debug)]
    pub(crate) struct OsFile {
        handle: WinHandle,
        append: AtomicBool,
        sync_write: AtomicBool,
        opened_write_through: bool,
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
            let chunk = buf.len().min(i32::MAX as usize) as u32;
            let mut nwritten: u32 = 0;
            // Per MSDN `WriteFile`, passing `OVERLAPPED { Offset: 0xFFFFFFFF, OffsetHigh: 0xFFFFFFFF }`
            // performs an atomic kernel-serialized write at true EOF without racing concurrent appenders.
            let mut append_ov = Overlapped {
                internal: 0,
                internal_high: 0,
                offset: 0xFFFF_FFFF,
                offset_high: 0xFFFF_FFFF,
                h_event: ptr::null_mut(),
            };
            let ov_ptr = if self.append.load(Ordering::Relaxed) {
                &mut append_ov as *mut Overlapped
            } else {
                ptr::null_mut()
            };
            let ok = unsafe {
                WriteFile(
                    self.handle.raw(),
                    buf.as_ptr().cast::<c_void>(),
                    chunk,
                    &mut nwritten,
                    ov_ptr,
                )
            };
            if ok == 0 {
                return Err(win32_err_to_wasi(last_win32_err()));
            }
            if self.sync_write.load(Ordering::Relaxed) && !self.opened_write_through {
                self.sync_all()?;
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
            if self.sync_write.load(Ordering::Relaxed) && !self.opened_write_through {
                self.sync_all()?;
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
                    FILE_END_OF_FILE_INFO_CLASS,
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
            let (new_append, new_sync) =
                validate_windows_fdflags_update(self.opened_write_through, new_flags)?;
            self.append.store(new_append, Ordering::Relaxed);
            self.sync_write.store(new_sync, Ordering::Relaxed);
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
    // Windows `poll_oneoff` stdio/handle readiness
    // (`PeekNamedPipe`, `NtQueryInformationFile(FilePipeLocalInformation)`,
    // `WaitForSingleObject`, `Sleep`)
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
            if ftype == FILE_TYPE_PIPE {
                let mut iosb = IoStatusBlock {
                    status_or_pointer: 0,
                    information: 0,
                };
                let mut pipe_info = FilePipeLocalInformation::default();
                let status = unsafe {
                    NtQueryInformationFile(
                        h,
                        &mut iosb,
                        std::ptr::addr_of_mut!(pipe_info).cast::<c_void>(),
                        size_of::<FilePipeLocalInformation>() as u32,
                        NT_FILE_PIPE_LOCAL_INFORMATION,
                    )
                };
                if status < 0 {
                    if matches!(
                        status,
                        STATUS_PIPE_BROKEN | STATUS_PIPE_CLOSING | STATUS_PIPE_DISCONNECTED
                    ) {
                        return Some(WinPollReady {
                            userdata: item.userdata,
                            error: Errno::Success,
                            event_type: poll::EVENTTYPE_FD_WRITE,
                            nbytes: 0,
                            flags: poll::EVENTRWFLAGS_FD_READWRITE_HANGUP,
                        });
                    }
                    return Some(WinPollReady {
                        userdata: item.userdata,
                        error: ntstatus_to_wasi(status),
                        event_type: poll::EVENTTYPE_FD_WRITE,
                        nbytes: 0,
                        flags: 0,
                    });
                }
                let (nbytes, flags) = classify_pipe_write_readiness(
                    pipe_info.named_pipe_state,
                    pipe_info.write_quota_available,
                )?;
                return Some(WinPollReady {
                    userdata: item.userdata,
                    error: Errno::Success,
                    event_type: poll::EVENTTYPE_FD_WRITE,
                    nbytes,
                    flags,
                });
            }
            return Some(WinPollReady {
                userdata: item.userdata,
                error: Errno::Success,
                event_type: poll::EVENTTYPE_FD_WRITE,
                nbytes: 64 * 1024u64,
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

    /// Polls Windows inherited stdio handles using `PeekNamedPipe`,
    /// `NtQueryInformationFile(FilePipeLocalInformation)`, `WaitForSingleObject`, and bounded
    /// `Sleep` backoff until at least one handle is ready or `timeout_ns` elapses.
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
    use std::collections::BTreeMap;

    fn to_u16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    // -------------------------------------------------------------------------
    // Pure-Rust in-memory mock filesystem exercising the exact handle-stack
    // Windows traversal engine (`walk_to_target_with`) on Linux & Windows!
    // -------------------------------------------------------------------------

    #[derive(Clone, Debug)]
    enum MockNode {
        Dir {
            case_sensitive: bool,
            entries: BTreeMap<String, usize>,
        },
        File,
        RelSymlink(String),
        AbsSymlink,
        MountPoint,
        AccessDenied,
    }

    struct MockFs {
        nodes: Vec<MockNode>,
    }

    impl MockFs {
        fn new(root_case_sensitive: bool) -> Self {
            Self {
                nodes: vec![MockNode::Dir {
                    case_sensitive: root_case_sensitive,
                    entries: BTreeMap::new(),
                }],
            }
        }

        fn add_dir(&mut self, parent: usize, name: &str, case_sensitive: bool) -> usize {
            let id = self.nodes.len();
            self.nodes.push(MockNode::Dir {
                case_sensitive,
                entries: BTreeMap::new(),
            });
            self.insert_entry(parent, name, id);
            id
        }

        fn add_file(&mut self, parent: usize, name: &str) -> usize {
            let id = self.nodes.len();
            self.nodes.push(MockNode::File);
            self.insert_entry(parent, name, id);
            id
        }

        fn add_rel_symlink(&mut self, parent: usize, name: &str, target: &str) -> usize {
            let id = self.nodes.len();
            self.nodes.push(MockNode::RelSymlink(target.to_owned()));
            self.insert_entry(parent, name, id);
            id
        }

        fn add_abs_symlink(&mut self, parent: usize, name: &str) -> usize {
            let id = self.nodes.len();
            self.nodes.push(MockNode::AbsSymlink);
            self.insert_entry(parent, name, id);
            id
        }

        fn add_mount_point(&mut self, parent: usize, name: &str) -> usize {
            let id = self.nodes.len();
            self.nodes.push(MockNode::MountPoint);
            self.insert_entry(parent, name, id);
            id
        }

        fn add_access_denied(&mut self, parent: usize, name: &str) -> usize {
            let id = self.nodes.len();
            self.nodes.push(MockNode::AccessDenied);
            self.insert_entry(parent, name, id);
            id
        }

        fn insert_entry(&mut self, parent: usize, name: &str, child_id: usize) {
            if let MockNode::Dir { entries, .. } = &mut self.nodes[parent] {
                entries.insert(name.to_owned(), child_id);
            } else {
                panic!("parent {parent} is not a directory");
            }
        }

        fn lookup(&self, parent: usize, name: &str) -> Option<usize> {
            let MockNode::Dir {
                case_sensitive,
                entries,
            } = &self.nodes[parent]
            else {
                return None;
            };
            if *case_sensitive {
                entries.get(name).copied()
            } else {
                entries
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(name))
                    .map(|(_, &v)| v)
            }
        }
    }

    impl WalkBackend for MockFs {
        type Handle = usize;
        type Borrowed<'a> = usize;

        fn borrow_root(&self) -> usize {
            0
        }

        fn borrow_owned(h: &usize) -> usize {
            *h
        }

        fn open_dir_step(&self, parent: usize, name: &str) -> StepDirResult<usize> {
            let Some(child) = self.lookup(parent, name) else {
                return StepDirResult::NotFound;
            };
            match &self.nodes[child] {
                MockNode::Dir { .. } => StepDirResult::Dir(child),
                MockNode::File => StepDirResult::NotDir,
                MockNode::RelSymlink(t) => StepDirResult::RelativeSymlink(t.clone()),
                MockNode::AbsSymlink | MockNode::MountPoint => StepDirResult::BlockedReparse,
                MockNode::AccessDenied => StepDirResult::Err(Errno::Acces),
            }
        }

        fn probe_leaf_reparse(&self, parent: usize, name: &str) -> ProbeLeafResult {
            let Some(child) = self.lookup(parent, name) else {
                return ProbeLeafResult::NotSymlink;
            };
            match &self.nodes[child] {
                MockNode::RelSymlink(t) => ProbeLeafResult::RelativeSymlink(t.clone()),
                MockNode::AbsSymlink | MockNode::MountPoint => ProbeLeafResult::BlockedReparse,
                MockNode::Dir { .. } | MockNode::File => ProbeLeafResult::NotSymlink,
                MockNode::AccessDenied => ProbeLeafResult::Err(Errno::Acces),
            }
        }
    }

    #[test]
    fn parses_relative_windows_guest_paths_without_cancelling_dotdot() {
        use WindowsPathComponent::{CurDir, Normal, ParentDir};

        let p = parse_windows_guest_path("sub/dir/file.txt").unwrap();
        assert_eq!(
            p.components,
            vec![
                Normal("sub".into()),
                Normal("dir".into()),
                Normal("file.txt".into()),
            ]
        );
        assert!(!p.trailing_slash);
        assert!(!p.ends_with_dot);
        assert!(!p.ends_with_dotdot);
        assert!(!p.lexically_escapes);
        assert!(!p.must_be_dir());

        let dot = parse_windows_guest_path(".").unwrap();
        assert!(dot.is_pure_self_dir());
        assert!(dot.ends_with_dot);
        assert!(dot.must_be_dir());

        // Finding 3 regression: `missing/../x` and `regular-file/../x` MUST NOT cancel `..`!
        let missing_dotdot = parse_windows_guest_path("missing/../x").unwrap();
        assert_eq!(
            missing_dotdot.components,
            vec![Normal("missing".into()), ParentDir, Normal("x".into())]
        );
        assert!(!missing_dotdot.lexically_escapes);

        let file_dotdot = parse_windows_guest_path("regular-file/../x").unwrap();
        assert_eq!(
            file_dotdot.components,
            vec![Normal("regular-file".into()), ParentDir, Normal("x".into())]
        );
        assert!(!file_dotdot.lexically_escapes);

        let nested = parse_windows_guest_path("./a/b/../c/./d/").unwrap();
        assert_eq!(
            nested.components,
            vec![
                CurDir,
                Normal("a".into()),
                Normal("b".into()),
                ParentDir,
                Normal("c".into()),
                CurDir,
                Normal("d".into()),
            ]
        );
        assert!(nested.trailing_slash);
        assert!(nested.must_be_dir());

        let child_dot = parse_windows_guest_path("child/.").unwrap();
        assert_eq!(child_dot.components, vec![Normal("child".into()), CurDir]);
        assert!(child_dot.ends_with_dot);
        assert!(child_dot.must_be_dir());

        let child_dotdot = parse_windows_guest_path("child/..").unwrap();
        assert!(!child_dotdot.is_pure_self_dir());
        assert_eq!(
            child_dotdot.components,
            vec![Normal("child".into()), ParentDir]
        );
        assert!(child_dotdot.ends_with_dotdot);
        assert!(child_dotdot.must_be_dir());

        // `sub/../../secret.txt` preserves raw components (in case `sub` is an in-sandbox symlink
        // to `a/b/c`) while flagging `lexically_escapes = true`.
        let deep_escape = parse_windows_guest_path("sub/../../secret.txt").unwrap();
        assert_eq!(
            deep_escape.components,
            vec![
                Normal("sub".into()),
                ParentDir,
                ParentDir,
                Normal("secret.txt".into()),
            ]
        );
        assert!(deep_escape.lexically_escapes);

        // Names merely starting with reserved prefixes (not exact stem) are allowed.
        assert_eq!(
            parse_windows_guest_path("console/nullify/com10.txt")
                .unwrap()
                .components,
            vec![
                Normal("console".into()),
                Normal("nullify".into()),
                Normal("com10.txt".into()),
            ]
        );
    }

    #[test]
    fn rejects_leading_dotdot_drive_prefixes_unc_and_extended_paths() {
        for escape in [
            "..",
            "../secret.txt",
            "./../secret.txt",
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
                parse_windows_guest_path(escape),
                Err(Errno::NotCapable),
                "must reject escape path `{escape}` with NotCapable"
            );
        }
    }

    #[test]
    fn rejects_nul_device_names_superscripts_ads_and_forbidden_ntfs_chars() {
        assert_eq!(parse_windows_guest_path(""), Err(Errno::NoEnt));

        for invalid in [
            "foo\0bar",
            "sub/file\0.txt",
            // Reserved DOS device names (plain, mixed case, with extension, trailing space/dot)
            "CON",
            "con",
            "sub/Con.txt",
            "CON .txt",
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
            // Finding 9 regression: superscript COM/LPT forms with mixed case, extensions, spaces
            "sub/COM\u{00B9}",
            "Com\u{00B9}",
            "com\u{00B2}.txt",
            "LPT\u{00B3}.log",
            "lpt\u{00B9} .bak",
            "Com\u{00B3}.. ",
            "Lpt\u{00B2}.tar.gz",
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
                parse_windows_guest_path(invalid),
                Err(Errno::Inval),
                "must reject hazardous Windows path `{invalid}` with Inval"
            );
        }
    }

    #[test]
    fn handle_stack_walk_enforces_missing_notdir_escapes_symlinks_and_case_sensitivity() {
        let mut fs = MockFs::new(true); // case-sensitive root!
        let sub = fs.add_dir(0, "sub", false);
        let a = fs.add_dir(0, "a", true);
        let b = fs.add_dir(a, "b", true);
        let c = fs.add_dir(b, "c", true);
        let _ = fs.add_file(a, "ok.txt");
        let _ = fs.add_file(0, "x");
        let _ = fs.add_file(0, "regular-file");

        // Distinct case-sensitive sibling directories under root: `Dir` vs `dir`
        let upper_dir = fs.add_dir(0, "Dir", true);
        let lower_dir = fs.add_dir(0, "dir", true);
        let _ = fs.add_file(upper_dir, "secret.txt");
        let _ = fs.add_file(lower_dir, "public.txt");

        // Symlinks & mount points
        let _ = fs.add_rel_symlink(0, "sym_deep", "a/b/c");
        let _ = fs.add_rel_symlink(0, "sym_escape", "../outside.txt");
        let _ = fs.add_rel_symlink(sub, "sym_sub_escape", "../../outside.txt");
        let _ = fs.add_rel_symlink(0, "sym_loop_a", "sym_loop_b");
        let _ = fs.add_rel_symlink(0, "sym_loop_b", "sym_loop_a");
        let _ = fs.add_abs_symlink(0, "sym_abs");
        let _ = fs.add_mount_point(0, "junction");
        let _ = fs.add_access_denied(0, "locked");
        let _ = c;

        // Finding 3: `missing/../x` -> NoEnt and `regular-file/../x` -> NotDir (even though `x` exists!)
        assert!(matches!(
            walk_to_target_with(&fs, "missing/../x", true, false, false),
            Err(Errno::NoEnt)
        ));
        assert!(matches!(
            walk_to_target_with(&fs, "regular-file/../x", true, false, false),
            Err(Errno::NotDir)
        ));
        assert!(matches!(
            walk_to_target_with(&fs, "missing/..", true, false, false),
            Err(Errno::NoEnt)
        ));
        assert!(matches!(
            walk_to_target_with(&fs, "regular-file/..", true, false, false),
            Err(Errno::NotDir)
        ));

        // Existing `sub/../x` walks `sub` then pops back to root -> leaf `x` under root.
        match walk_to_target_with(&fs, "sub/../x", true, false, false).unwrap() {
            WalkTarget::Child {
                dir_stack,
                leaf,
                trailing_slash,
            } => {
                assert!(dir_stack.is_empty());
                assert_eq!(leaf, "x");
                assert!(!trailing_slash);
            }
            _ => panic!("expected Child under root"),
        }
        // Trailing slash preserved when `descend_trailing_slash = false`.
        match walk_to_target_with(&fs, "sub/", false, false, false).unwrap() {
            WalkTarget::Child {
                dir_stack,
                leaf,
                trailing_slash,
            } => {
                assert!(dir_stack.is_empty());
                assert_eq!(leaf, "sub");
                assert!(trailing_slash);
            }
            _ => panic!("expected Child with trailing slash"),
        }
        // `sub/.` resolves to `sub` with `ends_with_dot == true`; `sub/..` resolves to root with `ends_with_dot == false`.
        match walk_to_target_with(&fs, "sub/.", false, false, false).unwrap() {
            WalkTarget::ResolvedDir { dir, ends_with_dot } => {
                assert_eq!(dir, Some(sub));
                assert!(ends_with_dot);
            }
            _ => panic!("expected ResolvedDir for sub/."),
        }
        match walk_to_target_with(&fs, "sub/..", false, false, false).unwrap() {
            WalkTarget::ResolvedDir { dir, ends_with_dot } => {
                assert_eq!(dir, None);
                assert!(!ends_with_dot);
            }
            _ => panic!("expected ResolvedDir for sub/.."),
        }
        // Access error propagation for intermediate dir and followed leaf.
        assert!(matches!(
            walk_to_target_with(&fs, "locked/child", true, false, false),
            Err(Errno::Acces)
        ));
        assert!(matches!(
            walk_to_target_with(&fs, "locked", true, false, false),
            Err(Errno::Acces)
        ));

        // `sub/../../secret.txt` pops past root -> NotCapable; `missing/../../secret.txt` -> NotCapable.
        assert!(matches!(
            walk_to_target_with(&fs, "sub/../../secret.txt", true, false, false),
            Err(Errno::NotCapable)
        ));
        assert!(matches!(
            walk_to_target_with(&fs, "missing/../../secret.txt", true, false, false),
            Err(Errno::NotCapable)
        ));

        // In-sandbox deep symlink `sym_deep -> a/b/c`: `sym_deep/../../ok.txt` stays inside `a`!
        match walk_to_target_with(&fs, "sym_deep/../../ok.txt", true, false, false).unwrap() {
            WalkTarget::Child {
                dir_stack, leaf, ..
            } => {
                assert_eq!(dir_stack, vec![a]);
                assert_eq!(leaf, "ok.txt");
            }
            _ => panic!("expected Child under `a`"),
        }

        // Escaping symlinks, absolute symlinks, mount points, and loops are all blocked.
        for blocked in [
            "sym_escape",
            "sub/sym_sub_escape",
            "sym_abs",
            "junction",
            "junction/child",
        ] {
            assert!(
                matches!(
                    walk_to_target_with(&fs, blocked, true, false, false),
                    Err(Errno::NotCapable)
                ),
                "must block `{blocked}` with NotCapable"
            );
        }
        assert!(matches!(
            walk_to_target_with(&fs, "sym_loop_a", true, false, false),
            Err(Errno::Loop)
        ));

        // Finding 2: distinct case-sensitive directories (`Dir` vs `dir`) resolve to distinct handles!
        match walk_to_target_with(&fs, "Dir/secret.txt", true, false, false).unwrap() {
            WalkTarget::Child {
                dir_stack, leaf, ..
            } => {
                assert_eq!(dir_stack, vec![upper_dir]);
                assert_eq!(leaf, "secret.txt");
            }
            _ => panic!("expected Child under `Dir`"),
        }
        match walk_to_target_with(&fs, "dir/public.txt", true, false, false).unwrap() {
            WalkTarget::Child {
                dir_stack, leaf, ..
            } => {
                assert_eq!(dir_stack, vec![lower_dir]);
                assert_eq!(leaf, "public.txt");
            }
            _ => panic!("expected Child under `dir`"),
        }
        assert!(matches!(
            walk_to_target_with(&fs, "DIR/secret.txt", true, false, false),
            Err(Errno::NoEnt)
        ));

        // Target directory check from stack handles relative `../Dir` inside `dir`.
        assert!(target_resolves_to_dir_from_stack(
            &fs,
            &[lower_dir],
            "../Dir"
        ));
        assert!(!target_resolves_to_dir_from_stack(
            &fs,
            &[lower_dir],
            "../../outside"
        ));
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
        for invalid in ["foo\0bar", "CON", "Com\u{00B9}.txt", "file.txt:ads"] {
            assert_eq!(validate_windows_symlink_target(invalid), Err(Errno::Inval));
        }
    }

    #[test]
    fn final_path_confinement_honors_case_sensitivity_and_component_boundaries() {
        let root = to_u16(r"\\?\C:\sandbox\jail");

        // Finding 2: case-sensitive mode MUST NOT fold distinct directories (`jail` vs `JAIL`).
        assert!(is_path_within_root_u16(
            &root,
            &to_u16(r"\\?\C:\sandbox\jail"),
            true
        ));
        assert!(is_path_within_root_u16(
            &root,
            &to_u16(r"\\?\C:\sandbox\jail\"),
            true
        ));
        assert!(is_path_within_root_u16(
            &root,
            &to_u16(r"\\?\C:\sandbox\jail\sub\ok.txt"),
            true
        ));
        assert!(
            !is_path_within_root_u16(&root, &to_u16(r"\\?\C:\sandbox\JAIL\secret.txt"), true),
            "case-sensitive check must distinguish sibling `JAIL` from `jail`"
        );
        assert!(
            !is_path_within_root_u16(&root, &to_u16(r"\\?\C:\SANDBOX\jail\secret.txt"), true),
            "case-sensitive check must distinguish ancestor `SANDBOX` from `sandbox`"
        );
        assert!(!is_path_within_root_u16(
            &root,
            &to_u16(r"\\?\C:\sandbox\jail2\secret.txt"),
            true
        ));

        // Explicitly case-insensitive mode allows ASCII case variance while rejecting siblings.
        assert!(is_path_within_root_u16(
            &root,
            &to_u16(r"\\?\c:\SANDBOX\jail\sub\ok.txt"),
            false
        ));
        assert!(!is_path_within_root_u16(
            &root,
            &to_u16(r"\\?\C:\sandbox\jail2\secret.txt"),
            false
        ));
        assert!(!is_path_within_root_u16(
            &root,
            &to_u16(r"\\?\C:\sandbox\secret.txt"),
            false
        ));
        assert!(!is_path_within_root_u16(
            &root,
            &to_u16(r"\\?\D:\sandbox\jail\ok.txt"),
            false
        ));

        // Drive root edge case (`\\?\C:\`)
        let drive_root = to_u16(r"\\?\C:\");
        assert!(is_path_within_root_u16(
            &drive_root,
            &to_u16(r"\\?\C:\"),
            true
        ));
        assert!(is_path_within_root_u16(
            &drive_root,
            &to_u16(r"\\?\C:\sub\file.txt"),
            true
        ));
        assert!(!is_path_within_root_u16(
            &drive_root,
            &to_u16(r"\\?\D:\sub\file.txt"),
            true
        ));
    }

    #[test]
    fn pipe_write_readiness_keeps_full_pipe_pending_and_reports_hangup() {
        // Finding 5: Connected pipe with available quota -> ready with exact quota.
        assert_eq!(
            classify_pipe_write_readiness(FILE_PIPE_CONNECTED_STATE, 4096),
            Some((4096, 0))
        );
        // Connected pipe with zero outbound quota (full pipe buffer!) -> MUST stay pending (`None`).
        assert_eq!(
            classify_pipe_write_readiness(FILE_PIPE_CONNECTED_STATE, 0),
            None
        );
        // Disconnected (1), Listening (2), Closing (4) -> hangup event.
        for closed_state in [1u32, 2, 4] {
            assert_eq!(
                classify_pipe_write_readiness(closed_state, 4096),
                Some((0, poll::EVENTRWFLAGS_FD_READWRITE_HANGUP))
            );
            assert_eq!(
                classify_pipe_write_readiness(closed_state, 0),
                Some((0, poll::EVENTRWFLAGS_FD_READWRITE_HANGUP))
            );
        }
    }

    #[test]
    fn fdflags_update_enforces_sync_dsync_and_rsync_contracts() {
        // Finding 8: Handle opened without write-through supports toggling SYNC/DSYNC dynamically.
        assert_eq!(
            validate_windows_fdflags_update(false, 0),
            Ok((false, false))
        );
        assert_eq!(
            validate_windows_fdflags_update(false, fdflags::APPEND),
            Ok((true, false))
        );
        assert_eq!(
            validate_windows_fdflags_update(false, fdflags::SYNC),
            Ok((false, true))
        );
        assert_eq!(
            validate_windows_fdflags_update(false, fdflags::DSYNC | fdflags::APPEND),
            Ok((true, true))
        );
        assert_eq!(
            validate_windows_fdflags_update(false, fdflags::RSYNC),
            Err(Errno::NotSup)
        );

        // Handle opened WITH write-through cannot clear SYNC/DSYNC dynamically.
        assert_eq!(
            validate_windows_fdflags_update(true, fdflags::SYNC),
            Ok((false, true))
        );
        assert_eq!(
            validate_windows_fdflags_update(true, fdflags::DSYNC | fdflags::APPEND),
            Ok((true, true))
        );
        assert_eq!(validate_windows_fdflags_update(true, 0), Err(Errno::NotSup));
        assert_eq!(
            validate_windows_fdflags_update(true, fdflags::APPEND),
            Err(Errno::NotSup)
        );
        assert_eq!(
            validate_windows_fdflags_update(true, fdflags::SYNC | fdflags::RSYNC),
            Err(Errno::NotSup)
        );
    }

    #[test]
    fn filetime_unix_ns_roundtrips_cleanly() {
        let ts = 1_700_000_123_456_789_100u64;
        let (lo, hi) = unix_ns_to_filetime(ts);
        assert_eq!(filetime_to_unix_ns(lo, hi), ts);
        assert_eq!(filetime_to_unix_ns(0, 0), 0);
    }
}
