//! Raw Win32 `kernel32` virtual-memory, stack-limit, mitigation-policy, and Vectored Exception
//! Handling bindings.
//!
//! Zero external dependencies: declares only the minimal `#[link(name = "kernel32")]` FFI
//! surface required by `wtime-aot-host` on Windows x86-64.

/// `PROCESS_MITIGATION_USER_SHADOW_STACK_POLICY::EnableUserShadowStack` (bit 0).
#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
const ENABLE_USER_SHADOW_STACK_BIT: u32 = 1 << 0;

/// `PROCESS_MITIGATION_USER_SHADOW_STACK_POLICY::EnableUserShadowStackStrictMode` (bit 4).
#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
const ENABLE_USER_SHADOW_STACK_STRICT_MODE_BIT: u32 = 1 << 4;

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

        #[cfg(target_arch = "x86_64")]
        pub(crate) fn GetCurrentProcess() -> *mut c_void;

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
}

#[cfg(test)]
mod tests {
    use super::{parse_user_shadow_stack_policy, parse_user_shadow_stack_strict_mode};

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
}
