//! Raw Win32 `kernel32`, `advapi32`, and `ntdll` virtual-memory, stack-limit, mitigation-policy,
//! Vectored Exception Handling, and hardened artifact-cache security/file-I/O bindings.
//!
//! Zero external dependencies: declares only the minimal Win32/NT FFI surface required by
//! `wtime-aot-host` on Windows.

/// `PROCESS_MITIGATION_USER_SHADOW_STACK_POLICY::EnableUserShadowStack` (bit 0).
#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
const ENABLE_USER_SHADOW_STACK_BIT: u32 = 1 << 0;

/// `PROCESS_MITIGATION_USER_SHADOW_STACK_POLICY::EnableUserShadowStackStrictMode` (bit 4).
#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
const ENABLE_USER_SHADOW_STACK_STRICT_MODE_BIT: u32 = 1 << 4;

/// Win32 `FILE_ATTRIBUTE_READONLY`.
pub(crate) const FILE_ATTRIBUTE_READONLY: u32 = 0x0000_0001;
/// Win32 `FILE_ATTRIBUTE_DIRECTORY`.
pub(crate) const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
/// Win32 `FILE_ATTRIBUTE_NORMAL`.
#[cfg(windows)]
pub(crate) const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
/// Win32 `FILE_ATTRIBUTE_REPARSE_POINT`.
pub(crate) const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
/// Win32 `INHERIT_ONLY_ACE` flag in `ACE_HEADER.AceFlags`.
pub(crate) const INHERIT_ONLY_ACE: u8 = 0x08;
/// Win32 `INHERITED_ACE` flag in `ACE_HEADER.AceFlags`.
pub(crate) const INHERITED_ACE: u8 = 0x10;

/// NTSTATUS `STATUS_INVALID_INFO_CLASS` (`0xC0000003`).
pub(crate) const STATUS_INVALID_INFO_CLASS: i32 = 0xC000_0003_u32 as i32;
/// NTSTATUS `STATUS_INVALID_PARAMETER` (`0xC000000D`).
pub(crate) const STATUS_INVALID_PARAMETER: i32 = 0xC000_000D_u32 as i32;
/// NTSTATUS `STATUS_ACCESS_DENIED` (`0xC0000022`).
pub(crate) const STATUS_ACCESS_DENIED: i32 = 0xC000_0022_u32 as i32;
/// NTSTATUS `STATUS_NOT_SUPPORTED` (`0xC00000BB`).
pub(crate) const STATUS_NOT_SUPPORTED: i32 = 0xC000_00BB_u32 as i32;

/// Platform-independent summary of a single Windows DACL Access Control Entry (ACE), enabling
/// deterministic unit testing of the cache ACL policy on both Unix and Windows hosts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AceSummary {
    /// `ACCESS_ALLOWED_ACE_TYPE` (`0x00`).
    AccessAllowed {
        flags: u8,
        mask: u32,
        is_owner_sid: bool,
    },
    /// `ACCESS_DENIED_ACE_TYPE` (`0x01`).
    AccessDenied {
        flags: u8,
        mask: u32,
        is_owner_sid: bool,
    },
    /// Any object, callback, compound, or unrecognized ACE type (fails closed).
    Other { ace_type: u8 },
}

/// Evaluates whether a Windows DACL enforces strict owner-only access (Windows equivalent of Unix
/// `0o700` private cache directories / owner-only cache artifacts).
///
/// Fails closed if:
/// - the DACL is missing or NULL (world-accessible to `Everyone`),
/// - `require_protected` is `true` and `SE_DACL_PROTECTED` is not set (allowing parent ACL
///   inheritance) or any ACE carries `INHERITED_ACE`,
/// - the DACL is empty,
/// - any `ACCESS_ALLOWED` ACE targets a SID other than the current user owner SID (including
///   inherit-only ACEs that would grant access to newly created child files),
/// - any `ACCESS_DENIED` or non-standard (`Other`) ACE is present, or
/// - the owner SID lacks an effective (non-`INHERIT_ONLY_ACE`) non-zero access mask.
pub(crate) fn evaluate_private_dacl(
    dacl_present: bool,
    dacl_protected: bool,
    aces: &[AceSummary],
    require_protected: bool,
) -> bool {
    if !dacl_present || (require_protected && !dacl_protected) || aces.is_empty() {
        return false;
    }
    let mut owner_has_effective_allow = false;
    for &ace in aces {
        match ace {
            AceSummary::AccessAllowed {
                flags,
                mask,
                is_owner_sid,
            } => {
                if !is_owner_sid {
                    return false;
                }
                if require_protected && (flags & INHERITED_ACE) != 0 {
                    return false;
                }
                if (flags & INHERIT_ONLY_ACE) == 0 && mask != 0 {
                    owner_has_effective_allow = true;
                }
            }
            AceSummary::AccessDenied { .. } | AceSummary::Other { .. } => {
                return false;
            }
        }
    }
    owner_has_effective_allow
}

/// Validates handle-queried Windows file metadata for a cached `.wtaot` artifact:
/// must be a regular non-reparse file with link count 1 and size within `[min_size, max_size]`.
pub(crate) const fn evaluate_windows_file_metadata(
    attrs: u32,
    num_links: u32,
    size: u64,
    min_size: u64,
    max_size: u64,
) -> bool {
    (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0
        && (attrs & FILE_ATTRIBUTE_REPARSE_POINT) == 0
        && num_links == 1
        && size >= min_size
        && size <= max_size
}

/// Validates a single relative leaf filename passed to handle-anchored `NtCreateFile` /
/// `NtSetInformationFile` inside the cache directory.
pub(crate) fn validate_windows_leaf_name(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." {
        return false;
    }
    !name
        .bytes()
        .any(|b| b < 0x20 || b == 0x7f || matches!(b, b'\\' | b'/' | b':'))
}

#[inline]
const fn is_win_sep(u: u16) -> bool {
    u == b'\\' as u16 || u == b'/' as u16
}

#[inline]
const fn is_ascii_alpha_u16(u: u16) -> bool {
    (u >= b'A' as u16 && u <= b'Z' as u16) || (u >= b'a' as u16 && u <= b'z' as u16)
}

#[inline]
fn starts_with_ascii_ignore_case_u16(slice: &[u16], prefix: &[u8]) -> bool {
    if slice.len() < prefix.len() {
        return false;
    }
    slice[..prefix.len()]
        .iter()
        .zip(prefix.iter())
        .all(|(&u, &b)| u <= 0x7f && (u as u8).eq_ignore_ascii_case(&b))
}

/// Validates a single UTF-16 Windows path component (must be non-empty, not `.` or `..`, and free
/// of separators, `:`, or ASCII control characters).
pub(crate) fn validate_windows_component_units(comp: &[u16]) -> bool {
    if comp.is_empty()
        || (comp.len() == 1 && comp[0] == b'.' as u16)
        || (comp.len() == 2 && comp[0] == b'.' as u16 && comp[1] == b'.' as u16)
    {
        return false;
    }
    !comp
        .iter()
        .any(|&u| u < 0x20 || u == 0x7f || is_win_sep(u) || u == b':' as u16)
}

/// Computes the length (in UTF-16 code units) of an absolute Windows root directory prefix
/// (including its required trailing separator), returning `None` for relative paths or bare
/// non-directory volume device paths like `\\?\Volume{GUID}` without a trailing backslash.
///
/// Supported roots:
/// - Extended/device drive root: `\\?\C:\`, `\\.\C:\`
/// - Extended/device Volume GUID root: `\\?\Volume{GUID}\`, `\\.\Volume{GUID}\`
/// - Extended UNC share root: `\\?\UNC\server\share\`
/// - Standard drive root: `C:\`, `C:/`
/// - Standard UNC share root: `\\server\share\`
pub(crate) fn windows_root_prefix_len(units: &[u16]) -> Option<usize> {
    if units.len() >= 4
        && is_win_sep(units[0])
        && is_win_sep(units[1])
        && (units[2] == b'?' as u16 || units[2] == b'.' as u16)
        && is_win_sep(units[3])
    {
        let rest = &units[4..];
        // `\\?\C:\` or `\\.\C:\`
        if rest.len() >= 3
            && is_ascii_alpha_u16(rest[0])
            && rest[1] == b':' as u16
            && is_win_sep(rest[2])
        {
            return Some(7);
        }
        // `\\?\Volume{GUID}\` or `\\.\Volume{GUID}\`
        if starts_with_ascii_ignore_case_u16(rest, b"volume{") {
            let mut i = 7; // after "volume{"
            while i < rest.len() && rest[i] != b'}' as u16 && !is_win_sep(rest[i]) {
                i += 1;
            }
            if i > 7 && i + 1 < rest.len() && rest[i] == b'}' as u16 && is_win_sep(rest[i + 1]) {
                return Some(4 + i + 2);
            }
            return None;
        }
        // `\\?\UNC\server\share\`
        if starts_with_ascii_ignore_case_u16(rest, b"unc") && rest.len() > 3 && is_win_sep(rest[3])
        {
            let mut i = 4;
            let server_start = i;
            while i < rest.len() && !is_win_sep(rest[i]) {
                i += 1;
            }
            if i > server_start && i < rest.len() && is_win_sep(rest[i]) {
                i += 1;
                let share_start = i;
                while i < rest.len() && !is_win_sep(rest[i]) {
                    i += 1;
                }
                if i > share_start && i < rest.len() && is_win_sep(rest[i]) {
                    return Some(4 + i + 1);
                }
            }
            return None;
        }
        return None;
    }

    // Standard drive root: `C:\` or `C:/`
    if units.len() >= 3
        && is_ascii_alpha_u16(units[0])
        && units[1] == b':' as u16
        && is_win_sep(units[2])
    {
        return Some(3);
    }

    // Standard UNC share root: `\\server\share\`
    if units.len() >= 2 && is_win_sep(units[0]) && is_win_sep(units[1]) {
        let mut i = 2;
        while i < units.len() && !is_win_sep(units[i]) {
            i += 1;
        }
        if i > 2 && i < units.len() && is_win_sep(units[i]) {
            i += 1;
            let share_start = i;
            while i < units.len() && !is_win_sep(units[i]) {
                i += 1;
            }
            if i > share_start && i < units.len() && is_win_sep(units[i]) {
                return Some(i + 1);
            }
        }
    }

    None
}

/// Returns `true` if any component in `units` is `..`, so parent traversal components can be
/// rejected before any lexical path expansion (e.g. `GetFullPathNameW`).
pub(crate) fn windows_path_has_parent_traversal(units: &[u16]) -> bool {
    let start = windows_root_prefix_len(units).unwrap_or(0);
    units[start..]
        .split(|&u| is_win_sep(u))
        .any(|seg| seg.len() == 2 && seg[0] == b'.' as u16 && seg[1] == b'.' as u16)
}

/// Splits an absolute Windows UTF-16 path into `(root_dir_units, relative_components)` for
/// handle-relative component-by-component directory traversal without following ancestor reparse
/// points.
///
/// Rejects empty/NUL inputs, relative paths, bare non-directory volume device paths
/// (`\\?\Volume{GUID}` without a trailing backslash), `..` traversal components, and components
/// containing `:` (alternate data streams) or ASCII control characters.
pub(crate) fn split_windows_absolute_path_units(
    units: &[u16],
) -> std::result::Result<(Vec<u16>, Vec<Vec<u16>>), &'static str> {
    if units.is_empty() {
        return Err("artifact cache directory path must not be empty");
    }
    if units.contains(&0) {
        return Err("artifact cache directory path contains NUL character");
    }

    // Allow bare UNC root `\\server\share` or `\\?\UNC\server\share` by normalizing it to its
    // root directory spelling with trailing `\`.
    let owned_with_slash: Vec<u16>;
    let effective = if let Some(root_len) = windows_root_prefix_len(units) {
        let _ = root_len;
        units
    } else {
        let mut candidate = units.to_vec();
        candidate.push(b'\\' as u16);
        let is_bare_unc = windows_root_prefix_len(&candidate) == Some(candidate.len())
            && !(units.len() >= 4
                && is_win_sep(units[0])
                && is_win_sep(units[1])
                && (units[2] == b'?' as u16 || units[2] == b'.' as u16)
                && is_win_sep(units[3])
                && starts_with_ascii_ignore_case_u16(&units[4..], b"volume{"));
        if is_bare_unc {
            owned_with_slash = candidate;
            &owned_with_slash
        } else {
            return Err("artifact cache directory path must have a valid Windows root directory");
        }
    };

    let root_len = windows_root_prefix_len(effective)
        .ok_or("artifact cache directory path must have a valid Windows root directory")?;
    let root = effective[..root_len].to_vec();
    let mut components = Vec::new();
    for seg in effective[root_len..].split(|&u| is_win_sep(u)) {
        if seg.is_empty() || (seg.len() == 1 && seg[0] == b'.' as u16) {
            continue;
        }
        if seg.len() == 2 && seg[0] == b'.' as u16 && seg[1] == b'.' as u16 {
            return Err("artifact cache directory path must not contain '..' components");
        }
        if !validate_windows_component_units(seg) {
            return Err("artifact cache directory path contains an invalid component");
        }
        components.push(seg.to_vec());
    }
    Ok((root, components))
}

/// Normalizes a Windows cache directory UTF-16 path by rejecting empty/NUL inputs and stripping
/// trailing `\` / `/` separators and terminal `\.` / `/.` components while preserving drive roots
/// (`C:\`), extended-length drive roots (`\\?\C:\`), volume GUID roots (`\\?\Volume{GUID}\`),
/// UNC share roots (`\\server\share\`, `\\?\UNC\server\share\`), and standalone `.` or `\`.
///
/// This prevents trailing-slash and terminal-dot aliases (e.g. `C:\tmp\junction\` or
/// `C:\tmp\junction\.`) from bypassing `FILE_FLAG_OPEN_REPARSE_POINT`, while keeping required
/// root separators intact so volume GUID roots are never degraded into bare volume device paths.
pub(crate) fn normalize_windows_cache_dir_units(
    units: &[u16],
) -> std::result::Result<Vec<u16>, &'static str> {
    if units.is_empty() {
        return Err("artifact cache directory path must not be empty");
    }
    if units.contains(&0) {
        return Err("artifact cache directory path contains NUL character");
    }

    let min_len = if let Some(root_len) = windows_root_prefix_len(units) {
        root_len
    } else if units.len() >= 2 && is_win_sep(units[0]) && is_win_sep(units[1]) {
        // Bare UNC or extended-device prefix without a trailing separator (e.g. `\\server\share`
        // or `\\?\Volume{GUID}`): do not strip into the prefix itself.
        units.len()
    } else {
        1
    };

    let mut cur = units;
    loop {
        let prev_len = cur.len();
        while cur.len() > min_len && is_win_sep(cur[cur.len() - 1]) {
            cur = &cur[..cur.len() - 1];
        }
        if cur.len() >= 2 && cur[cur.len() - 1] == b'.' as u16 && is_win_sep(cur[cur.len() - 2]) {
            if cur.len() - 2 >= min_len {
                cur = &cur[..cur.len() - 2];
            } else if cur.len() - 1 == min_len {
                cur = &cur[..min_len];
            }
        }
        if cur.len() == prev_len {
            break;
        }
    }

    Ok(cur.to_vec())
}

/// Rename strategy attempted by [`rename_handle_relative_atomic`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RenameAttemptKind {
    /// `FileRenameInformationEx` with `REPLACE_IF_EXISTS | POSIX_SEMANTICS | IGNORE_READONLY_ATTRIBUTE`.
    ExPosixIgnoreReadonly,
    /// `FileRenameInformationEx` with `REPLACE_IF_EXISTS | POSIX_SEMANTICS`.
    ExPosix,
    /// Legacy `FileRenameInformation` with `ReplaceIfExists = TRUE`.
    LegacyReplace,
}

/// Next action decided for a single Windows handle-relative atomic rename attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RenameStepDecision {
    /// Rename succeeded atomically.
    Succeeded,
    /// Volume does not support this rename info class / flag combination; advance to the next
    /// fallback attempt. When `clear_source_readonly` is `true`, clear `FILE_ATTRIBUTE_READONLY`
    /// on the staged temp file first so subsequent legacy replacements do not hit read-only errors
    /// (the protected owner-only DACL still prevents other users from modifying the entry).
    TryNextFallback { clear_source_readonly: bool },
    /// Volume lacks `IGNORE_READONLY_ATTRIBUTE` and hit `STATUS_ACCESS_DENIED` on an existing
    /// read-only destination. Open the destination handle-relatively, verify it is a non-reparse,
    /// non-directory, single-link, owner-owned read-only file, clear `FILE_ATTRIBUTE_READONLY`,
    /// close the destination handle, and retry this rename attempt once.
    ClearVerifiedTargetReadonlyAndRetry,
    /// Unrecoverable error; propagate the `NTSTATUS` failure to the caller.
    Failed,
}

/// Pure decision function for Windows atomic rename fallback and read-only destination recovery.
pub(crate) const fn decide_rename_step(
    kind: RenameAttemptKind,
    status: i32,
    already_cleared_target: bool,
) -> RenameStepDecision {
    if status >= 0 {
        return RenameStepDecision::Succeeded;
    }
    if matches!(
        status,
        STATUS_INVALID_INFO_CLASS | STATUS_INVALID_PARAMETER | STATUS_NOT_SUPPORTED
    ) {
        return match kind {
            RenameAttemptKind::ExPosixIgnoreReadonly => RenameStepDecision::TryNextFallback {
                clear_source_readonly: true,
            },
            RenameAttemptKind::ExPosix => RenameStepDecision::TryNextFallback {
                clear_source_readonly: false,
            },
            RenameAttemptKind::LegacyReplace => RenameStepDecision::Failed,
        };
    }
    if status == STATUS_ACCESS_DENIED
        && !already_cleared_target
        && matches!(
            kind,
            RenameAttemptKind::ExPosix | RenameAttemptKind::LegacyReplace
        )
    {
        return RenameStepDecision::ClearVerifiedTargetReadonlyAndRetry;
    }
    RenameStepDecision::Failed
}

/// Parses `PROCESS_MITIGATION_USER_SHADOW_STACK_POLICY.Flags` and returns `true` when
/// hardware-enforced CET user-mode shadow stacks are active (`EnableUserShadowStack == 1`).
#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
#[inline]
pub(crate) const fn parse_user_shadow_stack_policy(flags: u32) -> bool {
    (flags & ENABLE_USER_SHADOW_STACK_BIT) != 0
}

/// Parses `PROCESS_MITIGATION_USER_SHADOW_STACK_POLICY.Flags` and returns `true` when both
/// `EnableUserShadowStack` (bit 0) and `EnableUserShadowStackStrictMode` (bit 4) are active.
#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
#[inline]
pub(crate) const fn parse_user_shadow_stack_strict_mode(flags: u32) -> bool {
    let required = ENABLE_USER_SHADOW_STACK_BIT | ENABLE_USER_SHADOW_STACK_STRICT_MODE_BIT;
    (flags & required) == required
}

#[cfg(windows)]
pub(crate) use imp::*;

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::mem::{offset_of, size_of};

    pub(crate) const MEM_COMMIT: u32 = 0x0000_1000;
    pub(crate) const MEM_RESERVE: u32 = 0x0000_2000;
    pub(crate) const MEM_DECOMMIT: u32 = 0x0000_4000;
    pub(crate) const MEM_RELEASE: u32 = 0x0000_8000;

    pub(crate) const PAGE_NOACCESS: u32 = 0x01;
    pub(crate) const PAGE_READONLY: u32 = 0x02;
    pub(crate) const PAGE_READWRITE: u32 = 0x04;
    pub(crate) const PAGE_EXECUTE: u32 = 0x10;
    pub(crate) const PAGE_EXECUTE_READ: u32 = 0x20;

    /// `PROCESS_MITIGATION_POLICY::ProcessUserShadowStackPolicy` (`winnt.h` = 15).
    #[cfg(target_arch = "x86_64")]
    pub(crate) const PROCESS_USER_SHADOW_STACK_POLICY: i32 = 15;

    /// `FIBER_FLAG_FLOAT_SWITCH` (`winbase.h` = 1): save/restore x87 FPU and XMM/SSE state
    /// across Win32 `SwitchToFiber` transitions.
    #[cfg(target_arch = "x86_64")]
    pub(crate) const FIBER_FLAG_FLOAT_SWITCH: u32 = 0x1;

    /// `DYNAMIC_EH_CONTINUATION_TARGET_ADD` (`winnt.h` = 1).
    #[cfg(target_arch = "x86_64")]
    const DYNAMIC_EH_CONTINUATION_TARGET_ADD: usize = 1;

    #[cfg(target_arch = "x86_64")]
    #[repr(C)]
    struct ProcessDynamicEhContinuationTarget {
        target_address: usize,
        flags: usize,
    }

    #[cfg(target_arch = "x86_64")]
    const _: () = {
        assert!(size_of::<ProcessDynamicEhContinuationTarget>() == 16);
        assert!(offset_of!(ProcessDynamicEhContinuationTarget, flags) == 8);
    };

    #[cfg(target_arch = "x86_64")]
    type SetProcessDynamicEhContinuationTargetsFn = unsafe extern "system" fn(
        h_process: *mut c_void,
        number_of_targets: u16,
        targets: *mut ProcessDynamicEhContinuationTarget,
    ) -> i32;

    #[cfg(target_arch = "x86_64")]
    pub(crate) const EXCEPTION_ACCESS_VIOLATION: u32 = 0xC000_0005;
    #[cfg(target_arch = "x86_64")]
    pub(crate) const EXCEPTION_ILLEGAL_INSTRUCTION: u32 = 0xC000_001D;
    #[cfg(target_arch = "x86_64")]
    pub(crate) const EXCEPTION_INT_DIVIDE_BY_ZERO: u32 = 0xC000_0094;
    #[cfg(target_arch = "x86_64")]
    pub(crate) const EXCEPTION_INT_OVERFLOW: u32 = 0xC000_0095;
    #[cfg(target_arch = "x86_64")]
    pub(crate) const EXCEPTION_STACK_OVERFLOW: u32 = 0xC000_00FD;

    #[cfg(target_arch = "x86_64")]
    pub(crate) const EXCEPTION_CONTINUE_EXECUTION: i32 = -1;
    #[cfg(target_arch = "x86_64")]
    pub(crate) const EXCEPTION_CONTINUE_SEARCH: i32 = 0;

    #[cfg(target_arch = "x86_64")]
    #[repr(C)]
    pub(crate) struct ProcessMitigationUserShadowStackPolicy {
        pub(crate) flags: u32,
    }

    #[cfg(target_arch = "x86_64")]
    const _: () = {
        assert!(size_of::<ProcessMitigationUserShadowStackPolicy>() == 4);
    };

    #[repr(C)]
    pub(crate) struct SystemInfo {
        pub(crate) dw_oem_id: u32,
        pub(crate) dw_page_size: u32,
        pub(crate) lp_minimum_application_address: *mut c_void,
        pub(crate) lp_maximum_application_address: *mut c_void,
        pub(crate) dw_active_processor_mask: usize,
        pub(crate) dw_number_of_processors: u32,
        pub(crate) dw_processor_type: u32,
        pub(crate) dw_allocation_granularity: u32,
        pub(crate) w_processor_level: u16,
        pub(crate) w_processor_revision: u16,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(size_of::<SystemInfo>() == 48);
        assert!(offset_of!(SystemInfo, dw_page_size) == 4);
    };

    #[cfg(target_arch = "x86_64")]
    #[repr(C)]
    pub(crate) struct ExceptionRecord {
        pub(crate) exception_code: u32,
        pub(crate) exception_flags: u32,
        pub(crate) exception_record: *mut ExceptionRecord,
        pub(crate) exception_address: *mut c_void,
        pub(crate) number_parameters: u32,
        pub(crate) exception_information: [usize; 15],
    }

    #[cfg(target_arch = "x86_64")]
    const _: () = {
        assert!(size_of::<ExceptionRecord>() == 152);
        assert!(offset_of!(ExceptionRecord, number_parameters) == 24);
        assert!(offset_of!(ExceptionRecord, exception_information) == 32);
    };

    #[cfg(target_arch = "x86_64")]
    #[repr(C, align(16))]
    #[derive(Clone, Copy)]
    pub(crate) struct M128A {
        pub(crate) low: u64,
        pub(crate) high: i64,
    }

    /// Windows x86-64 `CONTEXT` structure matching `winnt.h` (`_AMD64_`).
    #[cfg(target_arch = "x86_64")]
    #[repr(C, align(16))]
    #[derive(Clone, Copy)]
    pub(crate) struct Context {
        pub(crate) p1_home: u64,
        pub(crate) p2_home: u64,
        pub(crate) p3_home: u64,
        pub(crate) p4_home: u64,
        pub(crate) p5_home: u64,
        pub(crate) p6_home: u64,
        pub(crate) context_flags: u32,
        pub(crate) mx_csr: u32,
        pub(crate) seg_cs: u16,
        pub(crate) seg_ds: u16,
        pub(crate) seg_es: u16,
        pub(crate) seg_fs: u16,
        pub(crate) seg_gs: u16,
        pub(crate) seg_ss: u16,
        pub(crate) eflags: u32,
        pub(crate) dr0: u64,
        pub(crate) dr1: u64,
        pub(crate) dr2: u64,
        pub(crate) dr3: u64,
        pub(crate) dr6: u64,
        pub(crate) dr7: u64,
        pub(crate) rax: u64,
        pub(crate) rcx: u64,
        pub(crate) rdx: u64,
        pub(crate) rbx: u64,
        pub(crate) rsp: u64,
        pub(crate) rbp: u64,
        pub(crate) rsi: u64,
        pub(crate) rdi: u64,
        pub(crate) r8: u64,
        pub(crate) r9: u64,
        pub(crate) r10: u64,
        pub(crate) r11: u64,
        pub(crate) r12: u64,
        pub(crate) r13: u64,
        pub(crate) r14: u64,
        pub(crate) r15: u64,
        pub(crate) rip: u64,
        pub(crate) flt_save: [M128A; 32],
        pub(crate) vector_register: [M128A; 26],
        pub(crate) vector_control: u64,
        pub(crate) debug_control: u64,
        pub(crate) last_branch_to_rip: u64,
        pub(crate) last_branch_from_rip: u64,
        pub(crate) last_exception_to_rip: u64,
        pub(crate) last_exception_from_rip: u64,
    }

    #[cfg(target_arch = "x86_64")]
    const _: () = {
        assert!(size_of::<Context>() == 0x4D0);
        assert!(offset_of!(Context, rax) == 0x78);
        assert!(offset_of!(Context, rcx) == 0x80);
        assert!(offset_of!(Context, rdx) == 0x88);
        assert!(offset_of!(Context, rsp) == 0x98);
        assert!(offset_of!(Context, rip) == 0xF8);
    };

    #[cfg(target_arch = "x86_64")]
    #[repr(C)]
    pub(crate) struct ExceptionPointers {
        pub(crate) exception_record: *mut ExceptionRecord,
        pub(crate) context_record: *mut Context,
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) type VectoredExceptionHandler =
        unsafe extern "system" fn(exception_info: *mut ExceptionPointers) -> i32;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub(crate) fn VirtualAlloc(
            lp_address: *mut c_void,
            dw_size: usize,
            fl_allocation_type: u32,
            fl_protect: u32,
        ) -> *mut c_void;

        pub(crate) fn VirtualProtect(
            lp_address: *mut c_void,
            dw_size: usize,
            fl_new_protect: u32,
            lpfl_old_protect: *mut u32,
        ) -> i32;

        pub(crate) fn VirtualFree(
            lp_address: *mut c_void,
            dw_size: usize,
            dw_free_type: u32,
        ) -> i32;

        pub(crate) fn GetSystemInfo(lp_system_info: *mut SystemInfo);

        pub(crate) fn GetCurrentThreadStackLimits(low_limit: *mut usize, high_limit: *mut usize);

        pub(crate) fn SetThreadStackGuarantee(stack_size_in_bytes: *mut u32) -> i32;

        pub(crate) fn GetCurrentProcess() -> *mut c_void;

        fn CloseHandle(h_object: *mut c_void) -> i32;

        fn LocalFree(h_mem: *mut c_void) -> *mut c_void;

        fn GetLastError() -> u32;

        #[cfg(test)]
        fn CreateDirectoryW(
            lp_path_name: *const u16,
            lp_security_attributes: *const SecurityAttributes,
        ) -> i32;

        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut c_void,
        ) -> *mut c_void;

        fn GetFullPathNameW(
            lp_file_name: *const u16,
            n_buffer_length: u32,
            lp_buffer: *mut u16,
            lp_file_part: *mut *mut u16,
        ) -> u32;

        fn WriteFile(
            h_file: *mut c_void,
            lp_buffer: *const c_void,
            n_number_of_bytes_to_write: u32,
            lp_number_of_bytes_written: *mut u32,
            lp_overlapped: *mut c_void,
        ) -> i32;

        fn FlushFileBuffers(h_file: *mut c_void) -> i32;

        fn GetFileInformationByHandle(
            h_file: *mut c_void,
            lp_file_information: *mut ByHandleFileInformation,
        ) -> i32;

        fn SetFileInformationByHandle(
            h_file: *mut c_void,
            file_information_class: i32,
            lp_file_information: *const c_void,
            dw_buffer_size: u32,
        ) -> i32;

        #[cfg(target_arch = "x86_64")]
        pub(crate) fn GetProcessMitigationPolicy(
            h_process: *mut c_void,
            mitigation_policy: i32,
            lp_buffer: *mut c_void,
            dw_length: usize,
        ) -> i32;

        #[cfg(target_arch = "x86_64")]
        pub(crate) fn GetModuleHandleA(lp_module_name: *const std::ffi::c_char) -> *mut c_void;

        #[cfg(target_arch = "x86_64")]
        pub(crate) fn GetProcAddress(
            h_module: *mut c_void,
            lp_proc_name: *const std::ffi::c_char,
        ) -> *mut c_void;

        #[cfg(target_arch = "x86_64")]
        pub(crate) fn ConvertThreadToFiberEx(
            lp_parameter: *mut c_void,
            dw_flags: u32,
        ) -> *mut c_void;

        #[cfg(target_arch = "x86_64")]
        pub(crate) fn ConvertFiberToThread() -> i32;

        #[cfg(target_arch = "x86_64")]
        pub(crate) fn CreateFiberEx(
            dw_stack_commit_size: usize,
            dw_stack_reserve_size: usize,
            dw_flags: u32,
            lp_start_address: unsafe extern "system" fn(*mut c_void),
            lp_parameter: *mut c_void,
        ) -> *mut c_void;

        #[cfg(target_arch = "x86_64")]
        pub(crate) fn SwitchToFiber(lp_fiber: *mut c_void);

        #[cfg(target_arch = "x86_64")]
        pub(crate) fn DeleteFiber(lp_fiber: *mut c_void);

        #[cfg(target_arch = "x86_64")]
        pub(crate) fn IsThreadAFiber() -> i32;

        #[cfg(target_arch = "x86_64")]
        pub(crate) fn AddVectoredExceptionHandler(
            first: u32,
            handler: VectoredExceptionHandler,
        ) -> *mut c_void;

        pub(crate) fn FlushInstructionCache(
            h_process: *mut c_void,
            lp_base_address: *const c_void,
            dw_size: usize,
        ) -> i32;
    }

    #[cfg(target_arch = "x86_64")]
    unsafe extern "C" {
        fn _resetstkoflw() -> i32;
    }

    /// Returns the cached `PROCESS_MITIGATION_USER_SHADOW_STACK_POLICY.Flags` for this process,
    /// or `0` if the OS query is unsupported.
    #[cfg(target_arch = "x86_64")]
    fn user_shadow_stack_policy_flags() -> u32 {
        static FLAGS: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
        *FLAGS.get_or_init(|| {
            let mut policy = ProcessMitigationUserShadowStackPolicy { flags: 0 };
            let ok = unsafe {
                GetProcessMitigationPolicy(
                    GetCurrentProcess(),
                    PROCESS_USER_SHADOW_STACK_POLICY,
                    std::ptr::addr_of_mut!(policy).cast::<c_void>(),
                    size_of::<ProcessMitigationUserShadowStackPolicy>(),
                )
            };
            if ok != 0 { policy.flags } else { 0 }
        })
    }

    /// Returns `true` if Windows CET user-mode shadow stack enforcement is active on the current
    /// process. Cached once per process; returns `false` cleanly if the query is unsupported.
    #[cfg(target_arch = "x86_64")]
    #[inline]
    pub(crate) fn is_cet_shadow_stack_active() -> bool {
        super::parse_user_shadow_stack_policy(user_shadow_stack_policy_flags())
    }

    /// Returns `true` if Windows CET user-mode shadow stack strict mode is active on the current
    /// process (`EnableUserShadowStack && EnableUserShadowStackStrictMode`).
    #[cfg(target_arch = "x86_64")]
    #[inline]
    pub(crate) fn is_cet_shadow_stack_strict_mode() -> bool {
        super::parse_user_shadow_stack_strict_mode(user_shadow_stack_policy_flags())
    }

    /// Reads the current Win32 fiber pointer from the x86-64 TEB (`_NT_TIB.FiberData` at `gs:[0x20]`),
    /// matching the `GetCurrentFiber()` inline intrinsic in `winnt.h`.
    #[cfg(target_arch = "x86_64")]
    #[inline]
    pub(crate) unsafe fn get_current_fiber() -> *mut c_void {
        let fiber: *mut c_void;
        unsafe {
            std::arch::asm!(
                "mov {}, qword ptr gs:[0x20]",
                out(reg) fiber,
                options(nostack, preserves_flags, readonly),
            );
        }
        fiber
    }

    /// Dynamically resolves and calls `kernel32!SetProcessDynamicEHContinuationTargets` to
    /// register `target_addr` as an OS-sanctioned CET `NtContinue` continuation target.
    ///
    /// Uses `GetModuleHandleA` + `GetProcAddress` so the binary still loads cleanly on older
    /// Windows 10 releases that predate CET. Returns `true` if registration succeeded.
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn register_cet_eh_continuation_target(target_addr: usize) -> bool {
        let k32 = unsafe { GetModuleHandleA(c"kernel32.dll".as_ptr()) };
        if k32.is_null() {
            return false;
        }
        let proc =
            unsafe { GetProcAddress(k32, c"SetProcessDynamicEHContinuationTargets".as_ptr()) };
        if proc.is_null() {
            return false;
        }
        let func: SetProcessDynamicEhContinuationTargetsFn = unsafe { std::mem::transmute(proc) };
        let mut target = ProcessDynamicEhContinuationTarget {
            target_address: target_addr,
            flags: DYNAMIC_EH_CONTINUATION_TARGET_ADD,
        };
        unsafe { func(GetCurrentProcess(), 1, &mut target) != 0 }
    }

    #[inline]
    pub(crate) fn page_size() -> usize {
        let mut info: SystemInfo = unsafe { std::mem::zeroed() };
        unsafe { GetSystemInfo(&mut info) };
        assert!(info.dw_page_size > 0);
        info.dw_page_size as usize
    }

    #[inline]
    pub(crate) fn current_thread_stack_limits() -> Option<(usize, usize)> {
        let mut lo: usize = 0;
        let mut hi: usize = 0;
        unsafe { GetCurrentThreadStackLimits(&mut lo, &mut hi) };
        if lo != 0 && hi > lo {
            Some((lo, hi))
        } else {
            None
        }
    }

    /// Ensures the current OS thread reserves at least `bytes` of guaranteed recovery stack space
    /// for Vectored Exception Handling on stack overflow (never shrinks an existing guarantee).
    #[inline]
    pub(crate) fn ensure_thread_stack_guarantee(bytes: u32) {
        let mut size = bytes;
        unsafe {
            let _ = SetThreadStackGuarantee(&mut size);
        }
    }

    /// Restores the Windows OS thread stack guard page after recovering from
    /// `EXCEPTION_STACK_OVERFLOW`.
    #[cfg(target_arch = "x86_64")]
    #[inline]
    pub(crate) fn reset_stack_overflow_guard() {
        unsafe {
            let _ = _resetstkoflw();
        }
    }

    /// Reserves `len` bytes of virtual address space with `PAGE_NOACCESS` (zero physical RAM/commit).
    #[inline]
    pub(crate) unsafe fn reserve_region(len: usize) -> *mut c_void {
        unsafe { VirtualAlloc(std::ptr::null_mut(), len, MEM_RESERVE, PAGE_NOACCESS) }
    }

    /// Reserves and commits `len` bytes of zeroed `PAGE_READWRITE` virtual memory.
    #[inline]
    pub(crate) unsafe fn alloc_rw_region(len: usize) -> *mut c_void {
        unsafe {
            VirtualAlloc(
                std::ptr::null_mut(),
                len,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            )
        }
    }

    /// Commits `[addr, addr + len)` inside an existing `MEM_RESERVE` region as `PAGE_READWRITE`.
    #[inline]
    pub(crate) unsafe fn commit_rw_pages(addr: *mut c_void, len: usize) -> bool {
        if len == 0 {
            return true;
        }
        !unsafe { VirtualAlloc(addr, len, MEM_COMMIT, PAGE_READWRITE) }.is_null()
    }

    /// Decommits `[addr, addr + len)` inside a `VirtualAlloc` region, releasing physical RAM and
    /// commit charge so subsequent accesses fault and future `MEM_COMMIT` returns fresh zero pages.
    #[inline]
    pub(crate) unsafe fn decommit_pages(addr: *mut c_void, len: usize) -> bool {
        if len == 0 {
            return true;
        }
        unsafe { VirtualFree(addr, len, MEM_DECOMMIT) != 0 }
    }

    /// Updates page protection on committed pages `[addr, addr + len)`.
    #[inline]
    pub(crate) unsafe fn protect_pages(addr: *mut c_void, len: usize, protect: u32) -> bool {
        if len == 0 {
            return true;
        }
        let mut old_protect: u32 = 0;
        unsafe { VirtualProtect(addr, len, protect, &mut old_protect) != 0 }
    }

    #[inline]
    pub(crate) unsafe fn protect_noaccess(addr: *mut c_void, len: usize) -> bool {
        unsafe { protect_pages(addr, len, PAGE_NOACCESS) }
    }

    #[inline]
    pub(crate) unsafe fn protect_readonly(addr: *mut c_void, len: usize) -> bool {
        unsafe { protect_pages(addr, len, PAGE_READONLY) }
    }

    #[inline]
    pub(crate) unsafe fn protect_rw(addr: *mut c_void, len: usize) -> bool {
        unsafe { protect_pages(addr, len, PAGE_READWRITE) }
    }

    /// Releases an entire `VirtualAlloc` reservation (`dw_size` MUST be `0` for `MEM_RELEASE`).
    #[inline]
    pub(crate) unsafe fn release_region(base: *mut c_void) -> bool {
        if base.is_null() {
            return true;
        }
        unsafe { VirtualFree(base, 0, MEM_RELEASE) != 0 }
    }

    /// Flushes the instruction cache for `[addr, addr + len)` in the current process.
    #[inline]
    pub(crate) unsafe fn flush_instruction_cache(addr: *const c_void, len: usize) {
        if len == 0 {
            return;
        }
        // `(-1isize)` is the documented Win32 `GetCurrentProcess()` pseudo-handle.
        let current_process = (-1isize) as *mut c_void;
        unsafe {
            let _ = FlushInstructionCache(current_process, addr, len);
        }
    }

    // =========================================================================
    // Hardened Artifact Cache Security, Reparse-Safe Open, and Atomic Publish
    // =========================================================================

    const INVALID_HANDLE_VALUE: *mut c_void = (-1isize) as *mut c_void;

    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER_CLASS: u32 = 1;

    const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
    const SE_DACL_PRESENT: u16 = 0x0004;
    const SE_DACL_PROTECTED: u16 = 0x1000;
    const ACL_REVISION: u32 = 2;
    const ACL_SIZE_INFORMATION_CLASS: u32 = 2;
    const OBJECT_INHERIT_ACE: u32 = 0x0000_0001;
    const CONTAINER_INHERIT_ACE: u32 = 0x0000_0002;
    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0x00;
    const ACCESS_DENIED_ACE_TYPE: u8 = 0x01;

    const SE_FILE_OBJECT: u32 = 1;
    const OWNER_SECURITY_INFORMATION: u32 = 0x0000_0001;
    const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;

    const FILE_READ_DATA: u32 = 0x0000_0001;
    const FILE_LIST_DIRECTORY: u32 = 0x0000_0001;
    const FILE_WRITE_DATA: u32 = 0x0000_0002;
    const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
    const FILE_WRITE_ATTRIBUTES: u32 = 0x0000_0100;
    const DELETE: u32 = 0x0001_0000;
    const READ_CONTROL: u32 = 0x0002_0000;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const FILE_ALL_ACCESS: u32 = 0x001F_01FF;

    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

    const OBJ_CASE_INSENSITIVE: u32 = 0x0000_0040;
    const FILE_OPEN: u32 = 0x0000_0001;
    const FILE_CREATE: u32 = 0x0000_0002;
    const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
    const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x0000_0020;
    const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;
    const FILE_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

    const FILE_BASIC_INFO_CLASS: i32 = 0;
    const FILE_DISPOSITION_INFO_CLASS: i32 = 4;
    const FILE_DISPOSITION_INFO_EX_CLASS: i32 = 21;

    const FILE_DISPOSITION_FLAG_DELETE: u32 = 0x0000_0001;
    const FILE_DISPOSITION_FLAG_POSIX_SEMANTICS: u32 = 0x0000_0002;
    const FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE: u32 = 0x0000_0010;

    const NT_FILE_RENAME_INFORMATION: u32 = 10;
    const NT_FILE_RENAME_INFORMATION_EX: u32 = 65;

    const FILE_RENAME_FLAG_REPLACE_IF_EXISTS: u32 = 0x0000_0001;
    const FILE_RENAME_FLAG_POSIX_SEMANTICS: u32 = 0x0000_0002;
    const FILE_RENAME_FLAG_IGNORE_READONLY_ATTRIBUTE: u32 = 0x0000_0040;

    const STATUS_INVALID_HANDLE: i32 = 0xC000_0008_u32 as i32;
    const STATUS_OBJECT_NAME_INVALID: i32 = 0xC000_0033_u32 as i32;
    pub(crate) const STATUS_OBJECT_NAME_NOT_FOUND: i32 = 0xC000_0034_u32 as i32;
    pub(crate) const STATUS_OBJECT_NAME_COLLISION: i32 = 0xC000_0035_u32 as i32;
    pub(crate) const STATUS_NOT_A_DIRECTORY: i32 = 0xC000_0103_u32 as i32;
    const STATUS_NAME_TOO_LONG: i32 = 0xC000_0106_u32 as i32;

    const ERROR_INVALID_FUNCTION: u32 = 1;
    const ERROR_NOT_SUPPORTED: u32 = 50;
    const ERROR_INVALID_PARAMETER: u32 = 87;
    const ERROR_MR_MID_NOT_FOUND: u32 = 317;

    #[cfg(test)]
    #[repr(C)]
    struct SecurityAttributes {
        n_length: u32,
        lp_security_descriptor: *mut c_void,
        b_inherit_handle: i32,
    }

    #[cfg(all(test, target_pointer_width = "64"))]
    const _: () = {
        assert!(size_of::<SecurityAttributes>() == 24);
        assert!(offset_of!(SecurityAttributes, lp_security_descriptor) == 8);
    };

    #[repr(C)]
    struct SecurityDescriptor {
        revision: u8,
        sbz1: u8,
        control: u16,
        owner: *mut c_void,
        group: *mut c_void,
        sacl: *mut Acl,
        dacl: *mut Acl,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(size_of::<SecurityDescriptor>() == 40);
        assert!(offset_of!(SecurityDescriptor, dacl) == 32);
    };

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Acl {
        acl_revision: u8,
        sbz1: u8,
        acl_size: u16,
        ace_count: u16,
        sbz2: u16,
    }

    const _: () = {
        assert!(size_of::<Acl>() == 8);
    };

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct AclSizeInformation {
        ace_count: u32,
        acl_bytes_in_use: u32,
        acl_bytes_free: u32,
    }

    const _: () = {
        assert!(size_of::<AclSizeInformation>() == 12);
    };

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AceHeader {
        ace_type: u8,
        ace_flags: u8,
        ace_size: u16,
    }

    const _: () = {
        assert!(size_of::<AceHeader>() == 4);
    };

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AccessAllowedAce {
        header: AceHeader,
        mask: u32,
        sid_start: u32,
    }

    const _: () = {
        assert!(size_of::<AccessAllowedAce>() == 12);
        assert!(offset_of!(AccessAllowedAce, sid_start) == 8);
    };

    #[repr(C)]
    struct SidAndAttributes {
        sid: *mut c_void,
        attributes: u32,
    }

    #[repr(C)]
    struct TokenUser {
        user: SidAndAttributes,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(size_of::<TokenUser>() == 16);
    };

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct FileTime {
        dw_low_date_time: u32,
        dw_high_date_time: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub(crate) struct ByHandleFileInformation {
        pub(crate) dw_file_attributes: u32,
        ft_creation_time: FileTime,
        ft_last_access_time: FileTime,
        ft_last_write_time: FileTime,
        dw_volume_serial_number: u32,
        pub(crate) n_file_size_high: u32,
        pub(crate) n_file_size_low: u32,
        pub(crate) n_number_of_links: u32,
        n_file_index_high: u32,
        n_file_index_low: u32,
    }

    const _: () = {
        assert!(size_of::<ByHandleFileInformation>() == 52);
        assert!(offset_of!(ByHandleFileInformation, n_number_of_links) == 40);
    };

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct FileBasicInfo {
        creation_time: i64,
        last_access_time: i64,
        last_write_time: i64,
        change_time: i64,
        file_attributes: u32,
        _pad: u32,
    }

    const _: () = {
        assert!(size_of::<FileBasicInfo>() == 40);
        assert!(offset_of!(FileBasicInfo, file_attributes) == 32);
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
    struct FileRenameInfoHeader {
        flags_or_replace: u32,
        root_directory: *mut c_void,
        file_name_length: u32,
        file_name: [u16; 1],
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(size_of::<FileRenameInfoHeader>() == 24);
        assert!(offset_of!(FileRenameInfoHeader, root_directory) == 8);
        assert!(offset_of!(FileRenameInfoHeader, file_name_length) == 16);
        assert!(offset_of!(FileRenameInfoHeader, file_name) == 20);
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
        assert!(offset_of!(ObjectAttributes, security_descriptor) == 32);
    };

    #[repr(C)]
    struct IoStatusBlock {
        status_or_pointer: usize,
        information: usize,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(size_of::<IoStatusBlock>() == 16);
    };

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(
            process_handle: *mut c_void,
            desired_access: u32,
            token_handle: *mut *mut c_void,
        ) -> i32;

        fn GetTokenInformation(
            token_handle: *mut c_void,
            token_information_class: u32,
            token_information: *mut c_void,
            token_information_length: u32,
            return_length: *mut u32,
        ) -> i32;

        fn IsValidSid(p_sid: *const c_void) -> i32;
        fn GetLengthSid(p_sid: *const c_void) -> u32;
        fn CopySid(
            n_destination_sid_length: u32,
            p_destination_sid: *mut c_void,
            p_source_sid: *const c_void,
        ) -> i32;
        fn EqualSid(p_sid1: *const c_void, p_sid2: *const c_void) -> i32;

        fn InitializeSecurityDescriptor(
            p_security_descriptor: *mut c_void,
            dw_revision: u32,
        ) -> i32;

        fn SetSecurityDescriptorOwner(
            p_security_descriptor: *mut c_void,
            p_owner: *const c_void,
            b_owner_defaulted: i32,
        ) -> i32;

        fn SetSecurityDescriptorDacl(
            p_security_descriptor: *mut c_void,
            b_dacl_present: i32,
            p_dacl: *const Acl,
            b_dacl_defaulted: i32,
        ) -> i32;

        fn SetSecurityDescriptorControl(
            p_security_descriptor: *mut c_void,
            control_bits_of_interest: u16,
            control_bits_to_set: u16,
        ) -> i32;

        fn GetSecurityDescriptorControl(
            p_security_descriptor: *const c_void,
            p_control: *mut u16,
            lpdw_revision: *mut u32,
        ) -> i32;

        fn InitializeAcl(p_acl: *mut Acl, n_acl_length: u32, dw_acl_revision: u32) -> i32;

        fn AddAccessAllowedAceEx(
            p_acl: *mut Acl,
            dw_ace_revision: u32,
            ace_flags: u32,
            access_mask: u32,
            p_sid: *const c_void,
        ) -> i32;

        fn GetAclInformation(
            p_acl: *const Acl,
            p_acl_information: *mut c_void,
            n_acl_information_length: u32,
            dw_acl_information_class: u32,
        ) -> i32;

        fn GetAce(p_acl: *const Acl, dw_ace_index: u32, p_ace: *mut *mut c_void) -> i32;

        fn GetSecurityInfo(
            handle: *mut c_void,
            object_type: u32,
            security_info: u32,
            ppsid_owner: *mut *mut c_void,
            ppsid_group: *mut *mut c_void,
            pp_dacl: *mut *mut Acl,
            pp_sacl: *mut *mut Acl,
            pp_security_descriptor: *mut *mut c_void,
        ) -> u32;
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtCreateFile(
            file_handle: *mut *mut c_void,
            desired_access: u32,
            object_attributes: *const ObjectAttributes,
            io_status_block: *mut IoStatusBlock,
            allocation_size: *const i64,
            file_attributes: u32,
            share_access: u32,
            create_disposition: u32,
            create_options: u32,
            ea_buffer: *mut c_void,
            ea_length: u32,
        ) -> i32;

        fn NtSetInformationFile(
            file_handle: *mut c_void,
            io_status_block: *mut IoStatusBlock,
            file_information: *const c_void,
            length: u32,
            file_information_class: u32,
        ) -> i32;

        fn RtlNtStatusToDosError(status: i32) -> u32;
    }

    /// Owned Win32 `HANDLE` closed via `CloseHandle` on drop.
    pub(crate) struct WinHandle(*mut c_void);

    impl WinHandle {
        #[inline]
        pub(crate) fn raw(&self) -> *mut c_void {
            self.0
        }

        #[inline]
        pub(crate) fn into_raw(self) -> *mut c_void {
            let raw = self.0;
            std::mem::forget(self);
            raw
        }
    }

    impl Drop for WinHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                // SAFETY: `self.0` is an owned Win32 kernel handle.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    /// RAII guard for Win32 `LocalAlloc` buffers returned by `GetSecurityInfo`.
    struct LocalAllocGuard(*mut c_void);

    impl Drop for LocalAllocGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by `GetSecurityInfo` with `LocalAlloc`.
                unsafe {
                    let _ = LocalFree(self.0);
                }
            }
        }
    }

    /// Owned 4-byte-aligned copy of a validated Windows Security Identifier (`SID`).
    pub(crate) struct OwnedSid {
        buf: Vec<u32>,
        len: usize,
    }

    impl OwnedSid {
        #[inline]
        pub(crate) fn as_ptr(&self) -> *const c_void {
            self.buf.as_ptr().cast::<c_void>()
        }

        #[inline]
        pub(crate) fn as_bytes(&self) -> &[u8] {
            // SAFETY: `self.buf` contains `self.len` initialized bytes copied by `CopySid`.
            unsafe { std::slice::from_raw_parts(self.buf.as_ptr().cast::<u8>(), self.len) }
        }
    }

    /// Converts an `NTSTATUS` error code into a readable `std::io::Error`.
    pub(crate) fn ntstatus_to_io_error(status: i32) -> std::io::Error {
        // SAFETY: `RtlNtStatusToDosError` is a pure status-code mapping function.
        let win32 = unsafe { RtlNtStatusToDosError(status) };
        if win32 != 0 && win32 != ERROR_MR_MID_NOT_FOUND {
            std::io::Error::from_raw_os_error(win32 as i32)
        } else {
            std::io::Error::other(format!("NTSTATUS 0x{:08x}", status as u32))
        }
    }

    /// Owned 4-byte-aligned Windows `ACL` containing a single owner-only `ACCESS_ALLOWED_ACE`.
    struct OwnerOnlyAcl {
        buf: Vec<u32>,
    }

    impl OwnerOnlyAcl {
        fn new(user_sid: &OwnedSid, access_mask: u32, ace_flags: u32) -> std::io::Result<Self> {
            // SAFETY: `user_sid` was validated by `IsValidSid` and copied via `CopySid`.
            let sid_len = unsafe { GetLengthSid(user_sid.as_ptr()) } as usize;
            let raw_size = size_of::<Acl>()
                .checked_add(size_of::<AccessAllowedAce>() - size_of::<u32>())
                .and_then(|v| v.checked_add(sid_len))
                .ok_or_else(|| std::io::Error::other("ACL size overflow"))?;
            let acl_size = (raw_size + 3) & !3;
            let acl_size_u32 = u32::try_from(acl_size)
                .map_err(|_| std::io::Error::other("ACL size exceeds u32"))?;
            let mut buf = vec![0u32; acl_size / 4];
            let acl_ptr = buf.as_mut_ptr().cast::<Acl>();
            // SAFETY: `buf` is 4-byte aligned and `acl_size_u32` bytes long.
            if unsafe { InitializeAcl(acl_ptr, acl_size_u32, ACL_REVISION) } == 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: `acl_ptr` is an initialized ACL sized for this single ACE + `user_sid`.
            if unsafe {
                AddAccessAllowedAceEx(
                    acl_ptr,
                    ACL_REVISION,
                    ace_flags,
                    access_mask,
                    user_sid.as_ptr(),
                )
            } == 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self { buf })
        }

        #[inline]
        fn as_ptr(&self) -> *const Acl {
            self.buf.as_ptr().cast::<Acl>()
        }
    }

    fn init_protected_owner_sd(
        sd: &mut SecurityDescriptor,
        user_sid: &OwnedSid,
        acl: &OwnerOnlyAcl,
    ) -> std::io::Result<()> {
        let sd_ptr = std::ptr::from_mut(sd).cast::<c_void>();
        // SAFETY: `sd` is a valid aligned `SecurityDescriptor`.
        if unsafe { InitializeSecurityDescriptor(sd_ptr, SECURITY_DESCRIPTOR_REVISION) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `sd_ptr` is initialized and `user_sid` outlives the descriptor use. Setting the
        // owner explicitly to `TokenUser` ensures elevated tokens (whose default `TokenOwner` can
        // be `BUILTIN\Administrators`) still create objects owned by `TokenUser`.
        if unsafe { SetSecurityDescriptorOwner(sd_ptr, user_sid.as_ptr(), 0) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `sd_ptr` is initialized and `acl` outlives the descriptor use.
        if unsafe { SetSecurityDescriptorDacl(sd_ptr, 1, acl.as_ptr(), 0) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `sd_ptr` is initialized; `SE_DACL_PROTECTED` blocks parent ACE inheritance.
        if unsafe { SetSecurityDescriptorControl(sd_ptr, SE_DACL_PROTECTED, SE_DACL_PROTECTED) }
            == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// Queries the current process access token's user SID (`TokenUser`).
    pub(crate) fn current_process_user_sid() -> std::io::Result<OwnedSid> {
        let mut raw_token: *mut c_void = std::ptr::null_mut();
        // SAFETY: `GetCurrentProcess()` returns the current process pseudo-handle.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if raw_token.is_null() || raw_token == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::other(
                "OpenProcessToken returned invalid handle",
            ));
        }
        let token = WinHandle(raw_token);

        let mut needed: u32 = 0;
        // SAFETY: probing required buffer size with NULL buffer is documented Win32 usage.
        unsafe {
            let _ = GetTokenInformation(
                token.raw(),
                TOKEN_USER_CLASS,
                std::ptr::null_mut(),
                0,
                &mut needed,
            );
        }
        let min_len = size_of::<TokenUser>() as u32;
        if needed < min_len {
            return Err(std::io::Error::last_os_error());
        }
        let mut buf = vec![0usize; (needed as usize).div_ceil(size_of::<usize>())];
        let mut returned: u32 = 0;
        // SAFETY: `buf` is pointer-aligned and at least `needed` bytes long.
        if unsafe {
            GetTokenInformation(
                token.raw(),
                TOKEN_USER_CLASS,
                buf.as_mut_ptr().cast::<c_void>(),
                needed,
                &mut returned,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `GetTokenInformation(TokenUser)` populated a `TokenUser` at the start of `buf`.
        let tu = unsafe { &*(buf.as_ptr().cast::<TokenUser>()) };
        if tu.user.sid.is_null() || unsafe { IsValidSid(tu.user.sid) } == 0 {
            return Err(std::io::Error::other(
                "current process TokenUser SID is invalid",
            ));
        }
        // SAFETY: `tu.user.sid` was validated by `IsValidSid`.
        let sid_len = unsafe { GetLengthSid(tu.user.sid) };
        if sid_len < 8 {
            return Err(std::io::Error::other(
                "current process TokenUser SID length too small",
            ));
        }
        let mut sid_buf = vec![0u32; (sid_len as usize).div_ceil(4)];
        // SAFETY: `sid_buf` is 4-byte aligned and at least `sid_len` bytes long.
        if unsafe { CopySid(sid_len, sid_buf.as_mut_ptr().cast::<c_void>(), tu.user.sid) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(OwnedSid {
            buf: sid_buf,
            len: sid_len as usize,
        })
    }

    /// Lexically expands a relative Windows UTF-16 path into an absolute path via
    /// `GetFullPathNameW` without opening files or resolving symlinks/junctions.
    pub(crate) fn resolve_full_path_units(units: &[u16]) -> std::io::Result<Vec<u16>> {
        let mut wide_nul = Vec::with_capacity(units.len() + 1);
        wide_nul.extend_from_slice(units);
        wide_nul.push(0);
        let mut cap: u32 = 260;
        loop {
            let mut buf = vec![0u16; cap as usize];
            // SAFETY: `wide_nul` is NUL-terminated UTF-16 and `buf` has length `cap`.
            let written = unsafe {
                GetFullPathNameW(
                    wide_nul.as_ptr(),
                    cap,
                    buf.as_mut_ptr(),
                    std::ptr::null_mut(),
                )
            };
            if written == 0 {
                return Err(std::io::Error::last_os_error());
            }
            if written < cap {
                buf.truncate(written as usize);
                return Ok(buf);
            }
            cap = written.saturating_add(1);
        }
    }

    /// Creates a new directory with explicit `TokenUser` owner and `SE_DACL_PROTECTED` owner-only
    /// DACL (used by Windows unit tests).
    #[cfg(test)]
    pub(crate) fn create_private_dir_wide(
        wide_nul: &[u16],
        user_sid: &OwnedSid,
    ) -> std::io::Result<()> {
        let acl = OwnerOnlyAcl::new(
            user_sid,
            FILE_ALL_ACCESS,
            OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE,
        )?;
        let mut sd: SecurityDescriptor = unsafe { std::mem::zeroed() };
        init_protected_owner_sd(&mut sd, user_sid, &acl)?;
        let sa = SecurityAttributes {
            n_length: size_of::<SecurityAttributes>() as u32,
            lp_security_descriptor: std::ptr::addr_of_mut!(sd).cast::<c_void>(),
            b_inherit_handle: 0,
        };
        // SAFETY: `wide_nul` is NUL-terminated UTF-16 and `sa` points to live `sd`/`acl`/`user_sid`.
        if unsafe { CreateDirectoryW(wide_nul.as_ptr(), &sa) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// Creates a new directory explicitly owned by `user_sid` with a default inherited (unprotected)
    /// DACL so Windows tests can deterministically exercise unprotected-directory migration even
    /// on elevated runners whose default token owner is `BUILTIN\Administrators`.
    #[cfg(test)]
    pub(crate) fn create_unprotected_user_owned_dir_wide(
        wide_nul: &[u16],
        user_sid: &OwnedSid,
    ) -> std::io::Result<()> {
        let mut sd: SecurityDescriptor = unsafe { std::mem::zeroed() };
        let sd_ptr = std::ptr::addr_of_mut!(sd).cast::<c_void>();
        if unsafe { InitializeSecurityDescriptor(sd_ptr, SECURITY_DESCRIPTOR_REVISION) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if unsafe { SetSecurityDescriptorOwner(sd_ptr, user_sid.as_ptr(), 0) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let sa = SecurityAttributes {
            n_length: size_of::<SecurityAttributes>() as u32,
            lp_security_descriptor: sd_ptr,
            b_inherit_handle: 0,
        };
        if unsafe { CreateDirectoryW(wide_nul.as_ptr(), &sa) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// Opens an existing Windows root directory (`C:\`, `\\?\C:\`, `\\?\Volume{GUID}\`,
    /// `\\server\share\`, or `\\?\UNC\server\share\`) without following a reparse point.
    pub(crate) fn open_root_dir_no_reparse(root_units: &[u16]) -> std::io::Result<WinHandle> {
        let mut wide_nul = Vec::with_capacity(root_units.len() + 1);
        wide_nul.extend_from_slice(root_units);
        wide_nul.push(0);
        // SAFETY: `wide_nul` is NUL-terminated UTF-16; `FILE_FLAG_OPEN_REPARSE_POINT` prevents
        // silently traversing a reparse point.
        let raw = unsafe {
            CreateFileW(
                wide_nul.as_ptr(),
                FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE,
                SHARE_ALL,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        if raw.is_null() || raw == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        Ok(WinHandle(raw))
    }

    struct NtCreateParams {
        desired_access: u32,
        file_attributes: u32,
        share_access: u32,
        create_disposition: u32,
        create_options: u32,
        security_descriptor: *mut c_void,
    }

    fn nt_open_or_create_component_units(
        root_dir: *mut c_void,
        component: &[u16],
        params: NtCreateParams,
    ) -> std::result::Result<WinHandle, i32> {
        if !super::validate_windows_component_units(component) {
            return Err(STATUS_OBJECT_NAME_INVALID);
        }
        let mut wide = component.to_vec();
        let byte_len = wide
            .len()
            .checked_mul(2)
            .ok_or(STATUS_OBJECT_NAME_INVALID)?;
        let byte_len_u16 = u16::try_from(byte_len).map_err(|_| STATUS_NAME_TOO_LONG)?;
        let mut name = UnicodeString {
            length: byte_len_u16,
            maximum_length: byte_len_u16,
            buffer: wide.as_mut_ptr(),
        };
        let oa = ObjectAttributes {
            length: size_of::<ObjectAttributes>() as u32,
            root_directory: root_dir,
            object_name: &mut name,
            attributes: OBJ_CASE_INSENSITIVE,
            security_descriptor: params.security_descriptor,
            security_quality_of_service: std::ptr::null_mut(),
        };
        let mut iosb = IoStatusBlock {
            status_or_pointer: 0,
            information: 0,
        };
        let mut handle: *mut c_void = std::ptr::null_mut();
        // SAFETY: `root_dir`, `oa`, `name`, `wide`, `params.security_descriptor`, and `iosb` live
        // across the `NtCreateFile` call.
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                params.desired_access | SYNCHRONIZE,
                &oa,
                &mut iosb,
                std::ptr::null(),
                params.file_attributes,
                params.share_access,
                params.create_disposition,
                params.create_options,
                std::ptr::null_mut(),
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

    /// Opens an existing single path component relative to a verified parent directory handle
    /// without traversing symlinks or junctions (`FILE_OPEN_REPARSE_POINT`).
    ///
    /// Intentionally omits `FILE_DIRECTORY_FILE` so callers can inspect `GetFileInformationByHandle`
    /// and distinguish reparse points (including file symlinks) from non-directory files.
    pub(crate) fn nt_open_dir_component_no_reparse(
        root_dir: *mut c_void,
        component: &[u16],
    ) -> std::result::Result<WinHandle, i32> {
        nt_open_or_create_component_units(
            root_dir,
            component,
            NtCreateParams {
                desired_access: FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | READ_CONTROL,
                file_attributes: 0,
                share_access: SHARE_ALL,
                create_disposition: FILE_OPEN,
                create_options: FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
                security_descriptor: std::ptr::null_mut(),
            },
        )
    }

    /// Exclusively creates a single subdirectory component relative to a verified parent directory
    /// handle (`FILE_CREATE | FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT`).
    ///
    /// When `private_owner` is `Some(user_sid)`, assigns explicit `Owner = user_sid` and a
    /// `SE_DACL_PROTECTED` owner-only `FILE_ALL_ACCESS` DACL atomically at creation time.
    pub(crate) fn nt_create_dir_component_relative(
        root_dir: *mut c_void,
        component: &[u16],
        private_owner: Option<&OwnedSid>,
    ) -> std::result::Result<WinHandle, i32> {
        let _acl_storage;
        let mut sd: SecurityDescriptor = unsafe { std::mem::zeroed() };
        let sd_ptr = if let Some(user_sid) = private_owner {
            let acl = OwnerOnlyAcl::new(
                user_sid,
                FILE_ALL_ACCESS,
                OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE,
            )
            .map_err(|_| super::STATUS_INVALID_PARAMETER)?;
            init_protected_owner_sd(&mut sd, user_sid, &acl)
                .map_err(|_| super::STATUS_INVALID_PARAMETER)?;
            _acl_storage = Some(acl);
            std::ptr::addr_of_mut!(sd).cast::<c_void>()
        } else {
            _acl_storage = None;
            std::ptr::null_mut()
        };
        nt_open_or_create_component_units(
            root_dir,
            component,
            NtCreateParams {
                desired_access: FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | READ_CONTROL,
                file_attributes: super::FILE_ATTRIBUTE_DIRECTORY,
                share_access: SHARE_ALL,
                create_disposition: FILE_CREATE,
                create_options: FILE_DIRECTORY_FILE
                    | FILE_OPEN_REPARSE_POINT
                    | FILE_SYNCHRONOUS_IO_NONALERT,
                security_descriptor: sd_ptr,
            },
        )
    }

    /// Queries `BY_HANDLE_FILE_INFORMATION` on an open handle.
    pub(crate) fn get_handle_file_info(
        handle: *mut c_void,
    ) -> std::io::Result<ByHandleFileInformation> {
        let mut info = ByHandleFileInformation::default();
        // SAFETY: `handle` is open and `info` is valid for writes.
        if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(info)
    }

    /// Result of inspecting an open handle's owner SID and DACL against the private owner-only
    /// security policy.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum HandleSecurityStatus {
        Hardened,
        NeedsDaclHardening,
        WrongOwner,
    }

    /// Inspects an open file/directory handle's Owner SID and DACL via `GetSecurityInfo`.
    pub(crate) fn inspect_handle_security(
        handle: *mut c_void,
        expected_owner: &OwnedSid,
        require_protected: bool,
    ) -> std::io::Result<HandleSecurityStatus> {
        let mut owner_sid: *mut c_void = std::ptr::null_mut();
        let mut dacl_ptr: *mut Acl = std::ptr::null_mut();
        let mut sd_ptr: *mut c_void = std::ptr::null_mut();
        // SAFETY: `handle` is open with `READ_CONTROL`; `sd_ptr` is freed by `LocalAllocGuard`.
        let rc = unsafe {
            GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner_sid,
                std::ptr::null_mut(),
                &mut dacl_ptr,
                std::ptr::null_mut(),
                &mut sd_ptr,
            )
        };
        if rc != 0 {
            return Err(std::io::Error::from_raw_os_error(rc as i32));
        }
        let _sd_guard = LocalAllocGuard(sd_ptr);

        if owner_sid.is_null()
            || unsafe { IsValidSid(owner_sid) } == 0
            || unsafe { EqualSid(owner_sid, expected_owner.as_ptr()) } == 0
        {
            return Ok(HandleSecurityStatus::WrongOwner);
        }

        let mut control: u16 = 0;
        let mut rev: u32 = 0;
        // SAFETY: `sd_ptr` is the valid self-relative descriptor returned by `GetSecurityInfo`.
        if unsafe { GetSecurityDescriptorControl(sd_ptr, &mut control, &mut rev) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let dacl_present = (control & SE_DACL_PRESENT) != 0 && !dacl_ptr.is_null();
        let dacl_protected = (control & SE_DACL_PROTECTED) != 0;
        if !dacl_present {
            return Ok(HandleSecurityStatus::NeedsDaclHardening);
        }

        let mut acl_info = AclSizeInformation::default();
        // SAFETY: `dacl_ptr` is a valid non-null ACL inside `sd_ptr`.
        if unsafe {
            GetAclInformation(
                dacl_ptr,
                std::ptr::addr_of_mut!(acl_info).cast::<c_void>(),
                size_of::<AclSizeInformation>() as u32,
                ACL_SIZE_INFORMATION_CLASS,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error());
        }

        let mut aces = Vec::with_capacity(acl_info.ace_count as usize);
        for i in 0..acl_info.ace_count {
            let mut ace_ptr: *mut c_void = std::ptr::null_mut();
            // SAFETY: `i < acl_info.ace_count` for valid `dacl_ptr`.
            if unsafe { GetAce(dacl_ptr, i, &mut ace_ptr) } == 0 || ace_ptr.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: every ACE begins with `AceHeader`.
            let hdr = unsafe { *(ace_ptr.cast::<AceHeader>()) };
            match hdr.ace_type {
                ACCESS_ALLOWED_ACE_TYPE => {
                    if usize::from(hdr.ace_size) < size_of::<AccessAllowedAce>() {
                        aces.push(super::AceSummary::Other {
                            ace_type: hdr.ace_type,
                        });
                        continue;
                    }
                    // SAFETY: `hdr.ace_size >= size_of::<AccessAllowedAce>()`.
                    let ace = unsafe { &*(ace_ptr.cast::<AccessAllowedAce>()) };
                    let sid_ptr = std::ptr::addr_of!(ace.sid_start).cast::<c_void>();
                    let is_owner_sid = unsafe { IsValidSid(sid_ptr) } != 0
                        && unsafe { EqualSid(sid_ptr, expected_owner.as_ptr()) } != 0;
                    aces.push(super::AceSummary::AccessAllowed {
                        flags: hdr.ace_flags,
                        mask: ace.mask,
                        is_owner_sid,
                    });
                }
                ACCESS_DENIED_ACE_TYPE => {
                    if usize::from(hdr.ace_size) < size_of::<AccessAllowedAce>() {
                        aces.push(super::AceSummary::Other {
                            ace_type: hdr.ace_type,
                        });
                        continue;
                    }
                    // SAFETY: `ACCESS_DENIED_ACE` has the exact same layout as `ACCESS_ALLOWED_ACE`.
                    let ace = unsafe { &*(ace_ptr.cast::<AccessAllowedAce>()) };
                    let sid_ptr = std::ptr::addr_of!(ace.sid_start).cast::<c_void>();
                    let is_owner_sid = unsafe { IsValidSid(sid_ptr) } != 0
                        && unsafe { EqualSid(sid_ptr, expected_owner.as_ptr()) } != 0;
                    aces.push(super::AceSummary::AccessDenied {
                        flags: hdr.ace_flags,
                        mask: ace.mask,
                        is_owner_sid,
                    });
                }
                other => aces.push(super::AceSummary::Other { ace_type: other }),
            }
        }

        if super::evaluate_private_dacl(dacl_present, dacl_protected, &aces, require_protected) {
            Ok(HandleSecurityStatus::Hardened)
        } else {
            Ok(HandleSecurityStatus::NeedsDaclHardening)
        }
    }

    /// Checks whether an open file/directory handle is owned by `expected_owner`.
    fn inspect_handle_owner(
        handle: *mut c_void,
        expected_owner: &OwnedSid,
    ) -> std::io::Result<bool> {
        let mut owner_sid: *mut c_void = std::ptr::null_mut();
        let mut sd_ptr: *mut c_void = std::ptr::null_mut();
        // SAFETY: `handle` has `READ_CONTROL`; `sd_ptr` is freed by `LocalAllocGuard`.
        let rc = unsafe {
            GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner_sid,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut sd_ptr,
            )
        };
        if rc != 0 {
            return Err(std::io::Error::from_raw_os_error(rc as i32));
        }
        let _sd_guard = LocalAllocGuard(sd_ptr);
        Ok(!owner_sid.is_null()
            && unsafe { IsValidSid(owner_sid) } != 0
            && unsafe { EqualSid(owner_sid, expected_owner.as_ptr()) } != 0)
    }

    fn nt_create_file_relative_inner(
        root_dir: *mut c_void,
        leaf_name: &str,
        desired_access: u32,
        file_attributes: u32,
        create_disposition: u32,
        security_descriptor: *mut c_void,
    ) -> std::result::Result<WinHandle, i32> {
        if !super::validate_windows_leaf_name(leaf_name) {
            return Err(STATUS_OBJECT_NAME_INVALID);
        }
        let wide: Vec<u16> = leaf_name.encode_utf16().collect();
        nt_open_or_create_component_units(
            root_dir,
            &wide,
            NtCreateParams {
                desired_access,
                file_attributes,
                share_access: FILE_SHARE_READ | FILE_SHARE_DELETE,
                create_disposition,
                create_options: FILE_OPEN_REPARSE_POINT
                    | FILE_NON_DIRECTORY_FILE
                    | FILE_SYNCHRONOUS_IO_NONALERT,
                security_descriptor,
            },
        )
    }

    /// Opens an existing non-directory, non-reparse file relative to `root_dir` for read + metadata
    /// + security inspection without traversing symlinks or blocking concurrent POSIX replacement.
    pub(crate) fn nt_open_file_relative_read(
        root_dir: *mut c_void,
        leaf_name: &str,
    ) -> std::result::Result<WinHandle, i32> {
        nt_create_file_relative_inner(
            root_dir,
            leaf_name,
            FILE_READ_DATA | FILE_READ_ATTRIBUTES | READ_CONTROL,
            0,
            FILE_OPEN,
            std::ptr::null_mut(),
        )
    }

    /// Exclusively creates a new private temp file relative to `root_dir` (`FILE_CREATE`) with an
    /// explicit `TokenUser` owner, `SE_DACL_PROTECTED` owner-only DACL, and
    /// `WRITE`/`WRITE_ATTRIBUTES`/`DELETE` access so it can be written, flushed, marked read-only,
    /// and atomically renamed or unlinked on the same handle.
    pub(crate) fn nt_create_private_file_relative(
        root_dir: *mut c_void,
        leaf_name: &str,
        user_sid: &OwnedSid,
    ) -> std::result::Result<WinHandle, i32> {
        let acl = OwnerOnlyAcl::new(user_sid, FILE_ALL_ACCESS, 0)
            .map_err(|_| super::STATUS_INVALID_PARAMETER)?;
        let mut sd: SecurityDescriptor = unsafe { std::mem::zeroed() };
        init_protected_owner_sd(&mut sd, user_sid, &acl)
            .map_err(|_| super::STATUS_INVALID_PARAMETER)?;
        nt_create_file_relative_inner(
            root_dir,
            leaf_name,
            FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES | DELETE,
            super::FILE_ATTRIBUTE_NORMAL,
            FILE_CREATE,
            std::ptr::addr_of_mut!(sd).cast::<c_void>(),
        )
    }

    /// Test helper: creates a file explicitly owned by `user_sid` with an UNPROTECTED owner-only
    /// DACL (`SE_DACL_PROTECTED` NOT set) so Windows tests can verify that `try_load` rejects
    /// unprotected artifacts even when their owner and ACEs look owner-only.
    #[cfg(test)]
    pub(crate) fn nt_create_unprotected_user_file_relative(
        root_dir: *mut c_void,
        leaf_name: &str,
        user_sid: &OwnedSid,
    ) -> std::result::Result<WinHandle, i32> {
        let acl = OwnerOnlyAcl::new(user_sid, FILE_ALL_ACCESS, 0)
            .map_err(|_| super::STATUS_INVALID_PARAMETER)?;
        let mut sd: SecurityDescriptor = unsafe { std::mem::zeroed() };
        let sd_ptr = std::ptr::addr_of_mut!(sd).cast::<c_void>();
        if unsafe { InitializeSecurityDescriptor(sd_ptr, SECURITY_DESCRIPTOR_REVISION) } == 0
            || unsafe { SetSecurityDescriptorOwner(sd_ptr, user_sid.as_ptr(), 0) } == 0
            || unsafe { SetSecurityDescriptorDacl(sd_ptr, 1, acl.as_ptr(), 0) } == 0
        {
            return Err(super::STATUS_INVALID_PARAMETER);
        }
        nt_create_file_relative_inner(
            root_dir,
            leaf_name,
            FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES | DELETE,
            super::FILE_ATTRIBUTE_NORMAL,
            FILE_CREATE,
            sd_ptr,
        )
    }

    /// Writes all bytes in `data` to a synchronous Win32 file handle.
    pub(crate) fn write_all_handle(handle: *mut c_void, mut data: &[u8]) -> std::io::Result<()> {
        const CHUNK: usize = 64 * 1024 * 1024;
        while !data.is_empty() {
            let n = data.len().min(CHUNK) as u32;
            let mut written: u32 = 0;
            // SAFETY: `handle` is synchronous and `data[..n]` is valid for reads.
            if unsafe {
                WriteFile(
                    handle,
                    data.as_ptr().cast::<c_void>(),
                    n,
                    &mut written,
                    std::ptr::null_mut(),
                )
            } == 0
            {
                return Err(std::io::Error::last_os_error());
            }
            if written == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "WriteFile wrote 0 bytes",
                ));
            }
            data = &data[written as usize..];
        }
        Ok(())
    }

    /// Flushes OS file buffers to disk via `FlushFileBuffers`.
    pub(crate) fn flush_handle(handle: *mut c_void) -> std::io::Result<()> {
        // SAFETY: `handle` is an open writable file handle.
        if unsafe { FlushFileBuffers(handle) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// Sets file attributes on an open handle via `SetFileInformationByHandle(FileBasicInfo)`,
    /// leaving all timestamps untouched (`0`).
    fn set_handle_file_attributes(handle: *mut c_void, attrs: u32) -> std::io::Result<()> {
        let info = FileBasicInfo {
            file_attributes: attrs,
            ..FileBasicInfo::default()
        };
        // SAFETY: `handle` has `FILE_WRITE_ATTRIBUTES` and `info` is a valid `FileBasicInfo`.
        if unsafe {
            SetFileInformationByHandle(
                handle,
                FILE_BASIC_INFO_CLASS,
                std::ptr::addr_of!(info).cast::<c_void>(),
                size_of::<FileBasicInfo>() as u32,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// Marks an open artifact handle read-only (`FILE_ATTRIBUTE_READONLY`).
    pub(crate) fn set_handle_readonly(handle: *mut c_void) -> std::io::Result<()> {
        set_handle_file_attributes(handle, super::FILE_ATTRIBUTE_READONLY)
    }

    fn build_rename_buffer(
        flags_or_replace: u32,
        root_dir: *mut c_void,
        dst_leaf: &str,
    ) -> Option<(Vec<u64>, u32)> {
        if !super::validate_windows_leaf_name(dst_leaf) {
            return None;
        }
        let wide: Vec<u16> = dst_leaf.encode_utf16().collect();
        let name_bytes = wide.len().checked_mul(2)?;
        let name_bytes_u32 = u32::try_from(name_bytes).ok()?;
        let name_offset = offset_of!(FileRenameInfoHeader, file_name);
        let total_len = name_offset
            .checked_add(name_bytes)?
            .max(size_of::<FileRenameInfoHeader>());
        let total_len_u32 = u32::try_from(total_len).ok()?;
        let mut storage = vec![0u64; total_len.div_ceil(size_of::<u64>())];
        let base = storage.as_mut_ptr().cast::<u8>();
        // SAFETY: `storage` is 8-byte aligned and at least `total_len >= size_of::<FileRenameInfoHeader>()`
        // bytes long; each write targets its exact `#[repr(C)]` offset.
        unsafe {
            let hdr = base.cast::<FileRenameInfoHeader>();
            std::ptr::addr_of_mut!((*hdr).flags_or_replace).write(flags_or_replace);
            std::ptr::addr_of_mut!((*hdr).root_directory).write(root_dir);
            std::ptr::addr_of_mut!((*hdr).file_name_length).write(name_bytes_u32);
            let dst_name = base.add(name_offset).cast::<u16>();
            std::ptr::copy_nonoverlapping(wide.as_ptr(), dst_name, wide.len());
        }
        Some((storage, total_len_u32))
    }

    /// Safely clears `FILE_ATTRIBUTE_READONLY` on an existing cache entry ONLY after opening it
    /// handle-relatively (`FILE_OPEN_REPARSE_POINT | FILE_NON_DIRECTORY_FILE`) and verifying it is
    /// a non-directory, non-reparse, single-link (`NumberOfLinks == 1`), `user_sid`-owned read-only
    /// file. Returns `Ok(true)` if the read-only attribute was cleared and atomic rename should be
    /// retried, or `Ok(false)` if the target was ineligible.
    fn clear_verified_readonly_target(
        dir_handle: *mut c_void,
        dst_leaf: &str,
        user_sid: &OwnedSid,
    ) -> std::io::Result<bool> {
        let target = nt_create_file_relative_inner(
            dir_handle,
            dst_leaf,
            FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES | READ_CONTROL,
            0,
            FILE_OPEN,
            std::ptr::null_mut(),
        )
        .map_err(ntstatus_to_io_error)?;
        let info = get_handle_file_info(target.raw())?;
        if (info.dw_file_attributes & super::FILE_ATTRIBUTE_DIRECTORY) != 0
            || (info.dw_file_attributes & super::FILE_ATTRIBUTE_REPARSE_POINT) != 0
            || info.n_number_of_links != 1
            || (info.dw_file_attributes & super::FILE_ATTRIBUTE_READONLY) == 0
        {
            return Ok(false);
        }
        if !inspect_handle_owner(target.raw(), user_sid)? {
            return Ok(false);
        }
        set_handle_file_attributes(target.raw(), super::FILE_ATTRIBUTE_NORMAL)?;
        drop(target);
        Ok(true)
    }

    /// Atomically publishes an open temp file handle into `dst_leaf` relative to `dir_handle` via
    /// `NtSetInformationFile(FileRenameInformationEx)` with POSIX replacement + read-only target
    /// override.
    ///
    /// On volumes lacking `FILE_RENAME_FLAG_IGNORE_READONLY_ATTRIBUTE`, clears `READONLY` on the
    /// staged temp file (relying on its `SE_DACL_PROTECTED` owner-only DACL for write protection)
    /// and, if an existing read-only destination blocks replacement with `STATUS_ACCESS_DENIED`,
    /// clears `FILE_ATTRIBUTE_READONLY` only on a handle-verified non-reparse single-link
    /// `user_sid`-owned target before retrying the atomic rename once. Never performs a
    /// delete-before-rename window and preserves the OS error on failure.
    pub(crate) fn rename_handle_relative_atomic(
        file_handle: *mut c_void,
        dir_handle: *mut c_void,
        dst_leaf: &str,
        user_sid: &OwnedSid,
    ) -> std::io::Result<()> {
        use super::{RenameAttemptKind, RenameStepDecision, decide_rename_step};

        let attempts: &[(RenameAttemptKind, u32, u32)] = &[
            (
                RenameAttemptKind::ExPosixIgnoreReadonly,
                NT_FILE_RENAME_INFORMATION_EX,
                FILE_RENAME_FLAG_REPLACE_IF_EXISTS
                    | FILE_RENAME_FLAG_POSIX_SEMANTICS
                    | FILE_RENAME_FLAG_IGNORE_READONLY_ATTRIBUTE,
            ),
            (
                RenameAttemptKind::ExPosix,
                NT_FILE_RENAME_INFORMATION_EX,
                FILE_RENAME_FLAG_REPLACE_IF_EXISTS | FILE_RENAME_FLAG_POSIX_SEMANTICS,
            ),
            (
                RenameAttemptKind::LegacyReplace,
                NT_FILE_RENAME_INFORMATION,
                1,
            ),
        ];

        let mut cleared_target = false;
        let mut last_status = super::STATUS_INVALID_PARAMETER;

        for &(kind, info_class, flags) in attempts {
            let Some((buf, len)) = build_rename_buffer(flags, dir_handle, dst_leaf) else {
                return Err(ntstatus_to_io_error(STATUS_OBJECT_NAME_INVALID));
            };
            loop {
                let mut iosb = IoStatusBlock {
                    status_or_pointer: 0,
                    information: 0,
                };
                // SAFETY: `file_handle` has `DELETE`, `dir_handle` is a verified directory handle,
                // and `buf` is an 8-byte-aligned `FILE_RENAME_INFORMATION[_EX]` payload.
                let status = unsafe {
                    NtSetInformationFile(
                        file_handle,
                        &mut iosb,
                        buf.as_ptr().cast::<c_void>(),
                        len,
                        info_class,
                    )
                };
                last_status = status;
                match decide_rename_step(kind, status, cleared_target) {
                    RenameStepDecision::Succeeded => return Ok(()),
                    RenameStepDecision::TryNextFallback {
                        clear_source_readonly,
                    } => {
                        if clear_source_readonly {
                            let _ = set_handle_file_attributes(
                                file_handle,
                                super::FILE_ATTRIBUTE_NORMAL,
                            );
                        }
                        break;
                    }
                    RenameStepDecision::ClearVerifiedTargetReadonlyAndRetry => {
                        cleared_target = true;
                        if clear_verified_readonly_target(dir_handle, dst_leaf, user_sid)? {
                            continue;
                        }
                        return Err(ntstatus_to_io_error(status));
                    }
                    RenameStepDecision::Failed => return Err(ntstatus_to_io_error(status)),
                }
            }
        }
        Err(ntstatus_to_io_error(last_status))
    }

    /// Marks an open (possibly read-only) temp file handle for immediate POSIX deletion on close
    /// via `SetFileInformationByHandle(FileDispositionInfoEx)` with
    /// `FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS |
    /// FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE`, falling back to clearing read-only +
    /// `FileDispositionInfo` on volumes that do not support `FileDispositionInfoEx`.
    pub(crate) fn delete_handle_readonly_aware(handle: *mut c_void) {
        let ex = FileDispositionInfoEx {
            flags: FILE_DISPOSITION_FLAG_DELETE
                | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
                | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
        };
        // SAFETY: `handle` has `DELETE` access.
        if unsafe {
            SetFileInformationByHandle(
                handle,
                FILE_DISPOSITION_INFO_EX_CLASS,
                std::ptr::addr_of!(ex).cast::<c_void>(),
                size_of::<FileDispositionInfoEx>() as u32,
            )
        } != 0
        {
            return;
        }
        let err = unsafe { GetLastError() };
        if matches!(
            err,
            ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED | ERROR_INVALID_FUNCTION
        ) {
            let _ = set_handle_file_attributes(handle, super::FILE_ATTRIBUTE_NORMAL);
            let basic = FileDispositionInfo { delete_file: 1 };
            // SAFETY: `handle` has `DELETE` access.
            unsafe {
                let _ = SetFileInformationByHandle(
                    handle,
                    FILE_DISPOSITION_INFO_CLASS,
                    std::ptr::addr_of!(basic).cast::<c_void>(),
                    size_of::<FileDispositionInfo>() as u32,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AceSummary, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_READONLY,
        FILE_ATTRIBUTE_REPARSE_POINT, INHERIT_ONLY_ACE, INHERITED_ACE, RenameAttemptKind,
        RenameStepDecision, STATUS_ACCESS_DENIED, STATUS_INVALID_INFO_CLASS,
        STATUS_INVALID_PARAMETER, STATUS_NOT_SUPPORTED, decide_rename_step, evaluate_private_dacl,
        evaluate_windows_file_metadata, normalize_windows_cache_dir_units,
        parse_user_shadow_stack_policy, parse_user_shadow_stack_strict_mode,
        split_windows_absolute_path_units, validate_windows_leaf_name,
        windows_path_has_parent_traversal,
    };

    #[test]
    fn parse_user_shadow_stack_policy_checks_enable_bit_zero() {
        assert!(!parse_user_shadow_stack_policy(0));
        assert!(parse_user_shadow_stack_policy(1 << 0));
        // AuditUserShadowStack (bit 1) alone does not enforce shadow stack traps.
        assert!(!parse_user_shadow_stack_policy(1 << 1));
        assert!(!parse_user_shadow_stack_policy(0xFFFF_FFFE));
        // EnableUserShadowStack | EnableUserShadowStackStrictMode
        assert!(parse_user_shadow_stack_policy((1 << 0) | (1 << 4)));
        assert!(parse_user_shadow_stack_policy(u32::MAX));
    }

    #[test]
    fn parse_user_shadow_stack_strict_mode_requires_both_enable_and_strict_bits() {
        assert!(!parse_user_shadow_stack_strict_mode(0));
        assert!(!parse_user_shadow_stack_strict_mode(1 << 0));
        assert!(!parse_user_shadow_stack_strict_mode(1 << 4));
        assert!(parse_user_shadow_stack_strict_mode((1 << 0) | (1 << 4)));
        assert!(parse_user_shadow_stack_strict_mode(u32::MAX));
    }

    #[test]
    fn evaluate_private_dacl_enforces_strict_owner_only_policy() {
        let owner_ace = AceSummary::AccessAllowed {
            flags: 0x03, // OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
            mask: 0x001F_01FF,
            is_owner_sid: true,
        };
        let foreign_ace = AceSummary::AccessAllowed {
            flags: 0,
            mask: 0x0012_00A9,
            is_owner_sid: false,
        };
        let foreign_inherit_only = AceSummary::AccessAllowed {
            flags: INHERIT_ONLY_ACE | 0x01,
            mask: 0x001F_01FF,
            is_owner_sid: false,
        };
        let owner_inherit_only = AceSummary::AccessAllowed {
            flags: INHERIT_ONLY_ACE | 0x01,
            mask: 0x001F_01FF,
            is_owner_sid: true,
        };

        // Valid protected owner-only DACL passes both strict and file-level checks.
        assert!(evaluate_private_dacl(true, true, &[owner_ace], true));
        assert!(evaluate_private_dacl(true, false, &[owner_ace], false));

        // Unprotected DACL fails when protection is required (cache directory and artifacts).
        assert!(!evaluate_private_dacl(true, false, &[owner_ace], true));

        // Inherited ACE (e.g. propagated by SetSecurityInfo on a parent) MUST fail when
        // protected explicit DACL is required.
        let inherited_owner_ace = AceSummary::AccessAllowed {
            flags: INHERITED_ACE,
            mask: 0x001F_01FF,
            is_owner_sid: true,
        };
        assert!(!evaluate_private_dacl(
            true,
            true,
            &[inherited_owner_ace],
            true
        ));
        assert!(!evaluate_private_dacl(
            true,
            true,
            &[owner_ace, inherited_owner_ace],
            true
        ));

        // NULL DACL (dacl_present == false) MUST always fail (world-writable to Everyone!).
        assert!(!evaluate_private_dacl(false, true, &[owner_ace], true));
        assert!(!evaluate_private_dacl(false, true, &[], false));

        // Empty DACL fails.
        assert!(!evaluate_private_dacl(true, true, &[], true));

        // Any allow ACE for a non-owner SID (effective OR inherit-only) MUST fail.
        assert!(!evaluate_private_dacl(
            true,
            true,
            &[owner_ace, foreign_ace],
            true
        ));
        assert!(!evaluate_private_dacl(
            true,
            true,
            &[owner_ace, foreign_inherit_only],
            true
        ));

        // Owner-only inherit-only ACE with no effective ACE fails.
        assert!(!evaluate_private_dacl(
            true,
            true,
            &[owner_inherit_only],
            true
        ));

        // Explicit deny ACE or unknown/object/callback ACE fails closed.
        assert!(!evaluate_private_dacl(
            true,
            true,
            &[
                owner_ace,
                AceSummary::AccessDenied {
                    flags: 0,
                    mask: 1,
                    is_owner_sid: false,
                }
            ],
            true
        ));
        assert!(!evaluate_private_dacl(
            true,
            true,
            &[owner_ace, AceSummary::Other { ace_type: 0x05 }],
            true
        ));
    }

    #[test]
    fn evaluate_windows_file_metadata_rejects_reparse_dirs_hardlinks_and_bad_sizes() {
        assert!(evaluate_windows_file_metadata(
            FILE_ATTRIBUTE_READONLY,
            1,
            1024,
            120,
            65536
        ));
        assert!(!evaluate_windows_file_metadata(
            FILE_ATTRIBUTE_DIRECTORY,
            1,
            1024,
            120,
            65536
        ));
        assert!(!evaluate_windows_file_metadata(
            FILE_ATTRIBUTE_REPARSE_POINT,
            1,
            1024,
            120,
            65536
        ));
        assert!(!evaluate_windows_file_metadata(
            FILE_ATTRIBUTE_READONLY,
            2,
            1024,
            120,
            65536
        ));
        assert!(!evaluate_windows_file_metadata(
            FILE_ATTRIBUTE_READONLY,
            0,
            1024,
            120,
            65536
        ));
        assert!(!evaluate_windows_file_metadata(
            FILE_ATTRIBUTE_READONLY,
            1,
            119,
            120,
            65536
        ));
        assert!(!evaluate_windows_file_metadata(
            FILE_ATTRIBUTE_READONLY,
            1,
            65537,
            120,
            65536
        ));
    }

    #[test]
    fn validate_windows_leaf_name_rejects_traversal_streams_and_control_chars() {
        assert!(validate_windows_leaf_name("0123456789abcdef.wtaot"));
        assert!(validate_windows_leaf_name(".tmp-1234-1.wtaot"));
        assert!(!validate_windows_leaf_name(""));
        assert!(!validate_windows_leaf_name("."));
        assert!(!validate_windows_leaf_name(".."));
        assert!(!validate_windows_leaf_name("a\\b"));
        assert!(!validate_windows_leaf_name("a/b"));
        assert!(!validate_windows_leaf_name("a:stream"));
        assert!(!validate_windows_leaf_name("a\0b"));
        assert!(!validate_windows_leaf_name("a\nb"));
    }

    #[test]
    fn normalize_windows_cache_dir_strips_trailing_separators_and_dots_safely() {
        let norm = |s: &str| {
            let u: Vec<u16> = s.encode_utf16().collect();
            let out = normalize_windows_cache_dir_units(&u).unwrap();
            String::from_utf16(&out).unwrap()
        };

        assert_eq!(norm(r"C:\"), r"C:\");
        assert_eq!(norm(r"C:\\\"), r"C:\");
        assert_eq!(norm(r"C:\."), r"C:\");
        assert_eq!(norm(r"C:\.\.\"), r"C:\");
        assert_eq!(norm(r"C:\tmp\junction\"), r"C:\tmp\junction");
        assert_eq!(norm(r"C:\tmp\junction///"), r"C:\tmp\junction");
        assert_eq!(norm(r"C:\tmp\junction\."), r"C:\tmp\junction");
        assert_eq!(norm(r"C:\tmp\junction\.\.\"), r"C:\tmp\junction");
        assert_eq!(norm(r"\\?\C:\"), r"\\?\C:\");
        assert_eq!(norm(r"\\?\C:\."), r"\\?\C:\");
        assert_eq!(norm(r"\\?\C:\tmp\junction\."), r"\\?\C:\tmp\junction");
        assert_eq!(
            norm(r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\"),
            r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\"
        );
        assert_eq!(
            norm(r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\\\"),
            r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\"
        );
        assert_eq!(
            norm(r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\."),
            r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\"
        );
        assert_eq!(
            norm(r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\.\"),
            r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\"
        );
        assert_eq!(
            norm(r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\cache\."),
            r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\cache"
        );
        assert_eq!(
            norm(r"\\.\volume{01234567-89ab-cdef-0123-456789abcdef}\."),
            r"\\.\volume{01234567-89ab-cdef-0123-456789abcdef}\"
        );
        assert_eq!(norm(r"\\?\UNC\server\share\"), r"\\?\UNC\server\share\");
        assert_eq!(norm(r"\\?\UNC\server\share\."), r"\\?\UNC\server\share\");
        assert_eq!(
            norm(r"\\?\UNC\server\share\cache\.\"),
            r"\\?\UNC\server\share\cache"
        );
        assert_eq!(norm(r"\\server\share\"), r"\\server\share\");
        assert_eq!(norm(r"\\server\share\."), r"\\server\share\");
        assert_eq!(norm(r"\\server\share\cache\.\"), r"\\server\share\cache");
        assert_eq!(norm("."), ".");
        assert_eq!(norm(r".\"), ".");
        assert_eq!(norm(r".\."), ".");
        assert_eq!(norm(r"rel\link\."), r"rel\link");
        assert_eq!(norm(r"\"), r"\");
        assert_eq!(norm(r"\."), r"\");

        assert!(normalize_windows_cache_dir_units(&[]).is_err());
        assert!(normalize_windows_cache_dir_units(&[b'C' as u16, 0, b'a' as u16]).is_err());
    }

    #[test]
    fn split_windows_absolute_path_handles_roots_and_rejects_traversal_and_ads() {
        let split = |s: &str| {
            let u: Vec<u16> = s.encode_utf16().collect();
            let (root, comps) = split_windows_absolute_path_units(&u)?;
            let root_s = String::from_utf16(&root).unwrap();
            let comps_s: Vec<String> = comps
                .into_iter()
                .map(|c| String::from_utf16(&c).unwrap())
                .collect();
            Ok::<_, &'static str>((root_s, comps_s))
        };

        assert_eq!(
            split(r"C:\Users\alice\cache").unwrap(),
            (
                r"C:\".to_owned(),
                vec!["Users".to_owned(), "alice".to_owned(), "cache".to_owned()]
            )
        );
        assert_eq!(
            split(r"\\?\C:\nested\.\cache").unwrap(),
            (
                r"\\?\C:\".to_owned(),
                vec!["nested".to_owned(), "cache".to_owned()]
            )
        );
        assert_eq!(
            split(r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\").unwrap(),
            (
                r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\".to_owned(),
                vec![]
            )
        );
        assert_eq!(
            split(r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\sub\cache").unwrap(),
            (
                r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\".to_owned(),
                vec!["sub".to_owned(), "cache".to_owned()]
            )
        );
        assert_eq!(
            split(r"\\server\share\dir").unwrap(),
            (r"\\server\share\".to_owned(), vec!["dir".to_owned()])
        );
        assert_eq!(
            split(r"\\?\UNC\server\share\dir").unwrap(),
            (r"\\?\UNC\server\share\".to_owned(), vec!["dir".to_owned()])
        );
        assert_eq!(
            split(r"\\server\share").unwrap(),
            (r"\\server\share\".to_owned(), vec![])
        );

        // Bare volume device path without trailing `\` must be rejected.
        assert!(split(r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}").is_err());
        // Relative paths, `..`, and ADS `:` components must be rejected.
        assert!(split(r"rel\cache").is_err());
        assert!(split(r"C:\a\..\b").is_err());
        assert!(split(r"C:\a\b:stream").is_err());

        let has_dotdot = |s: &str| {
            let u: Vec<u16> = s.encode_utf16().collect();
            windows_path_has_parent_traversal(&u)
        };
        assert!(has_dotdot(r"C:\dir\junction\..\target"));
        assert!(has_dotdot(r"..\cache"));
        assert!(!has_dotdot(r"C:\dir\.\cache"));
        assert!(!has_dotdot(r"C:\dir\..cache"));
    }

    #[test]
    fn decide_rename_step_recovers_legacy_readonly_targets_and_propagates_errors() {
        // 1. Primary NTFS POSIX + IGNORE_READONLY_ATTRIBUTE succeeds directly.
        assert_eq!(
            decide_rename_step(RenameAttemptKind::ExPosixIgnoreReadonly, 0, false),
            RenameStepDecision::Succeeded
        );
        // 2. Unsupported IGNORE_READONLY_ATTRIBUTE falls back and clears source readonly so
        //    newly published artifacts can be replaced cleanly by legacy rename.
        for unsupported in [
            STATUS_INVALID_INFO_CLASS,
            STATUS_INVALID_PARAMETER,
            STATUS_NOT_SUPPORTED,
        ] {
            assert_eq!(
                decide_rename_step(RenameAttemptKind::ExPosixIgnoreReadonly, unsupported, false),
                RenameStepDecision::TryNextFallback {
                    clear_source_readonly: true
                }
            );
            assert_eq!(
                decide_rename_step(RenameAttemptKind::ExPosix, unsupported, false),
                RenameStepDecision::TryNextFallback {
                    clear_source_readonly: false
                }
            );
            assert_eq!(
                decide_rename_step(RenameAttemptKind::LegacyReplace, unsupported, false),
                RenameStepDecision::Failed
            );
        }
        // 3. Legacy/ExPosix hitting STATUS_ACCESS_DENIED triggers one verified target readonly clear.
        assert_eq!(
            decide_rename_step(RenameAttemptKind::ExPosix, STATUS_ACCESS_DENIED, false),
            RenameStepDecision::ClearVerifiedTargetReadonlyAndRetry
        );
        assert_eq!(
            decide_rename_step(
                RenameAttemptKind::LegacyReplace,
                STATUS_ACCESS_DENIED,
                false
            ),
            RenameStepDecision::ClearVerifiedTargetReadonlyAndRetry
        );
        // 4. Second STATUS_ACCESS_DENIED after already clearing target fails cleanly (no infinite loop).
        assert_eq!(
            decide_rename_step(RenameAttemptKind::LegacyReplace, STATUS_ACCESS_DENIED, true),
            RenameStepDecision::Failed
        );
        // 5. Primary ExPosixIgnoreReadonly hitting STATUS_ACCESS_DENIED fails directly (it already
        //    ignores readonly, so access denied is a real permission/sharing error).
        assert_eq!(
            decide_rename_step(
                RenameAttemptKind::ExPosixIgnoreReadonly,
                STATUS_ACCESS_DENIED,
                false
            ),
            RenameStepDecision::Failed
        );
    }
}
