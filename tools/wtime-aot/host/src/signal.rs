//! Process-wide fault handler (`SIGSEGV`/`SIGBUS`/`SIGFPE`/`SIGILL`) and fault-based
//! `InterruptHandle` for Wasm execution preemption.
//!
//! When `InterruptHandle::interrupt()` is called on a `Store`, it `mprotect(..., PROT_NONE)`s
//! the Store's active GC heap and private linear memories. Native Store loop headers also
//! read the Store's interrupt code, so register-only loops observe the same request.
//! - If Wasm code (`RIP` inside a registered `StoreCdylib` code range) faults on an interrupted
//!   range, the handler restores `PROT_READ | PROT_WRITE` and `siglongjmp`s back to the active
//!   export-entry boundary with `Trap::Interrupt`.
//! - If Host Rust code (`RIP` outside Wasm code) faults on an interrupted range first, the
//!   handler restores `PROT_READ | PROT_WRITE` and returns so the host instruction completes
//!   cleanly (the deadline thread re-applies `interrupt()` shortly after).

use std::cell::Cell;
use std::sync::atomic::{
    AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering, compiler_fence, fence,
};
use std::sync::{Arc, Mutex, Once};

use crate::abi::{GcStackChainNode, SafepointHeader, StoreState, TRAP_INTERRUPT_CODE};
use crate::config::RegisteredCodeRange;

#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub(crate) struct SigJmpBuf {
    // Linux glibc `sigjmp_buf` is 200 bytes on x86_64 and 312 bytes on aarch64;
    // Darwin uses 152 and 196 bytes respectively (libplatform setjmp.h).
    pub(crate) raw: [u64; 64],
}

impl Default for SigJmpBuf {
    fn default() -> Self {
        Self { raw: [0; 64] }
    }
}

#[cfg(unix)]
unsafe extern "C" {
    #[cfg_attr(target_os = "linux", link_name = "__sigsetjmp")]
    pub(crate) fn sigsetjmp(env: *mut SigJmpBuf, savemask: libc::c_int) -> libc::c_int;
    pub(crate) fn siglongjmp(env: *mut SigJmpBuf, val: libc::c_int) -> !;
}

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
std::arch::global_asm!(
    ".text",
    ".p2align 4",
    ".globl wtime_win_try_call",
    ".seh_proc wtime_win_try_call",
    "wtime_win_try_call:",
    "    sub rsp, 40",
    "    .seh_stackalloc 40",
    "    .seh_endprologue",
    "    mov [rcx + 0x00], rbx",
    "    mov [rcx + 0x08], rbp",
    "    mov [rcx + 0x10], rdi",
    "    mov [rcx + 0x18], rsi",
    "    mov [rcx + 0x20], r12",
    "    mov [rcx + 0x28], r13",
    "    mov [rcx + 0x30], r14",
    "    mov [rcx + 0x38], r15",
    "    lea rax, [rsp + 48]",
    "    mov [rcx + 0x40], rax",
    "    mov rax, [rsp + 40]",
    "    mov [rcx + 0x48], rax",
    "    stmxcsr [rcx + 0x50]",
    "    fnstcw [rcx + 0x54]",
    // Capture current CET user-mode Shadow Stack Pointer (`SSP`) into `[rcx + 0x58]`.
    // Architecturally a multi-byte NOP (`rax == 0`) on non-CET CPUs or when CET-SS is disabled;
    // when CET-SS is active, `[rax]` holds this function's exact return address on the shadow stack.
    "    xor eax, eax",
    "    rdsspq rax",
    "    mov [rcx + 0x58], rax",
    "    movups [rcx + 0x60], xmm6",
    "    movups [rcx + 0x70], xmm7",
    "    movups [rcx + 0x80], xmm8",
    "    movups [rcx + 0x90], xmm9",
    "    movups [rcx + 0xa0], xmm10",
    "    movups [rcx + 0xb0], xmm11",
    "    movups [rcx + 0xc0], xmm12",
    "    movups [rcx + 0xd0], xmm13",
    "    movups [rcx + 0xe0], xmm14",
    "    movups [rcx + 0xf0], xmm15",
    "    mov [rsp + 0x20], r9",
    "    mov byte ptr [r9], 1",
    "    mov rcx, r8",
    "    call rdx",
    "    mov r9, [rsp + 0x20]",
    "    mov byte ptr [r9], 0",
    "    xor eax, eax",
    "    add rsp, 40",
    "    ret",
    ".seh_endproc",
    ".p2align 4",
    ".globl wtime_win_longjmp",
    "wtime_win_longjmp:",
    "    endbr64",
    "    cld",
    "    mov eax, edx",
    "    test eax, eax",
    "    jnz 2f",
    "    mov eax, 1",
    "2:",
    "    mov rbx, [rcx + 0x00]",
    "    mov rbp, [rcx + 0x08]",
    "    mov rdi, [rcx + 0x10]",
    "    mov rsi, [rcx + 0x18]",
    "    mov r12, [rcx + 0x20]",
    "    mov r13, [rcx + 0x28]",
    "    mov r14, [rcx + 0x30]",
    "    mov r15, [rcx + 0x38]",
    "    ldmxcsr [rcx + 0x50]",
    "    fnclex",
    "    fldcw [rcx + 0x54]",
    "    movups xmm6, [rcx + 0x60]",
    "    movups xmm7, [rcx + 0x70]",
    "    movups xmm8, [rcx + 0x80]",
    "    movups xmm9, [rcx + 0x90]",
    "    movups xmm10, [rcx + 0xa0]",
    "    movups xmm11, [rcx + 0xb0]",
    "    movups xmm12, [rcx + 0xc0]",
    "    movups xmm13, [rcx + 0xd0]",
    "    movups xmm14, [rcx + 0xe0]",
    "    movups xmm15, [rcx + 0xf0]",
    "    mov r8, [rcx + 0x48]",
    "    mov r9, [rcx + 0x58]",
    "    test r9, r9",
    "    jz 5f",
    // CET shadow stack is active: unwind hardware `SSP` up to `saved_ssp` via `incsspq`
    // (in <= 255-entry steps so we never skip a shadow-stack guard page) and return via `ret`
    // so both `[rsp]` and `[SSP]` pop the matching return address atomically.
    "    xor r10d, r10d",
    "    rdsspq r10",
    "    sub r9, r10",
    "    jb 5f",
    "    je 4f",
    "    shr r9, 3",
    "3:",
    "    mov r11d, 255",
    "    cmp r9, r11",
    "    cmovb r11, r9",
    "    incsspq r11",
    "    sub r9, r11",
    "    jnz 3b",
    "4:",
    "    mov rsp, [rcx + 0x40]",
    "    sub rsp, 8",
    "    mov [rsp], r8",
    "    ret",
    "5:",
    "    mov rsp, [rcx + 0x40]",
    "    jmp r8",
);

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
unsafe extern "C" {
    fn wtime_win_try_call(
        env: *mut SigJmpBuf,
        body: unsafe extern "C" fn(*mut std::ffi::c_void),
        arg: *mut std::ffi::c_void,
        recovery_ready: *mut u8,
    ) -> i32;
    fn wtime_win_longjmp(env: *mut SigJmpBuf, val: i32) -> !;
}

/// Evaluates whether Windows CET trap recovery can proceed given the active CET policy and
/// whether dynamic EH continuation target registration succeeded.
#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
#[inline]
const fn windows_cet_trap_policy_ok(
    cet_active: bool,
    cet_strict: bool,
    eh_target_registered: bool,
) -> bool {
    !cet_active || eh_target_registered || !cet_strict
}

/// Ensures Windows CET shadow-stack trap recovery is ready before entering guest code.
///
/// When CET user-mode shadow stacks are active, registers `wtime_win_longjmp` once via
/// `SetProcessDynamicEHContinuationTargets` so Windows `NtContinue` allows VEH redirection
/// in both CET Compatibility Mode and CET Strict Mode, while `wtime_win_longjmp` unwinds the
/// hardware shadow stack (`RDSSPQ`/`INCSSPQ` + matching `ret`). Fails closed only if CET
/// Strict Mode is active and the OS actively rejects dynamic EH continuation registration.
#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
#[inline]
pub(crate) fn check_windows_cet_trap_compat() -> crate::Result<()> {
    if !crate::os_windows::is_cet_shadow_stack_active() {
        return Ok(());
    }
    static EH_TARGET_REGISTERED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let registered = *EH_TARGET_REGISTERED.get_or_init(|| {
        crate::os_windows::register_cet_eh_continuation_target(
            wtime_win_longjmp as *const () as usize,
        )
    });
    let strict = crate::os_windows::is_cet_shadow_stack_strict_mode();
    if !windows_cet_trap_policy_ok(true, strict, registered) {
        return Err(crate::Error::msg(
            "wtime-aot-host Windows trap recovery failed to register EH continuation target under CET strict mode",
        ));
    }
    Ok(())
}

/// Runs a non-dropping guest entry closure inside a Win64 `wtime_win_try_call` boundary.
///
/// Returns `Ok(Some(status))` on normal return, `Ok(None)` if `wtime_veh_handler` unwound via
/// `wtime_win_longjmp` (unwinding both the data stack and, when active, the hardware CET shadow
/// stack via `RDSSPQ`/`INCSSPQ` + `ret`), or `Err` if CET strict-mode EH continuation registration
/// was rejected by the OS. Using an opaque `extern "C"` call trampoline avoids any LLVM
/// `returns_twice` optimization hazard on Windows, and `wtime_win_try_call` publishes
/// `frame.recovery_ready = 1` strictly after saving every Win64 callee-saved register,
/// `XMM6..XMM15`, `rsp`, recovery `rip`, and CET `SSP`.
#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
#[inline(always)]
pub(crate) unsafe fn win_try_call<F: FnOnce() -> u32>(
    frame: *mut ActiveWasmFrame,
    f: F,
) -> crate::Result<Option<u32>> {
    check_windows_cet_trap_compat()?;
    struct Payload<F> {
        f: std::mem::MaybeUninit<F>,
        out: u32,
    }
    unsafe extern "C" fn thunk<F: FnOnce() -> u32>(arg: *mut std::ffi::c_void) {
        let p = unsafe { &mut *arg.cast::<Payload<F>>() };
        let f = unsafe { p.f.assume_init_read() };
        p.out = f();
    }
    let mut payload = Payload {
        f: std::mem::MaybeUninit::new(f),
        out: 0,
    };
    let jmp_buf = unsafe { std::ptr::addr_of_mut!((*frame).jmp_buf).cast::<SigJmpBuf>() };
    let ready_ptr = unsafe { (*std::ptr::addr_of!((*frame).recovery_ready)).as_ptr() };
    let trapped = unsafe {
        wtime_win_try_call(
            jmp_buf,
            thunk::<F>,
            std::ptr::addr_of_mut!(payload).cast::<std::ffi::c_void>(),
            ready_ptr,
        )
    };
    if trapped == 0 {
        Ok(Some(payload.out))
    } else {
        Ok(None)
    }
}

/// Maximum number of raw return/fault PCs recorded in-place during a signal trap.
pub(crate) const MAX_BACKTRACE_FRAMES: usize = 64;

/// Thread-local active Wasm invocation frame (linked list for arbitrary reentrancy).
#[repr(C)]
pub(crate) struct ActiveWasmFrame {
    pub(crate) prev: *mut ActiveWasmFrame,
    pub(crate) jmp_buf: std::mem::MaybeUninit<SigJmpBuf>,
    pub(crate) store_ptr: *mut StoreState,
    pub(crate) trap_code: u32,
    /// Set to `1` by `wtime_win_try_call` strictly AFTER saving all Win64 callee-saved GPRs,
    /// `XMM6..XMM15`, `rsp`, and recovery `rip` into `jmp_buf`, and cleared back to `0` before
    /// returning normally or when `wtime_veh_handler` redirects to `wtime_win_longjmp`.
    pub(crate) recovery_ready: AtomicU8,
    /// Set by `wtime_veh_handler` on `EXCEPTION_STACK_OVERFLOW` so the unwound caller restores
    /// the OS thread's `PAGE_GUARD` via `_resetstkoflw()` once back on safe stack space.
    #[cfg(windows)]
    pub(crate) os_stack_overflow: bool,
    /// Lower bound of the current OS thread stack (0 if unknown / custom fiber) for stack-guard classification.
    pub(crate) stack_lo: usize,
    /// Upper bound of the current OS thread stack (0 if unknown / custom fiber) for stack-scan validation.
    pub(crate) stack_hi: usize,
    /// Stamped Wasm stack floor (known readable lower bound when OS stack bounds are unavailable).
    pub(crate) stack_floor: usize,
    /// Pointer to the active `Store`'s pinned, sorted `RegisteredCodeRange` slice.
    /// Every entry's backing `LoadedSo` is retained by `StoreInner::instances` for the
    /// lifetime of this frame.
    pub(crate) code_ranges_ptr: AtomicUsize,
    /// Number of entries in `code_ranges_ptr`.
    pub(crate) code_ranges_len: AtomicUsize,
    /// Number of valid raw PCs recorded in `backtrace_pcs` on signal unwind (`0` on normal return).
    pub(crate) backtrace_len: usize,
    pub(crate) backtrace_pcs: std::mem::MaybeUninit<[usize; MAX_BACKTRACE_FRAMES]>,
}

/// Per-thread RAII alternate signal stack (`64 KiB` minimum) so genuine native stack overflows
/// execute `trap_signal_handler` via `SA_ONSTACK` cleanly instead of terminating the process.
#[cfg(unix)]
struct ThreadAltStack {
    buf: *mut libc::c_void,
    size: usize,
}

#[cfg(unix)]
impl ThreadAltStack {
    fn install_if_needed() -> Self {
        let mut old: libc::stack_t = unsafe { std::mem::zeroed() };
        if unsafe { libc::sigaltstack(std::ptr::null(), &mut old) } == 0
            && (old.ss_flags & libc::SS_DISABLE) == 0
            && !old.ss_sp.is_null()
            && old.ss_size > 0
        {
            // Thread already has an active alternate signal stack; leave it undisturbed.
            return Self {
                buf: std::ptr::null_mut(),
                size: 0,
            };
        }
        let size = (64 * 1024usize).max(libc::SIGSTKSZ);
        let buf = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if buf == libc::MAP_FAILED {
            return Self {
                buf: std::ptr::null_mut(),
                size: 0,
            };
        }
        let ss = libc::stack_t {
            ss_sp: buf,
            ss_flags: 0,
            ss_size: size,
        };
        if unsafe { libc::sigaltstack(&ss, std::ptr::null_mut()) } != 0 {
            unsafe {
                let _ = libc::munmap(buf, size);
            }
            return Self {
                buf: std::ptr::null_mut(),
                size: 0,
            };
        }
        Self { buf, size }
    }
}

#[cfg(unix)]
impl Drop for ThreadAltStack {
    fn drop(&mut self) {
        if !self.buf.is_null() && self.size > 0 {
            let mut cur: libc::stack_t = unsafe { std::mem::zeroed() };
            if unsafe { libc::sigaltstack(std::ptr::null(), &mut cur) } == 0
                && cur.ss_sp == self.buf
                && (cur.ss_flags & libc::SS_ONSTACK) == 0
            {
                let disable = libc::stack_t {
                    ss_sp: std::ptr::null_mut(),
                    ss_flags: libc::SS_DISABLE,
                    // macOS UNIX2003 sigaltstack validates ss_size >= MINSIGSTKSZ even when
                    // SS_DISABLE is set, returning ENOMEM if ss_size == 0.
                    ss_size: self.size.max(libc::SIGSTKSZ),
                };
                unsafe {
                    let _ = libc::sigaltstack(&disable, std::ptr::null_mut());
                }
            }
            unsafe {
                let _ = libc::munmap(self.buf, self.size);
            }
        }
    }
}

static NEXT_THREAD_ALTSTACK_TOKEN: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static ACTIVE_FRAME: Cell<*mut ActiveWasmFrame> = const { Cell::new(std::ptr::null_mut()) };
    #[cfg(unix)]
    static ALTSTACK_READY: Cell<bool> = const { Cell::new(false) };
    #[cfg(unix)]
    static THREAD_ALTSTACK: ThreadAltStack = ThreadAltStack::install_if_needed();
    #[cfg(windows)]
    static WIN_STACK_GUARANTEE_READY: Cell<bool> = const { Cell::new(false) };
    static THREAD_ALTSTACK_TOKEN: u64 = {
        ensure_thread_altstack();
        NEXT_THREAD_ALTSTACK_TOKEN.fetch_add(1, Ordering::Relaxed)
    };
}

/// Returns a unique per-OS-thread non-zero token, installing this thread's alternate signal
/// stack lazily on first call. Used by `StoreInner::prepare_guest_entry` so steady-state calls
/// validate both OS-thread identity and altstack readiness in a single TLS load.
#[inline(always)]
pub(crate) fn current_thread_altstack_token() -> u64 {
    THREAD_ALTSTACK_TOKEN.with(|&tok| tok)
}

#[cfg(unix)]
#[cold]
#[inline(never)]
fn install_thread_altstack_cold() {
    THREAD_ALTSTACK.with(|_| {});
}

#[cfg(windows)]
#[cold]
#[inline(never)]
fn install_win_stack_guarantee_cold() {
    crate::os_windows::ensure_thread_stack_guarantee(64 * 1024);
}

/// Ensures the current OS thread has an alternate signal stack (or Windows stack guarantee)
/// installed before entering guest code.
#[inline(always)]
pub(crate) fn ensure_thread_altstack() {
    #[cfg(unix)]
    {
        ALTSTACK_READY.with(|ready| {
            if !ready.get() {
                install_thread_altstack_cold();
                ready.set(true);
            }
        });
    }
    #[cfg(windows)]
    {
        WIN_STACK_GUARANTEE_READY.with(|ready| {
            if !ready.get() {
                install_win_stack_guarantee_cold();
                ready.set(true);
            }
        });
    }
}

/// Ensures the current Windows OS fiber reserves at least `64 KiB` of guaranteed recovery
/// stack space for Vectored Exception Handling on stack overflow.
///
/// Unlike [`ensure_thread_altstack`], this is never cached per OS thread because Windows
/// tracks `GuaranteedStackBytes` independently for each OS fiber stack.
#[cfg(windows)]
#[inline]
pub(crate) fn ensure_fiber_stack_guarantee() {
    crate::os_windows::ensure_thread_stack_guarantee(64 * 1024);
}

/// Returns `true` if the current OS thread currently has a live `ActiveWasmFrame` in TLS.
#[doc(hidden)]
#[inline]
pub fn has_active_wasm_frame() -> bool {
    !ACTIVE_FRAME.with(Cell::get).is_null()
}

/// Pushes an `ActiveWasmFrame` on the current thread before calling into Wasm machine code.
#[inline]
pub(crate) unsafe fn push_active_frame(frame: *mut ActiveWasmFrame) {
    ACTIVE_FRAME.with(|slot| {
        let prev = slot.get();
        // SAFETY: `frame` is stack-pinned for the duration of the Wasm call.
        unsafe { (*frame).prev = prev };
        slot.set(frame);
    });
    crate::fiber::on_push_active_frame(frame);
}

/// Pops the current `ActiveWasmFrame` on normal return OR after `siglongjmp` trap recovery.
#[inline]
pub(crate) unsafe fn pop_active_frame(frame: *mut ActiveWasmFrame) {
    crate::fiber::on_pop_active_frame(frame);
    ACTIVE_FRAME.with(|slot| {
        // SAFETY: `frame` was pushed by `push_active_frame`.
        let prev = unsafe { (*frame).prev };
        slot.set(prev);
    });
}

/// Temporarily detaches the active-frame chain segment `[ACTIVE_FRAME ..= base_frame]` belonging
/// to a suspending guest fiber, restoring the enclosing host thread's `ACTIVE_FRAME` pointer.
#[inline(always)]
pub(crate) unsafe fn suspend_active_frame_to(
    base_frame: *mut ActiveWasmFrame,
) -> *mut ActiveWasmFrame {
    ACTIVE_FRAME.with(|slot| {
        let head = slot.get();
        let host_prev = unsafe { (*base_frame).prev };
        unsafe { (*base_frame).prev = std::ptr::null_mut() };
        slot.set(host_prev);
        head
    })
}

/// Re-attaches a suspended guest fiber's detached active-frame segment `[head ..= base_frame]`
/// onto the current OS thread's `ACTIVE_FRAME` chain on fiber resume.
#[inline(always)]
pub(crate) unsafe fn resume_active_frame_chain(
    head: *mut ActiveWasmFrame,
    base_frame: *mut ActiveWasmFrame,
) {
    ACTIVE_FRAME.with(|slot| {
        let host_prev = slot.get();
        unsafe { (*base_frame).prev = host_prev };
        slot.set(head);
    });
}

/// Updates the pinned code-range slice pointer/length on every `ActiveWasmFrame` on the
/// current thread belonging to `store_ptr`, before the previous slice allocation is dropped.
pub(crate) unsafe fn update_active_frames_code_ranges(
    store_ptr: *mut StoreState,
    ptr: *const RegisteredCodeRange,
    len: usize,
) {
    ACTIVE_FRAME.with(|slot| {
        let mut cur = slot.get();
        while !cur.is_null() {
            // SAFETY: Every frame in the thread-local linked list is live on the current stack.
            let frame = unsafe { &*cur };
            if frame.store_ptr == store_ptr {
                // Clear length first so an asynchronous same-thread signal never observes a
                // mismatched `(ptr, len)` pair while updating the pointer.
                frame.code_ranges_len.store(0, Ordering::Release);
                compiler_fence(Ordering::SeqCst);
                frame.code_ranges_ptr.store(ptr as usize, Ordering::Relaxed);
                compiler_fence(Ordering::SeqCst);
                frame.code_ranges_len.store(len, Ordering::Release);
            }
            cur = frame.prev;
        }
    });
}

/// Resolves `pc` exclusively against the `Store`-pinned code ranges attached to `frame`
/// and any enclosing `ActiveWasmFrame` on the current thread.
///
/// Because every `ActiveWasmFrame` on the current thread's call stack keeps its owning
/// `Store` (and therefore every `Arc<ModuleInner>` / `LoadedSo` in its slice) alive for
/// the entire duration of the signal handler, any returned `safepoint_header` and code
/// range is guaranteed mapped and readable.
#[cfg(any(
    test,
    all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "windows", target_arch = "x86_64")
))]
#[inline]
unsafe fn lookup_pinned_code_range(
    mut frame: *mut ActiveWasmFrame,
    pc: usize,
) -> Option<(usize, usize, *const SafepointHeader)> {
    let mut last_ptr = 0usize;
    let mut last_len = 0usize;
    while !frame.is_null() {
        // SAFETY: `frame` is live on the current thread's call stack.
        let f = unsafe { &*frame };
        let len = f.code_ranges_len.load(Ordering::Acquire);
        if len != 0 {
            let ptr = f.code_ranges_ptr.load(Ordering::Relaxed);
            if ptr != 0 && (ptr != last_ptr || len != last_len) {
                last_ptr = ptr;
                last_len = len;
                // SAFETY: `ptr..ptr + len` points to `StoreInner::pinned_code_ranges`, which
                // stays allocated and immutable while this frame is active.
                let ranges =
                    unsafe { std::slice::from_raw_parts(ptr as *const RegisteredCodeRange, len) };
                let idx = ranges.partition_point(|r| r.code_end <= pc);
                if let Some(r) = ranges.get(idx)
                    && pc >= r.code_start
                    && pc < r.code_end
                {
                    return Some((r.code_start, r.code_end, r.safepoint_header));
                }
            }
        }
        frame = f.prev;
    }
    None
}

// ---- Lock-free signal-safe global registries ----
// Signal handlers cannot acquire `Mutex`! We maintain compact fixed-capacity atomic-published
// snapshots (updated under a write mutex outside signal handlers; read lock-free inside handlers).

const MAX_GLOBAL_CODE_RANGES: usize = 4096;
const MAX_INTERRUPT_RANGES: usize = 4096;

struct AddrRange {
    seq: AtomicU64,
    start: AtomicUsize,
    end: AtomicUsize,
}

impl AddrRange {
    const fn empty() -> Self {
        Self {
            seq: AtomicU64::new(0),
            start: AtomicUsize::new(0),
            end: AtomicUsize::new(0),
        }
    }

    // Only the writer holding FREE_CODE_SLOTS may publish this slot.
    fn publish(&self, start: usize, end: usize) {
        let seq = self.seq.load(Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(1), Ordering::Release);
        fence(Ordering::Release);
        self.start.store(start, Ordering::Relaxed);
        self.end.store(end, Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(2), Ordering::Release);
    }

    fn contains(&self, pc: usize) -> bool {
        // A signal can interrupt the writer itself, so retries must be bounded.
        for _ in 0..64 {
            let seq = self.seq.load(Ordering::Acquire);
            if seq & 1 == 0 {
                let start = self.start.load(Ordering::Relaxed);
                let end = self.end.load(Ordering::Relaxed);
                fence(Ordering::Acquire);
                if self.seq.load(Ordering::Acquire) == seq {
                    return start != 0 && start <= pc && pc < end;
                }
            }
            std::hint::spin_loop();
        }
        false
    }
}

static CODE_TABLE: [AddrRange; MAX_GLOBAL_CODE_RANGES] =
    [const { AddrRange::empty() }; MAX_GLOBAL_CODE_RANGES];
static CODE_HIGH_WATER: AtomicUsize = AtomicUsize::new(0);
static FREE_CODE_SLOTS: Mutex<Vec<usize>> = Mutex::new(Vec::new());

pub(crate) fn register_global_code_range(start: usize, end: usize) -> crate::Result<usize> {
    ensure_signal_handlers_installed();
    let mut free = FREE_CODE_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
    let high_water = CODE_HIGH_WATER.load(Ordering::Relaxed);
    let slot = free.pop().unwrap_or(high_water);
    let range = CODE_TABLE
        .get(slot)
        .ok_or_else(|| crate::Error::msg("StoreCdylib signal code range registry is full"))?;
    range.publish(start, end);
    if slot == high_water {
        CODE_HIGH_WATER.store(slot + 1, Ordering::Release);
    }
    Ok(slot)
}

pub(crate) fn unregister_global_code_range(slot: usize) {
    let mut free = FREE_CODE_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
    CODE_TABLE[slot].publish(0, 0);
    free.push(slot);
}

/// Address-range-only fallback predicate for faulting-PC classification; never exposes or
/// dereferences unpinned module metadata or instruction bytes.
#[inline]
fn is_in_wasm_code(pc: usize) -> bool {
    for r in &CODE_TABLE[..CODE_HIGH_WATER.load(Ordering::Acquire)] {
        if r.contains(pc) {
            return true;
        }
    }
    false
}

/// Returns `true` iff `pc` falls inside a compiled Wasm code range pinned on `frame`
/// or registered in the global Wasm code-range table.
#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
#[inline]
unsafe fn is_registered_code_pc(frame: *mut ActiveWasmFrame, pc: usize) -> bool {
    if frame.is_null() {
        return false;
    }
    (unsafe { lookup_pinned_code_range(frame, pc).is_some() }) || is_in_wasm_code(pc)
}

/// Gate for Windows VEH trap/stack-overflow recovery.
///
/// Requires both:
/// 1. `frame` is non-null and `wtime_win_try_call` has completely populated `jmp_buf`
///    (`recovery_ready == 1`), and
/// 2. the faulting `pc` lies strictly inside registered Wasm guest code so faults or stack
///    overflows inside Rust host frames (which may hold mutex guards / `Drop` frames) are never
///    longjmp'd over.
#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
#[inline]
unsafe fn can_recover_windows_trap(frame: *mut ActiveWasmFrame, pc: usize) -> bool {
    if frame.is_null() {
        return false;
    }
    if unsafe { (*frame).recovery_ready.load(Ordering::Acquire) } != 1 {
        return false;
    }
    unsafe { is_registered_code_pc(frame, pc) }
}

/// Signal-safe entry representing one currently `PROT_NONE`-protected Store memory region.
struct InterruptRangeSlot {
    start: AtomicUsize,
    len: AtomicUsize,
    armed: AtomicBool,
}

impl InterruptRangeSlot {
    const fn empty() -> Self {
        Self {
            start: AtomicUsize::new(0),
            len: AtomicUsize::new(0),
            armed: AtomicBool::new(false),
        }
    }
}

static INTERRUPT_SLOTS: [InterruptRangeSlot; MAX_INTERRUPT_RANGES] =
    [const { InterruptRangeSlot::empty() }; MAX_INTERRUPT_RANGES];

/// Maximum number of concurrent Stores with active hardware write-watch during incremental GC.
const MAX_GC_WRITE_WATCH_SLOTS: usize = 256;

/// Pre-allocated async-signal-safe backup storage owned by `GcHeap` for the duration of an
/// armed incremental GC write-watch window.
///
/// On the first write to each watched Old-gen page (via either a guest signal/VEH fault or host
/// `unprotect_gc_write_watch_range`), the pre-write page bytes are copied once into `backup_buf`
/// so STW Remark can trace overwritten Old-to-Old references under true Yuasa SATB semantics.
pub(crate) struct GcWriteWatchBackup {
    pub(crate) page_saved_bitmap_ptr: *const AtomicU64,
    pub(crate) page_saved_bitmap_len: usize,
    pub(crate) backup_buf_ptr: *mut u8,
    pub(crate) saved_page_addrs_ptr: *const AtomicUsize,
    pub(crate) backup_capacity: usize,
}

/// Signal-safe entry representing one active `PROT_READ`/`PAGE_READONLY` Old-gen write-watch
/// window used during incremental tri-color Major GC marking.
struct GcWriteWatchSlot {
    old_start: AtomicUsize,
    old_len: AtomicUsize,
    card_start: AtomicUsize,
    card_len: AtomicUsize,
    page_size: AtomicUsize,
    page_saved_bitmap_ptr: AtomicUsize,
    page_saved_bitmap_len: AtomicUsize,
    backup_buf_ptr: AtomicUsize,
    saved_page_addrs_ptr: AtomicUsize,
    backup_capacity: AtomicUsize,
    saved_count: AtomicUsize,
    overflowed: AtomicBool,
    armed: AtomicBool,
}

impl GcWriteWatchSlot {
    const fn empty() -> Self {
        Self {
            old_start: AtomicUsize::new(0),
            old_len: AtomicUsize::new(0),
            card_start: AtomicUsize::new(0),
            card_len: AtomicUsize::new(0),
            page_size: AtomicUsize::new(4096),
            page_saved_bitmap_ptr: AtomicUsize::new(0),
            page_saved_bitmap_len: AtomicUsize::new(0),
            backup_buf_ptr: AtomicUsize::new(0),
            saved_page_addrs_ptr: AtomicUsize::new(0),
            backup_capacity: AtomicUsize::new(0),
            saved_count: AtomicUsize::new(0),
            overflowed: AtomicBool::new(false),
            armed: AtomicBool::new(false),
        }
    }
}

static GC_WRITE_WATCH_SLOTS: [GcWriteWatchSlot; MAX_GC_WRITE_WATCH_SLOTS] =
    [const { GcWriteWatchSlot::empty() }; MAX_GC_WRITE_WATCH_SLOTS];

/// Fast-path counter checked in `trap_signal_handler` / `wtime_veh_handler` (`0` = zero scan cost).
static GC_WRITE_WATCH_ACTIVE_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Async-signal-safe, lock-free pre-write page snapshot helper.
///
/// Atomically claims the page's bit in `page_saved_bitmap`; on the first write to `page_base`,
/// copies the intact pre-write `page_sz` bytes into `backup_buf` BEFORE RW permissions are
/// restored. If the bounded backup buffer is full, records `overflowed = true`.
#[inline]
unsafe fn backup_write_watch_page(
    slot: &GcWriteWatchSlot,
    old_start: usize,
    page_sz: usize,
    page_base: usize,
) {
    let page_idx = (page_base - old_start) / page_sz;
    let bitmap_ptr = slot.page_saved_bitmap_ptr.load(Ordering::Acquire) as *const AtomicU64;
    let bitmap_len = slot.page_saved_bitmap_len.load(Ordering::Acquire);
    let word_idx = page_idx >> 6;
    if bitmap_ptr.is_null() || word_idx >= bitmap_len {
        slot.overflowed.store(true, Ordering::Release);
        return;
    }
    let bit_mask = 1u64 << (page_idx & 63);
    let prev = unsafe { &*bitmap_ptr.add(word_idx) }.fetch_or(bit_mask, Ordering::AcqRel);
    if (prev & bit_mask) != 0 {
        return;
    }
    let cap = slot.backup_capacity.load(Ordering::Acquire);
    let idx = slot.saved_count.fetch_add(1, Ordering::AcqRel);
    if idx >= cap {
        slot.overflowed.store(true, Ordering::Release);
        return;
    }
    let buf_ptr = slot.backup_buf_ptr.load(Ordering::Acquire) as *mut u8;
    let addrs_ptr = slot.saved_page_addrs_ptr.load(Ordering::Acquire) as *const AtomicUsize;
    if buf_ptr.is_null() || addrs_ptr.is_null() {
        slot.overflowed.store(true, Ordering::Release);
        return;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(page_base as *const u8, buf_ptr.add(idx * page_sz), page_sz);
        (&*addrs_ptr.add(idx)).store(page_base, Ordering::Release);
    }
}

#[cfg(any(
    all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "windows", target_arch = "x86_64")
))]
#[inline]
fn mark_overlapping_gc_write_watch_overflowed(start: usize, len: usize) {
    if GC_WRITE_WATCH_ACTIVE_COUNT.load(Ordering::Acquire) == 0 || start == 0 || len == 0 {
        return;
    }
    let end = start.saturating_add(len);
    for slot in &GC_WRITE_WATCH_SLOTS {
        if !slot.armed.load(Ordering::Acquire) {
            continue;
        }
        let ws = slot.old_start.load(Ordering::Acquire);
        let wl = slot.old_len.load(Ordering::Acquire);
        if ws != 0 && wl != 0 && start < ws.saturating_add(wl) && end > ws {
            slot.overflowed.store(true, Ordering::Release);
        }
    }
}

/// Arms a global `GC_WRITE_WATCH_SLOTS` entry over `[old_start, old_start + old_len)`.
/// Callers must hold the Store's `InterruptState::mu` so interrupt protection changes cannot race.
unsafe fn arm_gc_write_watch_slot(
    old_start: usize,
    old_len: usize,
    card_start: usize,
    card_len: usize,
    backup: GcWriteWatchBackup,
) -> Option<usize> {
    if old_start == 0 || old_len == 0 {
        return None;
    }
    ensure_signal_handlers_installed();
    let page_sz = crate::memory::host_page_size().max(4096);
    for (i, slot) in GC_WRITE_WATCH_SLOTS.iter().enumerate() {
        if slot.old_len.load(Ordering::Relaxed) == 0
            && slot
                .old_len
                .compare_exchange(0, old_len, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            slot.old_start.store(old_start, Ordering::Relaxed);
            slot.card_start.store(card_start, Ordering::Relaxed);
            slot.card_len.store(card_len, Ordering::Relaxed);
            slot.page_size.store(page_sz, Ordering::Relaxed);
            slot.page_saved_bitmap_ptr
                .store(backup.page_saved_bitmap_ptr as usize, Ordering::Relaxed);
            slot.page_saved_bitmap_len
                .store(backup.page_saved_bitmap_len, Ordering::Relaxed);
            slot.backup_buf_ptr
                .store(backup.backup_buf_ptr as usize, Ordering::Relaxed);
            slot.saved_page_addrs_ptr
                .store(backup.saved_page_addrs_ptr as usize, Ordering::Relaxed);
            slot.backup_capacity
                .store(backup.backup_capacity, Ordering::Relaxed);
            slot.saved_count.store(0, Ordering::Relaxed);
            slot.overflowed.store(false, Ordering::Relaxed);
            GC_WRITE_WATCH_ACTIVE_COUNT.fetch_add(1, Ordering::AcqRel);
            slot.armed.store(true, Ordering::Release);

            #[cfg(unix)]
            let ok = unsafe {
                libc::mprotect(old_start as *mut libc::c_void, old_len, libc::PROT_READ) == 0
            };
            #[cfg(windows)]
            let ok = unsafe {
                crate::os_windows::protect_readonly(old_start as *mut std::ffi::c_void, old_len)
            };
            #[cfg(not(any(unix, windows)))]
            let ok = false;

            if !ok {
                slot.armed.store(false, Ordering::Release);
                GC_WRITE_WATCH_ACTIVE_COUNT.fetch_sub(1, Ordering::AcqRel);
                slot.old_start.store(0, Ordering::Release);
                slot.page_saved_bitmap_ptr.store(0, Ordering::Release);
                slot.page_saved_bitmap_len.store(0, Ordering::Release);
                slot.backup_buf_ptr.store(0, Ordering::Release);
                slot.saved_page_addrs_ptr.store(0, Ordering::Release);
                slot.backup_capacity.store(0, Ordering::Release);
                slot.saved_count.store(0, Ordering::Release);
                slot.overflowed.store(false, Ordering::Release);
                slot.old_len.store(0, Ordering::Release);
                return None;
            }
            return Some(i);
        }
    }
    None
}

/// Disarms `slot_idx`, restores RW permissions on `[old_start, old_start + old_len)`, and returns
/// `(saved_page_count, overflowed)`.
unsafe fn disarm_gc_write_watch_slot(
    slot_idx: usize,
    old_start: usize,
    old_len: usize,
) -> (usize, bool) {
    if let Some(slot) = GC_WRITE_WATCH_SLOTS.get(slot_idx)
        && slot.armed.swap(false, Ordering::AcqRel)
    {
        GC_WRITE_WATCH_ACTIVE_COUNT.fetch_sub(1, Ordering::AcqRel);
        if old_start != 0 && old_len != 0 {
            #[cfg(unix)]
            unsafe {
                let _ = libc::mprotect(
                    old_start as *mut libc::c_void,
                    old_len,
                    libc::PROT_READ | libc::PROT_WRITE,
                );
            }
            #[cfg(windows)]
            unsafe {
                let _ = crate::os_windows::protect_rw(old_start as *mut std::ffi::c_void, old_len);
            }
        }
        let cap = slot.backup_capacity.load(Ordering::Acquire);
        let saved_count = slot.saved_count.load(Ordering::Acquire).min(cap);
        let overflowed = slot.overflowed.load(Ordering::Acquire);
        slot.old_start.store(0, Ordering::Release);
        slot.card_start.store(0, Ordering::Release);
        slot.card_len.store(0, Ordering::Release);
        slot.page_saved_bitmap_ptr.store(0, Ordering::Release);
        slot.page_saved_bitmap_len.store(0, Ordering::Release);
        slot.backup_buf_ptr.store(0, Ordering::Release);
        slot.saved_page_addrs_ptr.store(0, Ordering::Release);
        slot.backup_capacity.store(0, Ordering::Release);
        slot.saved_count.store(0, Ordering::Release);
        slot.overflowed.store(false, Ordering::Release);
        slot.old_len.store(0, Ordering::Release);
        return (saved_count, overflowed);
    }
    (0, false)
}

/// Returns `(saved_page_count, overflowed)` for an active GC write-watch slot.
pub(crate) fn gc_write_watch_saved_progress(slot_idx: usize) -> (usize, bool) {
    if let Some(slot) = GC_WRITE_WATCH_SLOTS.get(slot_idx)
        && slot.armed.load(Ordering::Acquire)
    {
        let cap = slot.backup_capacity.load(Ordering::Acquire);
        let saved_count = slot.saved_count.load(Ordering::Acquire).min(cap);
        let overflowed = slot.overflowed.load(Ordering::Acquire);
        return (saved_count, overflowed);
    }
    (0, false)
}

/// Snapshots any not-yet-backed-up pages overlapping `[addr, addr + byte_len)` inside an armed
/// write-watch window, restores RW permissions on those pages, and marks their covering 512-byte
/// cards dirty.
pub(crate) unsafe fn unprotect_gc_write_watch_range(
    slot_idx: usize,
    old_start: usize,
    old_len: usize,
    card_start: usize,
    card_len: usize,
    addr: usize,
    byte_len: usize,
) {
    if old_len == 0 || byte_len == 0 {
        return;
    }
    let watch_end = old_start.saturating_add(old_len);
    let range_end = addr.saturating_add(byte_len);
    if range_end <= old_start || addr >= watch_end {
        return;
    }
    let page_sz = crate::memory::host_page_size().max(4096);
    let p_start = addr.max(old_start) & !(page_sz - 1);
    let p_end = range_end
        .min(watch_end)
        .next_multiple_of(page_sz)
        .min(watch_end);
    if p_end <= p_start {
        return;
    }
    if let Some(slot) = GC_WRITE_WATCH_SLOTS.get(slot_idx)
        && slot.armed.load(Ordering::Acquire)
    {
        let mut page_base = p_start;
        while page_base < p_end {
            unsafe { backup_write_watch_page(slot, old_start, page_sz, page_base) };
            page_base += page_sz;
        }
    }
    let first_card = (p_start - old_start) >> 9;
    let end_card = ((p_end - old_start) >> 9).min(card_len);
    for ci in first_card..end_card {
        unsafe {
            *(card_start as *mut u8).add(ci) = 1;
        }
    }
    #[cfg(unix)]
    unsafe {
        let _ = libc::mprotect(
            p_start as *mut libc::c_void,
            p_end - p_start,
            libc::PROT_READ | libc::PROT_WRITE,
        );
    }
    #[cfg(windows)]
    unsafe {
        let _ = crate::os_windows::protect_rw(p_start as *mut std::ffi::c_void, p_end - p_start);
    }
}

/// Signal/VEH helper: if `fault_addr` falls inside any armed `GC_WRITE_WATCH_SLOTS` entry,
/// snapshots the faulting page's pre-write bytes (once per page), marks its 512-byte cards dirty,
/// restores RW on that single page, and returns `true`.
#[cfg(any(
    all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "windows", target_arch = "x86_64")
))]
#[inline]
unsafe fn handle_gc_write_watch_fault(fault_addr: usize) -> bool {
    if fault_addr == 0 || GC_WRITE_WATCH_ACTIVE_COUNT.load(Ordering::Acquire) == 0 {
        return false;
    }
    for slot in &GC_WRITE_WATCH_SLOTS {
        if !slot.armed.load(Ordering::Acquire) {
            continue;
        }
        let s = slot.old_start.load(Ordering::Acquire);
        let len = slot.old_len.load(Ordering::Acquire);
        if s != 0 && len != 0 && fault_addr >= s && fault_addr < s.saturating_add(len) {
            let page_sz = slot.page_size.load(Ordering::Relaxed);
            let page_base = fault_addr & !(page_sz - 1);
            // Snapshot exact pre-write bytes BEFORE restoring RW permissions so Yuasa SATB
            // Remark sees every reference that existed in Old Space at mark start.
            unsafe { backup_write_watch_page(slot, s, page_sz, page_base) };
            let first_card = (page_base - s) >> 9;
            let num_cards = page_sz >> 9;
            let card_start = slot.card_start.load(Ordering::Acquire);
            let card_len = slot.card_len.load(Ordering::Acquire);
            for k in 0..num_cards {
                let ci = first_card + k;
                if ci < card_len {
                    unsafe {
                        *(card_start as *mut u8).add(ci) = 1;
                    }
                }
            }
            #[cfg(unix)]
            unsafe {
                let _ = libc::mprotect(
                    page_base as *mut libc::c_void,
                    page_sz,
                    libc::PROT_READ | libc::PROT_WRITE,
                );
            }
            #[cfg(windows)]
            unsafe {
                let _ = crate::os_windows::protect_rw(page_base as *mut std::ffi::c_void, page_sz);
            }
            return true;
        }
    }
    false
}

/// Allocates a global signal-safe slot for a Store's interruptible range.
fn alloc_interrupt_slot(start: usize, len: usize) -> Option<usize> {
    for (i, slot) in INTERRUPT_SLOTS.iter().enumerate() {
        if slot.len.load(Ordering::Relaxed) == 0
            && slot
                .len
                .compare_exchange(0, len.max(1), Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            slot.start.store(start, Ordering::Release);
            slot.armed.store(false, Ordering::Release);
            return Some(i);
        }
    }
    None
}

fn free_interrupt_slot(idx: usize) {
    if let Some(slot) = INTERRUPT_SLOTS.get(idx) {
        slot.armed.store(false, Ordering::Release);
        slot.start.store(0, Ordering::Release);
        slot.len.store(0, Ordering::Release);
    }
}

struct InterruptProtectedState {
    regions: Vec<InterruptRegion>,
    /// Active incremental GC Old-gen write-watch range `(old_start, old_len)` registered on this
    /// Store, serialized under `InterruptState::mu` against `interrupt()` / `cancel()` /
    /// `restore_all_rw()` so cancelling an interrupt cannot silently disable GC write-watch.
    gc_write_watch: Option<(usize, usize)>,
}

/// Internal shared state behind `InterruptHandle`.
pub(crate) struct InterruptState {
    mu: Mutex<InterruptProtectedState>,
    interrupt_code: AtomicU32,
    manual_interrupted: AtomicBool,
    epoch_interrupted: AtomicBool,
    /// `true` whenever `interrupt()` has `PROT_NONE`'d one or more regions and they have not yet
    /// been restored via `cancel()` or `restore_all_rw()`. Lets `restore_all_rw()` skip locking
    /// and `mprotect` completely on the hot GC path when no interrupt has fired.
    any_protected: AtomicBool,
    /// Monotonic counter incremented on EVERY interrupt protection transition (`interrupt()`,
    /// `cancel()`, and `restore_all_rw()` when protected), so incremental GC marking observes
    /// both arming and cancellation races and falls back to full card rescanning at Remark.
    prot_change_count: AtomicU64,
}

struct InterruptRegion {
    base: usize,
    /// Committed RW prefix bytes that `interrupt()` revokes and `cancel()` restores.
    rw_len: usize,
    slot_idx: usize,
}

impl Drop for InterruptState {
    fn drop(&mut self) {
        let state = self.mu.get_mut().unwrap_or_else(|e| e.into_inner());
        for r in state.regions.drain(..) {
            free_interrupt_slot(r.slot_idx);
        }
    }
}

/// Handle allowing another thread to asynchronously preempt a `Store`'s Wasm execution with `Trap::Interrupt`.
#[derive(Clone)]
pub struct InterruptHandle {
    pub(crate) state: Arc<InterruptState>,
}

impl InterruptHandle {
    pub(crate) fn new() -> Self {
        ensure_signal_handlers_installed();
        Self {
            state: Arc::new(InterruptState {
                mu: Mutex::new(InterruptProtectedState {
                    regions: Vec::new(),
                    gc_write_watch: None,
                }),
                interrupt_code: AtomicU32::new(0),
                manual_interrupted: AtomicBool::new(false),
                epoch_interrupted: AtomicBool::new(false),
                any_protected: AtomicBool::new(false),
                prot_change_count: AtomicU64::new(0),
            }),
        }
    }

    /// The Store retains the Arc behind this word for the lifetime of every instance.
    pub(crate) fn poll_word(&self) -> *const u32 {
        self.state.interrupt_code.as_ptr()
    }

    /// Registers or updates an interruptible committed RW memory range `[base, base + rw_len)`.
    pub(crate) fn set_region(&self, base: usize, rw_len: usize) {
        let mut guard = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = guard.regions.iter_mut().find(|r| r.base == base) {
            r.rw_len = rw_len;
            INTERRUPT_SLOTS[r.slot_idx]
                .len
                .store(rw_len.max(1), Ordering::Release);
            return;
        }
        // Without a recovery slot this region must stay accessible. Native loop
        // polling still preempts execution, and the next growth can retry.
        let Some(slot_idx) = alloc_interrupt_slot(base, rw_len) else {
            return;
        };
        guard.regions.push(InterruptRegion {
            base,
            rw_len,
            slot_idx,
        });
    }

    /// Unregisters a memory range before `munmap`.
    pub(crate) fn remove_region(&self, base: usize) {
        let mut guard = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = guard.regions.iter().position(|r| r.base == base) {
            let r = guard.regions.swap_remove(pos);
            free_interrupt_slot(r.slot_idx);
        }
    }

    /// Restores RW permissions on all protected regions while holding `mu`, then re-applies
    /// `PROT_READ` to any active GC write-watch range so interrupt cancellation never silently
    /// disables incremental GC write tracking.
    fn restore_regions_under_lock(&self, guard: &InterruptProtectedState) {
        self.state.prot_change_count.fetch_add(1, Ordering::AcqRel);
        for r in guard.regions.iter() {
            if r.base == 0 || r.rw_len == 0 {
                continue;
            }
            INTERRUPT_SLOTS[r.slot_idx]
                .armed
                .store(false, Ordering::Release);
            // SAFETY: Restores RW permissions on the Store's own committed mapping.
            #[cfg(unix)]
            unsafe {
                let _ = libc::mprotect(
                    r.base as *mut libc::c_void,
                    r.rw_len,
                    libc::PROT_READ | libc::PROT_WRITE,
                );
            }
            #[cfg(windows)]
            unsafe {
                let _ = crate::os_windows::protect_rw(r.base as *mut std::ffi::c_void, r.rw_len);
            }
        }
        self.state.any_protected.store(false, Ordering::Release);
        if let Some((ww_start, ww_len)) = guard.gc_write_watch
            && ww_start != 0
            && ww_len != 0
        {
            #[cfg(unix)]
            unsafe {
                let _ = libc::mprotect(ww_start as *mut libc::c_void, ww_len, libc::PROT_READ);
            }
            #[cfg(windows)]
            unsafe {
                let _ =
                    crate::os_windows::protect_readonly(ww_start as *mut std::ffi::c_void, ww_len);
            }
        }
    }

    /// Preempts Wasm code executing in the target `Store` by removing access to its GC heap and
    /// private linear memories. Safe to call repeatedly from any thread.
    pub fn interrupt(&self) {
        let guard = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        self.state.manual_interrupted.store(true, Ordering::Relaxed);
        self.state
            .interrupt_code
            .store(TRAP_INTERRUPT_CODE, Ordering::Release);
        self.state.any_protected.store(true, Ordering::Release);
        self.state.prot_change_count.fetch_add(1, Ordering::AcqRel);
        for r in guard.regions.iter() {
            if r.base == 0 || r.rw_len == 0 {
                continue;
            }
            let slot = &INTERRUPT_SLOTS[r.slot_idx];
            slot.start.store(r.base, Ordering::Relaxed);
            slot.len.store(r.rw_len, Ordering::Relaxed);
            slot.armed.store(true, Ordering::Release);
            // SAFETY: `[r.base, r.base + r.rw_len)` is a live committed RW region owned by the Store.
            #[cfg(unix)]
            unsafe {
                let _ = libc::mprotect(r.base as *mut libc::c_void, r.rw_len, libc::PROT_NONE);
            }
            #[cfg(windows)]
            unsafe {
                let _ =
                    crate::os_windows::protect_noaccess(r.base as *mut std::ffi::c_void, r.rw_len);
            }
        }
    }

    /// Withdraws any pending manual interrupt and restores RW access to all protected Store regions
    /// (preserving any active incremental GC write-watch read-only protection).
    pub fn cancel(&self) {
        let guard = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        self.state
            .manual_interrupted
            .store(false, Ordering::Relaxed);
        let code = if self.state.epoch_interrupted.load(Ordering::Relaxed) {
            TRAP_INTERRUPT_CODE
        } else {
            0
        };
        self.state.interrupt_code.store(code, Ordering::Release);
        if !self.state.any_protected.load(Ordering::Acquire) {
            return;
        }
        self.restore_regions_under_lock(&guard);
    }

    /// Arms epoch-driven interruption on the Store's polled interrupt word without syscalls.
    pub(crate) fn trigger_epoch_interrupt(&self) {
        let _guard = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        self.state.epoch_interrupted.store(true, Ordering::Relaxed);
        self.state
            .interrupt_code
            .store(TRAP_INTERRUPT_CODE, Ordering::Release);
    }

    /// Clears epoch-driven interruption while preserving any independent manual `interrupt()`.
    pub(crate) fn clear_epoch_interrupt(&self) {
        let _guard = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        self.state.epoch_interrupted.store(false, Ordering::Relaxed);
        let code = if self.state.manual_interrupted.load(Ordering::Relaxed) {
            TRAP_INTERRUPT_CODE
        } else {
            0
        };
        self.state.interrupt_code.store(code, Ordering::Release);
    }

    /// Returns `true` if `interrupt()` ever transitioned any Store memory region's protection.
    #[inline]
    #[cfg(unix)]
    pub(crate) fn ever_protected(&self) -> bool {
        self.state.prot_change_count.load(Ordering::Acquire) != 0
    }

    /// Restores RW permissions on all regions after trapping or before host GC/memory operations
    /// (preserving any active incremental GC write-watch read-only protection).
    #[inline]
    pub(crate) fn restore_all_rw(&self) {
        if !self.state.any_protected.load(Ordering::Acquire) && !self.is_interrupted() {
            return;
        }
        let guard = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        if !self.state.any_protected.load(Ordering::Acquire) {
            return;
        }
        self.restore_regions_under_lock(&guard);
    }

    /// Atomically clears any pending interrupt `PROT_NONE`, samples the protection-change baseline
    /// counter, and arms hardware GC write-watch on `[old_start, old_start + old_len)` under
    /// `InterruptState::mu`.
    ///
    /// Returns `(Some(slot_idx), baseline)` on success, or `(None, baseline)` when write-watch
    /// could not be armed (caller falls back to conservative full-card rescanning).
    pub(crate) unsafe fn arm_gc_write_watch(
        &self,
        old_start: usize,
        old_len: usize,
        card_start: usize,
        card_len: usize,
        backup: GcWriteWatchBackup,
    ) -> (Option<usize>, u64) {
        let mut guard = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        if self.state.any_protected.load(Ordering::Acquire) {
            self.restore_regions_under_lock(&guard);
        }
        let baseline = self.state.prot_change_count.load(Ordering::Acquire);
        let slot_idx =
            unsafe { arm_gc_write_watch_slot(old_start, old_len, card_start, card_len, backup) };
        if slot_idx.is_some() {
            guard.gc_write_watch = Some((old_start, old_len));
        }
        (slot_idx, baseline)
    }

    /// Disarms hardware GC write-watch under `InterruptState::mu`, restores RW permissions on
    /// `[old_start, old_start + old_len)`, and returns `(saved_page_count, overflowed, prot_count)`.
    pub(crate) unsafe fn disarm_gc_write_watch(
        &self,
        slot_idx: usize,
        old_start: usize,
        old_len: usize,
    ) -> (usize, bool, u64) {
        let mut guard = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        guard.gc_write_watch = None;
        let (saved_count, overflowed) =
            unsafe { disarm_gc_write_watch_slot(slot_idx, old_start, old_len) };
        let prot_count = self.state.prot_change_count.load(Ordering::Acquire);
        (saved_count, overflowed, prot_count)
    }

    #[inline]
    pub fn is_interrupted(&self) -> bool {
        self.state.interrupt_code.load(Ordering::Acquire) != 0
    }

    #[inline]
    pub(crate) fn prot_change_count(&self) -> u64 {
        self.state.prot_change_count.load(Ordering::Acquire)
    }
}

// ---- Process-wide signal / VEH installation ----

static INSTALL_ONCE: Once = Once::new();
#[cfg(unix)]
static mut PREV_SIGSEGV: libc::sigaction = unsafe { std::mem::zeroed() };
#[cfg(unix)]
static mut PREV_SIGBUS: libc::sigaction = unsafe { std::mem::zeroed() };
#[cfg(unix)]
static mut PREV_SIGFPE: libc::sigaction = unsafe { std::mem::zeroed() };
#[cfg(unix)]
static mut PREV_SIGILL: libc::sigaction = unsafe { std::mem::zeroed() };
#[cfg(all(unix, target_arch = "aarch64"))]
static mut PREV_SIGTRAP: libc::sigaction = unsafe { std::mem::zeroed() };

#[cfg(unix)]
pub(crate) fn ensure_signal_handlers_installed() {
    INSTALL_ONCE.call_once(|| unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = trap_signal_handler as *const () as usize;
        sa.sa_flags = libc::SA_SIGINFO | libc::SA_NODEFER | libc::SA_ONSTACK;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGSEGV, &sa, std::ptr::addr_of_mut!(PREV_SIGSEGV));
        libc::sigaction(libc::SIGBUS, &sa, std::ptr::addr_of_mut!(PREV_SIGBUS));
        libc::sigaction(libc::SIGFPE, &sa, std::ptr::addr_of_mut!(PREV_SIGFPE));
        libc::sigaction(libc::SIGILL, &sa, std::ptr::addr_of_mut!(PREV_SIGILL));
        #[cfg(target_arch = "aarch64")]
        libc::sigaction(libc::SIGTRAP, &sa, std::ptr::addr_of_mut!(PREV_SIGTRAP));
    });
}

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
pub(crate) fn ensure_signal_handlers_installed() {
    INSTALL_ONCE.call_once(|| unsafe {
        let handle = crate::os_windows::AddVectoredExceptionHandler(1, wtime_veh_handler);
        assert!(
            !handle.is_null(),
            "wtime-aot-host: AddVectoredExceptionHandler failed"
        );
    });
}

#[cfg(not(any(unix, all(target_os = "windows", target_arch = "x86_64"))))]
pub(crate) fn ensure_signal_handlers_installed() {}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[inline]
unsafe fn ucontext_pc_sp_lr(ucontext: *const libc::c_void) -> (usize, usize, usize) {
    let uc = unsafe { &*(ucontext as *const libc::ucontext_t) };
    (
        uc.uc_mcontext.gregs[libc::REG_RIP as usize] as usize,
        uc.uc_mcontext.gregs[libc::REG_RSP as usize] as usize,
        0,
    )
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[inline]
unsafe fn ucontext_pc_sp_lr(ucontext: *const libc::c_void) -> (usize, usize, usize) {
    let uc = unsafe { &*(ucontext as *const libc::ucontext_t) };
    (
        uc.uc_mcontext.pc as usize,
        uc.uc_mcontext.sp as usize,
        uc.uc_mcontext.regs[30] as usize,
    )
}

#[cfg(target_os = "macos")]
unsafe fn ucontext_pc_sp_lr(ucontext: *const libc::c_void) -> (usize, usize, usize) {
    let uc = unsafe { &*ucontext.cast::<libc::ucontext_t>() };
    let state = unsafe { &(*uc.uc_mcontext).__ss };
    #[cfg(target_arch = "x86_64")]
    {
        (state.__rip as usize, state.__rsp as usize, 0)
    }
    #[cfg(target_arch = "aarch64")]
    {
        (
            state.__pc as usize,
            state.__sp as usize,
            state.__lr as usize,
        )
    }
}

#[cfg(any(
    all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "windows", target_arch = "x86_64")
))]
#[inline]
unsafe fn push_bt_pc(frame: *mut ActiveWasmFrame, len: &mut usize, pc: usize) {
    if *len < MAX_BACKTRACE_FRAMES && pc != 0 {
        let slot = unsafe {
            (*frame)
                .backtrace_pcs
                .as_mut_ptr()
                .cast::<usize>()
                .add(*len)
        };
        unsafe { slot.write(pc) };
        *len += 1;
    }
}

/// Checks whether `ret_pc` (already verified in `[code_start, code_end)`) immediately follows
/// a native `call` / `bl` instruction (used as a fallback frame walker for non-GC modules that
/// omit `SafepointsV3` tables).
#[inline]
pub(crate) unsafe fn is_call_return_pc(code_start: usize, code_end: usize, ret_pc: usize) -> bool {
    if ret_pc <= code_start || ret_pc >= code_end {
        return false;
    }
    #[cfg(target_arch = "x86_64")]
    {
        if ret_pc >= code_start + 5 && unsafe { *((ret_pc - 5) as *const u8) } == 0xE8 {
            return true;
        }
        if ret_pc >= code_start + 2 {
            let b0 = unsafe { *((ret_pc - 2) as *const u8) };
            let b1 = unsafe { *((ret_pc - 1) as *const u8) };
            if b0 == 0xFF && (b1 & 0xF8) == 0xD0 {
                return true;
            }
        }
        false
    }
    #[cfg(target_arch = "aarch64")]
    {
        if ret_pc >= code_start + 4 && (ret_pc & 3) == 0 {
            let insn = unsafe { *((ret_pc - 4) as *const u32) };
            return (insn & 0xFC00_0000) == 0x9400_0000 || (insn & 0xFFFF_FC1F) == 0xD63F_0000;
        }
        false
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        false
    }
}

#[cfg(any(
    all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "windows", target_arch = "x86_64")
))]
#[inline]
fn stack_word_in_bounds(addr: usize, stack_low: usize, limit: usize, stack_hi: usize) -> bool {
    stack_low != 0
        && addr >= stack_low
        && addr < limit
        && limit.saturating_sub(addr) >= std::mem::size_of::<usize>()
        && (stack_hi == 0 || limit <= stack_hi)
}

#[cfg(any(
    all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "windows", target_arch = "x86_64")
))]
unsafe fn walk_safepoint_pcs_signal_safe(
    frame: *mut ActiveWasmFrame,
    len: &mut usize,
    mut cur_ret_rsp: usize,
    stop_rsp: usize,
    stack_low: usize,
    stack_hi: usize,
) {
    while stack_word_in_bounds(cur_ret_rsp, stack_low, stop_rsp, stack_hi)
        && *len < MAX_BACKTRACE_FRAMES
    {
        let ret_pc = unsafe { *(cur_ret_rsp as *const usize) };
        let Some((code_start, code_end, sp_hdr)) =
            (unsafe { lookup_pinned_code_range(frame, ret_pc) })
        else {
            break;
        };
        if let Some(frame_off) = unsafe {
            crate::gc::safepoints::lookup_safepoint_frame_off_raw(
                code_start, code_end, sp_hdr, ret_pc,
            )
        } {
            unsafe { push_bt_pc(frame, len, ret_pc) };
            let next = cur_ret_rsp
                .saturating_add(8)
                .saturating_add(frame_off as usize);
            if next <= cur_ret_rsp {
                break;
            }
            cur_ret_rsp = next;
        } else {
            // Non-GC module without safepoint table: record this return PC and scan upward for
            // enclosing call return addresses within `[cur_ret_rsp + 8 .. stop_rsp)`.
            if unsafe { is_call_return_pc(code_start, code_end, ret_pc) } {
                unsafe { push_bt_pc(frame, len, ret_pc) };
            }
            let scan_end = stop_rsp.min(cur_ret_rsp.saturating_add(4096));
            let mut probe = cur_ret_rsp.saturating_add(8);
            let mut next_found = 0usize;
            while stack_word_in_bounds(probe, stack_low, scan_end, stack_hi)
                && *len < MAX_BACKTRACE_FRAMES
            {
                let cand = unsafe { *(probe as *const usize) };
                if let Some((cs, ce, hdr)) = unsafe { lookup_pinned_code_range(frame, cand) } {
                    if unsafe {
                        crate::gc::safepoints::lookup_safepoint_frame_off_raw(cs, ce, hdr, cand)
                    }
                    .is_some()
                    {
                        next_found = probe;
                        break;
                    }
                    if hdr.is_null() && unsafe { is_call_return_pc(cs, ce, cand) } {
                        unsafe { push_bt_pc(frame, len, cand) };
                    }
                }
                probe = match probe.checked_add(8) {
                    Some(next) => next,
                    None => break,
                };
            }
            if next_found != 0 {
                cur_ret_rsp = next_found;
            } else {
                break;
            }
        }
    }
}

/// Captures only the single faulting PC without dereferencing any stack memory (used for
/// `Trap::StackOverflow` / stack-guard faults where `sp` may lie in an unmapped guard page).
#[cfg(any(
    all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "windows", target_arch = "x86_64")
))]
#[inline]
unsafe fn capture_fault_pc_only_backtrace(frame: *mut ActiveWasmFrame, pc: usize) {
    let mut len = 0usize;
    unsafe {
        push_bt_pc(frame, &mut len, pc);
        (*frame).backtrace_len = len;
    }
}

/// Async-signal-safe Wasm backtrace capture using `ActiveWasmFrame::backtrace_pcs` + `SafepointsV3`.
#[cfg(any(
    all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "windows", target_arch = "x86_64")
))]
unsafe fn capture_signal_backtrace(frame: *mut ActiveWasmFrame, pc: usize, sp: usize, lr: usize) {
    let mut len = 0usize;
    unsafe { push_bt_pc(frame, &mut len, pc) };
    let store_ptr = unsafe { (*frame).store_ptr };
    let stack_lo = unsafe { (*frame).stack_lo };
    let stack_hi = unsafe { (*frame).stack_hi };
    let stack_floor = unsafe { (*frame).stack_floor };
    let stack_low = stack_lo.max(stack_floor);
    if !store_ptr.is_null() && stack_low != 0 {
        let stop_rsp = unsafe { (*store_ptr).gc_walk_stop_rsp as usize };
        if sp != 0
            && sp >= stack_low
            && sp < stop_rsp
            && stop_rsp - sp <= 16 * 1024 * 1024
            && (stack_hi == 0 || stop_rsp <= stack_hi)
        {
            // Find the innermost call-site return address above the faulting leaf frame,
            // then switch to exact SafepointsV3/legacy frame-size stepping up to `stop_rsp`.
            let scan_start = sp.saturating_add(7) & !7;
            let scan_end = stop_rsp.min(scan_start.saturating_add(4096));
            let mut found_ret_rsp = 0usize;
            let mut probe = scan_start;
            while stack_word_in_bounds(probe, stack_low, scan_end, stack_hi) {
                let candidate_pc = unsafe { *(probe as *const usize) };
                if let Some((cs, ce, hdr)) =
                    unsafe { lookup_pinned_code_range(frame, candidate_pc) }
                {
                    let is_sp = unsafe {
                        crate::gc::safepoints::lookup_safepoint_frame_off_raw(
                            cs,
                            ce,
                            hdr,
                            candidate_pc,
                        )
                    }
                    .is_some();
                    if is_sp
                        || (hdr.is_null() && unsafe { is_call_return_pc(cs, ce, candidate_pc) })
                    {
                        found_ret_rsp = probe;
                        break;
                    }
                }
                probe = match probe.checked_add(8) {
                    Some(next) => next,
                    None => break,
                };
            }
            if found_ret_rsp != 0 {
                unsafe {
                    walk_safepoint_pcs_signal_safe(
                        frame,
                        &mut len,
                        found_ret_rsp,
                        stop_rsp,
                        stack_low,
                        stack_hi,
                    );
                }
            } else if lr != 0
                && lr != pc
                && unsafe { lookup_pinned_code_range(frame, lr).is_some() }
            {
                // AArch64 leaf function whose return address is still in X30 (LR).
                unsafe { push_bt_pc(frame, &mut len, lr) };
            }
        }
        // Walk paused outer Wasm stack segments across reentrant Wasm -> Host -> Wasm calls.
        let mut chain_ptr = unsafe { (*store_ptr).gc_stack_chain as usize };
        let mut chain_steps = 0usize;
        while chain_ptr != 0 && len < MAX_BACKTRACE_FRAMES && chain_steps < MAX_BACKTRACE_FRAMES {
            if chain_ptr < stack_low
                || (stack_hi != 0
                    && chain_ptr
                        .checked_add(std::mem::size_of::<GcStackChainNode>())
                        .is_none_or(|end| end > stack_hi))
            {
                break;
            }
            let node = unsafe { *(chain_ptr as *const GcStackChainNode) };
            let outer_ret = node.outer_paused_ret_rsp as usize;
            let outer_stop = node.outer_stop_rsp as usize;
            if stack_word_in_bounds(outer_ret, stack_low, outer_stop, stack_hi) {
                unsafe {
                    walk_safepoint_pcs_signal_safe(
                        frame, &mut len, outer_ret, outer_stop, stack_low, stack_hi,
                    );
                }
            }
            let next_chain = node.prev_chain as usize;
            if next_chain == chain_ptr {
                break;
            }
            chain_ptr = next_chain;
            chain_steps += 1;
        }
    }
    unsafe { (*frame).backtrace_len = len };
}

#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
unsafe extern "C" fn trap_signal_handler(
    sig: libc::c_int,
    info: *mut libc::siginfo_t,
    ucontext: *mut libc::c_void,
) {
    let (pc, sp, lr) = unsafe { ucontext_pc_sp_lr(ucontext) };
    let fault_addr = if !info.is_null() {
        unsafe { (*info).si_addr() as usize }
    } else {
        0
    };
    let frame = ACTIVE_FRAME.with(|c| c.get());
    let in_wasm = if !frame.is_null() {
        (unsafe { lookup_pinned_code_range(frame, pc).is_some() }) || is_in_wasm_code(pc)
    } else {
        false
    };

    // 1. Check if this protection fault hit an `InterruptHandle`-protected region.
    if matches!(sig, libc::SIGSEGV | libc::SIGBUS) && fault_addr != 0 {
        for slot in &INTERRUPT_SLOTS {
            if !slot.armed.load(Ordering::Acquire) {
                continue;
            }
            let s = slot.start.load(Ordering::Acquire);
            let len = slot.len.load(Ordering::Acquire);
            if s != 0 && len != 0 && fault_addr >= s && fault_addr < s.saturating_add(len) {
                // Always restore RW permissions immediately so the page isn't stuck PROT_NONE.
                slot.armed.store(false, Ordering::Release);
                mark_overlapping_gc_write_watch_overflowed(s, len);
                unsafe {
                    let _ = libc::mprotect(
                        s as *mut libc::c_void,
                        len,
                        libc::PROT_READ | libc::PROT_WRITE,
                    );
                }
                if !in_wasm {
                    // Host Rust code touched the page first: let the host instruction retry cleanly!
                    return;
                }
                // Wasm code hit the interrupt: unwind via active frame with `Trap::Interrupt`.
                if !frame.is_null() {
                    unsafe {
                        capture_signal_backtrace(frame, pc, sp, lr);
                        (*frame).trap_code = TRAP_INTERRUPT_CODE;
                        siglongjmp((*frame).jmp_buf.as_mut_ptr(), 1);
                    }
                }
            }
        }
    }

    // 1b. Check if this write fault hit an incremental GC Old-gen write-watch page.
    if matches!(sig, libc::SIGSEGV | libc::SIGBUS)
        && unsafe { handle_gc_write_watch_fault(fault_addr) }
    {
        return;
    }

    // 2. If RIP is inside compiled Wasm code and we have an active frame, unwind with the exact trap.
    if in_wasm && !frame.is_null() {
        let stack_lo = unsafe { (*frame).stack_lo };
        let is_stack_guard_fault = matches!(sig, libc::SIGSEGV | libc::SIGBUS)
            && fault_addr >= 4096
            && ((stack_lo != 0
                && fault_addr < stack_lo
                && stack_lo.saturating_sub(fault_addr) <= 256 * 1024)
                || (sp != 0 && sp.abs_diff(fault_addr) <= 4096));
        let code: u32 = match sig {
            libc::SIGSEGV | libc::SIGBUS => {
                if is_stack_guard_fault {
                    wtime_aot::x64::TRAP_CALL_STACK as u32
                } else if fault_addr < 4096 {
                    wtime_aot::x64::TRAP_UNREACHABLE as u32
                } else {
                    wtime_aot::x64::TRAP_OOB as u32
                }
            }
            libc::SIGFPE => wtime_aot::x64::TRAP_DIV_ZERO as u32,
            libc::SIGILL | libc::SIGTRAP => {
                let store_ptr = unsafe { (*frame).store_ptr };
                let stored = if !store_ptr.is_null() {
                    unsafe { (*store_ptr).last_trap_code }
                } else {
                    0
                };
                if stored != 0 {
                    stored
                } else {
                    wtime_aot::x64::TRAP_UNREACHABLE as u32
                }
            }
            _ => wtime_aot::x64::TRAP_UNREACHABLE as u32,
        };
        unsafe {
            if code == wtime_aot::x64::TRAP_CALL_STACK as u32 {
                capture_fault_pc_only_backtrace(frame, pc);
            } else {
                capture_signal_backtrace(frame, pc, sp, lr);
            }
            (*frame).trap_code = code;
            siglongjmp((*frame).jmp_buf.as_mut_ptr(), 1);
        }
    }

    // 3. Not a Wasm trap or interrupt: chain to previous handler or default action.
    let prev = match sig {
        libc::SIGSEGV => unsafe { PREV_SIGSEGV },
        libc::SIGBUS => unsafe { PREV_SIGBUS },
        libc::SIGFPE => unsafe { PREV_SIGFPE },
        libc::SIGILL => unsafe { PREV_SIGILL },
        #[cfg(target_arch = "aarch64")]
        libc::SIGTRAP => unsafe { PREV_SIGTRAP },
        _ => unsafe { std::mem::zeroed() },
    };
    if prev.sa_sigaction == libc::SIG_IGN {
        return;
    }
    if prev.sa_sigaction == libc::SIG_DFL {
        unsafe {
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        }
        return;
    }
    if (prev.sa_flags & libc::SA_SIGINFO) != 0 {
        let f: unsafe extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
            unsafe { std::mem::transmute(prev.sa_sigaction) };
        unsafe { f(sig, info, ucontext) };
    } else {
        let f: unsafe extern "C" fn(libc::c_int) =
            unsafe { std::mem::transmute(prev.sa_sigaction) };
        unsafe { f(sig) };
    }
}

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
#[inline]
unsafe fn redirect_context_to_longjmp(
    ctx: *mut crate::os_windows::Context,
    jmp_buf: *mut SigJmpBuf,
) {
    unsafe {
        (*ctx).rip = wtime_win_longjmp as *const () as usize as u64;
        (*ctx).rcx = jmp_buf as usize as u64;
        (*ctx).rdx = 1;
    }
}

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
unsafe extern "system" fn wtime_veh_handler(
    info: *mut crate::os_windows::ExceptionPointers,
) -> i32 {
    use crate::os_windows::*;

    if info.is_null() {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let record = unsafe { (*info).exception_record };
    let ctx = unsafe { (*info).context_record };
    if record.is_null() || ctx.is_null() {
        return EXCEPTION_CONTINUE_SEARCH;
    }

    let code = unsafe { (*record).exception_code };
    if !matches!(
        code,
        EXCEPTION_ACCESS_VIOLATION
            | EXCEPTION_ILLEGAL_INSTRUCTION
            | EXCEPTION_INT_DIVIDE_BY_ZERO
            | EXCEPTION_INT_OVERFLOW
            | EXCEPTION_STACK_OVERFLOW
    ) {
        return EXCEPTION_CONTINUE_SEARCH;
    }

    let pc = unsafe { (*ctx).rip as usize };
    let sp = unsafe { (*ctx).rsp as usize };
    let fault_addr =
        if code == EXCEPTION_ACCESS_VIOLATION && unsafe { (*record).number_parameters } >= 2 {
            unsafe { (*record).exception_information[1] }
        } else {
            0
        };

    let frame = ACTIVE_FRAME.with(Cell::get);

    // 1. Check if this access violation hit an `InterruptHandle`-protected region.
    if code == EXCEPTION_ACCESS_VIOLATION && fault_addr != 0 {
        for slot in &INTERRUPT_SLOTS {
            if !slot.armed.load(Ordering::Acquire) {
                continue;
            }
            let s = slot.start.load(Ordering::Acquire);
            let len = slot.len.load(Ordering::Acquire);
            if s != 0 && len != 0 && fault_addr >= s && fault_addr < s.saturating_add(len) {
                slot.armed.store(false, Ordering::Release);
                mark_overlapping_gc_write_watch_overflowed(s, len);
                unsafe {
                    let _ = protect_rw(s as *mut std::ffi::c_void, len);
                }
                if !unsafe { can_recover_windows_trap(frame, pc) } {
                    // Host Rust code (or a frame whose jump buffer is not yet ready) touched the
                    // protected page first: retry cleanly without jumping over live host frames.
                    return EXCEPTION_CONTINUE_EXECUTION;
                }
                unsafe {
                    (*frame).recovery_ready.store(0, Ordering::Release);
                    capture_signal_backtrace(frame, pc, sp, 0);
                    (*frame).trap_code = TRAP_INTERRUPT_CODE;
                    redirect_context_to_longjmp(ctx, (*frame).jmp_buf.as_mut_ptr());
                }
                return EXCEPTION_CONTINUE_EXECUTION;
            }
        }
    }

    // 1b. Check if this write fault hit an incremental GC Old-gen write-watch page.
    if code == EXCEPTION_ACCESS_VIOLATION && unsafe { handle_gc_write_watch_fault(fault_addr) } {
        return EXCEPTION_CONTINUE_EXECUTION;
    }

    // 2. Intercept Wasm faults (including `EXCEPTION_STACK_OVERFLOW` strictly when `RIP` is
    //    inside registered Wasm guest code AND `wtime_win_try_call` published `recovery_ready == 1`)
    //    by redirecting `ContextRecord` to `wtime_win_longjmp` and exiting the VEH dispatcher.
    if unsafe { can_recover_windows_trap(frame, pc) } {
        let stack_lo = unsafe { (*frame).stack_lo };
        let is_stack_guard_fault = code == EXCEPTION_ACCESS_VIOLATION
            && fault_addr >= 4096
            && ((stack_lo != 0
                && fault_addr < stack_lo
                && stack_lo.saturating_sub(fault_addr) <= 256 * 1024)
                || (sp != 0 && sp.abs_diff(fault_addr) <= 4096));
        let trap_code: u32 = match code {
            EXCEPTION_STACK_OVERFLOW => {
                unsafe { (*frame).os_stack_overflow = true };
                wtime_aot::x64::TRAP_CALL_STACK as u32
            }
            EXCEPTION_ACCESS_VIOLATION => {
                if is_stack_guard_fault {
                    wtime_aot::x64::TRAP_CALL_STACK as u32
                } else if fault_addr < 4096 {
                    wtime_aot::x64::TRAP_UNREACHABLE as u32
                } else {
                    wtime_aot::x64::TRAP_OOB as u32
                }
            }
            EXCEPTION_INT_DIVIDE_BY_ZERO => wtime_aot::x64::TRAP_DIV_ZERO as u32,
            EXCEPTION_INT_OVERFLOW => wtime_aot::x64::TRAP_INT_OVERFLOW as u32,
            EXCEPTION_ILLEGAL_INSTRUCTION => {
                let store_ptr = unsafe { (*frame).store_ptr };
                let stored = if !store_ptr.is_null() {
                    unsafe { (*store_ptr).last_trap_code }
                } else {
                    0
                };
                if stored != 0 {
                    stored
                } else {
                    wtime_aot::x64::TRAP_UNREACHABLE as u32
                }
            }
            _ => return EXCEPTION_CONTINUE_SEARCH,
        };
        unsafe {
            (*frame).recovery_ready.store(0, Ordering::Release);
            if trap_code == wtime_aot::x64::TRAP_CALL_STACK as u32 {
                capture_fault_pc_only_backtrace(frame, pc);
            } else {
                capture_signal_backtrace(frame, pc, sp, 0);
            }
            (*frame).trap_code = trap_code;
            redirect_context_to_longjmp(ctx, (*frame).jmp_buf.as_mut_ptr());
        }
        return EXCEPTION_CONTINUE_EXECUTION;
    }

    EXCEPTION_CONTINUE_SEARCH
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reusing_a_slot_never_classifies_the_gap_between_its_ranges_as_code() {
        let slot = AddrRange::empty();
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                start.wait();
                for _ in 0..100_000 {
                    slot.publish(10, 20);
                    slot.publish(0, 0);
                    slot.publish(30, 40);
                }
            });
            start.wait();
            for _ in 0..100_000 {
                assert!(!slot.contains(25));
            }
        });
        assert!(slot.contains(30));
        assert!(!slot.contains(40));
    }

    #[test]
    fn interrupt_skips_regions_without_a_recovery_slot() {
        // The slot table is process-wide. Other Store tests can free a slot
        // between filling the table and trying the extra region below.
        const CHILD: &str = "WTIME_INTERRUPT_SLOTS_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let thread = std::thread::current();
            let test = thread.name().expect("named libtest thread");
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test, "--nocapture"])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success(), "{test}: {status}");
            return;
        }

        let handle = InterruptHandle::new();
        // Empty committed prefixes occupy recovery slots without revoking any
        // access. The last region must stay out of the list used by mprotect.
        for base in 1..=MAX_INTERRUPT_RANGES {
            handle.set_region(base, 0);
        }
        assert_eq!(
            handle.state.mu.lock().unwrap().regions.len(),
            MAX_INTERRUPT_RANGES
        );
        let last = MAX_INTERRUPT_RANGES + 1;
        handle.set_region(last, 1);
        assert!(
            handle
                .state
                .mu
                .lock()
                .unwrap()
                .regions
                .iter()
                .all(|r| r.base != last)
        );
        handle.interrupt();
        assert!(handle.is_interrupted());
        handle.cancel();
    }

    #[cfg(any(
        all(
            any(target_os = "linux", target_os = "macos"),
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
        all(target_os = "windows", target_arch = "x86_64")
    ))]
    #[test]
    fn signal_backtrace_uses_only_pinned_ranges_and_validated_stack_bounds() {
        let page = crate::memory::host_page_size();
        // Map a 2-page region: [guard_page (NOACCESS) | stack_page (RW)].
        #[cfg(unix)]
        let (two_pages, unpinned_page) = {
            let two = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    page * 2,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            assert_ne!(two, libc::MAP_FAILED);
            assert_eq!(unsafe { libc::mprotect(two, page, libc::PROT_NONE) }, 0);
            let unpinned = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    page,
                    libc::PROT_NONE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            assert_ne!(unpinned, libc::MAP_FAILED);
            (two, unpinned)
        };
        #[cfg(windows)]
        let (two_pages, unpinned_page) = {
            let two = unsafe { crate::os_windows::reserve_region(page * 2) };
            assert!(!two.is_null());
            assert!(unsafe {
                crate::os_windows::commit_rw_pages((two as usize + page) as *mut _, page)
            });
            let unpinned = unsafe { crate::os_windows::reserve_region(page) };
            assert!(!unpinned.is_null());
            (two, unpinned)
        };

        let unpinned_start = unpinned_page as usize;
        let unpinned_end = unpinned_start + page;
        let global_slot = register_global_code_range(unpinned_start, unpinned_end).unwrap();

        // Construct a tiny readable fake "code" buffer containing a valid call-return pattern
        // so non-GC call-return detection accepts `pinned_ret_pc`.
        #[cfg(target_arch = "x86_64")]
        let fake_code: [u8; 32] = {
            let mut buf = [0x90u8; 32];
            buf[3] = 0xE8; // `call rel32` ending at offset 8
            buf
        };
        #[cfg(target_arch = "aarch64")]
        let fake_code: [u32; 8] = {
            let mut buf = [0xD503_201Fu32; 8]; // NOP
            buf[1] = 0x9400_0001; // `bl +4` ending at byte offset 8
            buf
        };
        let pinned_start = fake_code.as_ptr() as usize;
        let pinned_end = pinned_start + std::mem::size_of_val(&fake_code);
        let fault_pc = pinned_start + 16;
        let pinned_ret_pc = pinned_start + 8;
        let pinned_ranges = [RegisteredCodeRange {
            code_start: pinned_start,
            code_end: pinned_end,
            safepoint_header: std::ptr::null(),
        }];

        let stack_page = two_pages as usize + page;
        let stack_hi = stack_page + page;
        let stop_rsp = stack_page + 128;
        let sp = stack_page + 32;
        // Write a bogus unpinned PC (pointing into NOACCESS!) before the real pinned return PC.
        let bogus_unpinned_pc = unpinned_start + 16;
        unsafe {
            *(sp as *mut usize) = bogus_unpinned_pc;
            *((sp + 8) as *mut usize) = pinned_ret_pc;
        }

        let engine = crate::Engine::default();
        let mut store = crate::Store::new(&engine, ());
        let store_state_ptr = std::ptr::addr_of_mut!(store.inner.state);
        unsafe {
            (*store_state_ptr).gc_walk_stop_rsp = stop_rsp as u64;
            (*store_state_ptr).gc_stack_chain = 0;
        }

        let mut frame = ActiveWasmFrame {
            prev: std::ptr::null_mut(),
            jmp_buf: std::mem::MaybeUninit::uninit(),
            store_ptr: store_state_ptr,
            trap_code: 0,
            recovery_ready: AtomicU8::new(0),
            #[cfg(windows)]
            os_stack_overflow: false,
            stack_lo: stack_page,
            stack_hi,
            stack_floor: stack_page,
            code_ranges_ptr: AtomicUsize::new(pinned_ranges.as_ptr() as usize),
            code_ranges_len: AtomicUsize::new(pinned_ranges.len()),
            backtrace_len: 0,
            backtrace_pcs: std::mem::MaybeUninit::uninit(),
        };

        // 1. Valid `sp` inside readable stack: ignores `bogus_unpinned_pc` without dereferencing
        //    its NOACCESS mapping, and still captures `pinned_ret_pc`.
        unsafe { capture_signal_backtrace(&mut frame, fault_pc, sp, 0) };
        let pcs = unsafe {
            std::slice::from_raw_parts(
                frame.backtrace_pcs.as_ptr().cast::<usize>(),
                frame.backtrace_len,
            )
        };
        assert_eq!(pcs, &[fault_pc, pinned_ret_pc]);

        // 2. Out-of-bounds `sp` inside the NOACCESS guard page (below `stack_lo` while still
        //    within 16 MiB of `stop_rsp`): must NOT dereference guard memory and must record only
        //    the single faulting PC.
        frame.backtrace_len = 0;
        let guard_sp = two_pages as usize + 64;
        unsafe { capture_signal_backtrace(&mut frame, fault_pc, guard_sp, 0) };
        let pcs = unsafe {
            std::slice::from_raw_parts(
                frame.backtrace_pcs.as_ptr().cast::<usize>(),
                frame.backtrace_len,
            )
        };
        assert_eq!(pcs, &[fault_pc]);

        // 3. `capture_fault_pc_only_backtrace` records only the single faulting PC.
        frame.backtrace_len = 0;
        unsafe { capture_fault_pc_only_backtrace(&mut frame, fault_pc) };
        let pcs = unsafe {
            std::slice::from_raw_parts(
                frame.backtrace_pcs.as_ptr().cast::<usize>(),
                frame.backtrace_len,
            )
        };
        assert_eq!(pcs, &[fault_pc]);

        unregister_global_code_range(global_slot);
        #[cfg(unix)]
        unsafe {
            let _ = libc::munmap(unpinned_page, page);
            let _ = libc::munmap(two_pages, page * 2);
        }
        #[cfg(windows)]
        unsafe {
            let _ = crate::os_windows::release_region(unpinned_page);
            let _ = crate::os_windows::release_region(two_pages);
        }
    }

    #[test]
    fn windows_recovery_gate_rejects_uninitialized_frames_and_host_pcs() {
        let guest_code = [0x90u8; 64];
        let guest_start = guest_code.as_ptr() as usize;
        let guest_end = guest_start + guest_code.len();
        let guest_pc = guest_start + 16;
        let host_pc =
            windows_recovery_gate_rejects_uninitialized_frames_and_host_pcs as *const () as usize;
        let pinned_ranges = [RegisteredCodeRange {
            code_start: guest_start,
            code_end: guest_end,
            safepoint_header: std::ptr::null(),
        }];

        let mut frame = ActiveWasmFrame {
            prev: std::ptr::null_mut(),
            jmp_buf: std::mem::MaybeUninit::uninit(),
            store_ptr: std::ptr::null_mut(),
            trap_code: 0,
            recovery_ready: AtomicU8::new(0),
            #[cfg(windows)]
            os_stack_overflow: false,
            stack_lo: 0,
            stack_hi: 0,
            stack_floor: 0,
            code_ranges_ptr: AtomicUsize::new(pinned_ranges.as_ptr() as usize),
            code_ranges_len: AtomicUsize::new(pinned_ranges.len()),
            backtrace_len: 0,
            backtrace_pcs: std::mem::MaybeUninit::uninit(),
        };

        unsafe {
            // Null frame is always rejected.
            assert!(!is_registered_code_pc(std::ptr::null_mut(), guest_pc));
            assert!(!can_recover_windows_trap(std::ptr::null_mut(), guest_pc));

            // PC range classification recognizes guest PCs and rejects host Rust PCs.
            assert!(is_registered_code_pc(&mut frame, guest_pc));
            assert!(!is_registered_code_pc(&mut frame, host_pc));
            assert!(!is_registered_code_pc(&mut frame, guest_end));

            // Uninitialized jump buffer (`recovery_ready == 0`) MUST be rejected even for guest PC.
            assert!(!can_recover_windows_trap(&mut frame, guest_pc));
            assert!(!can_recover_windows_trap(&mut frame, host_pc));

            // Once `wtime_win_try_call` finishes saving `SigJmpBuf` (`recovery_ready == 1`),
            // guest PCs are accepted while host PCs are STILL rejected (including stack overflow!).
            frame.recovery_ready.store(1, Ordering::Release);
            assert!(can_recover_windows_trap(&mut frame, guest_pc));
            assert!(!can_recover_windows_trap(&mut frame, host_pc));
            assert!(!can_recover_windows_trap(&mut frame, guest_end));

            // Clearing `recovery_ready` back to `0` (normal return or post-redirect) closes the gate.
            frame.recovery_ready.store(0, Ordering::Release);
            assert!(!can_recover_windows_trap(&mut frame, guest_pc));
        }
    }

    #[test]
    fn windows_cet_trap_policy_handles_compat_and_strict_modes() {
        // CET inactive: always allowed regardless of registration.
        assert!(windows_cet_trap_policy_ok(false, false, false));
        // CET compatibility mode: allowed whether or not dynamic EH registration succeeded.
        assert!(windows_cet_trap_policy_ok(true, false, true));
        assert!(windows_cet_trap_policy_ok(true, false, false));
        // CET strict mode: allowed iff dynamic EH continuation target registration succeeded.
        assert!(windows_cet_trap_policy_ok(true, true, true));
        assert!(!windows_cet_trap_policy_ok(true, true, false));
    }
}
