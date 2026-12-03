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
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering, fence};
use std::sync::{Arc, Mutex, Once};

use crate::abi::{GcStackChainNode, SafepointHeader, StoreState, TRAP_INTERRUPT_CODE};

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

unsafe extern "C" {
    #[cfg_attr(target_os = "linux", link_name = "__sigsetjmp")]
    pub(crate) fn sigsetjmp(env: *mut SigJmpBuf, savemask: libc::c_int) -> libc::c_int;
    pub(crate) fn siglongjmp(env: *mut SigJmpBuf, val: libc::c_int) -> !;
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
    /// Lower bound of the current OS thread stack (0 if unknown / custom fiber) for stack-guard classification.
    pub(crate) stack_lo: usize,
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
                    ss_size: 0,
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

thread_local! {
    static ACTIVE_FRAME: Cell<*mut ActiveWasmFrame> = const { Cell::new(std::ptr::null_mut()) };
    #[cfg(unix)]
    static ALTSTACK_READY: Cell<bool> = const { Cell::new(false) };
    #[cfg(unix)]
    static THREAD_ALTSTACK: ThreadAltStack = ThreadAltStack::install_if_needed();
}

/// Ensures the current OS thread has an alternate signal stack installed before entering guest code.
#[inline]
pub(crate) fn ensure_thread_altstack() {
    #[cfg(unix)]
    {
        ALTSTACK_READY.with(|ready| {
            if !ready.get() {
                THREAD_ALTSTACK.with(|_| {});
                ready.set(true);
            }
        });
    }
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
}

/// Pops the current `ActiveWasmFrame` on normal return OR after `siglongjmp` trap recovery.
#[inline]
pub(crate) unsafe fn pop_active_frame(frame: *mut ActiveWasmFrame) {
    ACTIVE_FRAME.with(|slot| {
        // SAFETY: `frame` was pushed by `push_active_frame`.
        let prev = unsafe { (*frame).prev };
        slot.set(prev);
    });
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
    safepoint_header: AtomicUsize,
}

impl AddrRange {
    const fn empty() -> Self {
        Self {
            seq: AtomicU64::new(0),
            start: AtomicUsize::new(0),
            end: AtomicUsize::new(0),
            safepoint_header: AtomicUsize::new(0),
        }
    }

    // Only the writer holding FREE_CODE_SLOTS may publish this slot.
    fn publish(&self, start: usize, end: usize, safepoint_header: usize) {
        let seq = self.seq.load(Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(1), Ordering::Release);
        fence(Ordering::Release);
        self.start.store(start, Ordering::Relaxed);
        self.end.store(end, Ordering::Relaxed);
        self.safepoint_header
            .store(safepoint_header, Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(2), Ordering::Release);
    }

    fn lookup(&self, pc: usize) -> Option<(usize, usize, *const SafepointHeader)> {
        // A signal can interrupt the writer itself, so retries must be bounded.
        for _ in 0..64 {
            let seq = self.seq.load(Ordering::Acquire);
            if seq & 1 == 0 {
                let start = self.start.load(Ordering::Relaxed);
                let end = self.end.load(Ordering::Relaxed);
                let sp_hdr = self.safepoint_header.load(Ordering::Relaxed);
                fence(Ordering::Acquire);
                if self.seq.load(Ordering::Acquire) == seq {
                    if start != 0 && start <= pc && pc < end {
                        return Some((start, end, sp_hdr as *const SafepointHeader));
                    }
                    return None;
                }
            }
            std::hint::spin_loop();
        }
        None
    }

    #[cfg(test)]
    fn contains(&self, pc: usize) -> bool {
        self.lookup(pc).is_some()
    }
}

static CODE_TABLE: [AddrRange; MAX_GLOBAL_CODE_RANGES] =
    [const { AddrRange::empty() }; MAX_GLOBAL_CODE_RANGES];
static CODE_HIGH_WATER: AtomicUsize = AtomicUsize::new(0);
static FREE_CODE_SLOTS: Mutex<Vec<usize>> = Mutex::new(Vec::new());

pub(crate) fn register_global_code_range(
    start: usize,
    end: usize,
    safepoint_header: *const SafepointHeader,
) -> crate::Result<usize> {
    ensure_signal_handlers_installed();
    let mut free = FREE_CODE_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
    let high_water = CODE_HIGH_WATER.load(Ordering::Relaxed);
    let slot = free.pop().unwrap_or(high_water);
    let range = CODE_TABLE
        .get(slot)
        .ok_or_else(|| crate::Error::msg("StoreCdylib signal code range registry is full"))?;
    range.publish(start, end, safepoint_header as usize);
    if slot == high_water {
        CODE_HIGH_WATER.store(slot + 1, Ordering::Release);
    }
    Ok(slot)
}

pub(crate) fn unregister_global_code_range(slot: usize) {
    let mut free = FREE_CODE_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
    CODE_TABLE[slot].publish(0, 0, 0);
    free.push(slot);
}

#[inline]
fn lookup_wasm_code_range(pc: usize) -> Option<(usize, usize, *const SafepointHeader)> {
    for r in &CODE_TABLE[..CODE_HIGH_WATER.load(Ordering::Acquire)] {
        if let Some(found) = r.lookup(pc) {
            return Some(found);
        }
    }
    None
}

#[inline]
fn is_in_wasm_code(pc: usize) -> bool {
    lookup_wasm_code_range(pc).is_some()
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

/// Internal shared state behind `InterruptHandle`.
pub(crate) struct InterruptState {
    mu: Mutex<Vec<InterruptRegion>>,
    interrupt_code: AtomicU32,
    manual_interrupted: AtomicBool,
    epoch_interrupted: AtomicBool,
    /// `true` whenever `interrupt()` has `PROT_NONE`'d one or more regions and they have not yet
    /// been restored via `cancel()` or `restore_all_rw()`. Lets `restore_all_rw()` skip locking
    /// and `mprotect` completely on the hot GC path when no interrupt has fired.
    any_protected: AtomicBool,
}

struct InterruptRegion {
    base: usize,
    /// Committed RW prefix bytes that `interrupt()` revokes and `cancel()` restores.
    rw_len: usize,
    slot_idx: usize,
}

impl Drop for InterruptState {
    fn drop(&mut self) {
        let regions = self.mu.get_mut().unwrap_or_else(|e| e.into_inner());
        for r in regions.drain(..) {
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
                mu: Mutex::new(Vec::new()),
                interrupt_code: AtomicU32::new(0),
                manual_interrupted: AtomicBool::new(false),
                epoch_interrupted: AtomicBool::new(false),
                any_protected: AtomicBool::new(false),
            }),
        }
    }

    /// The Store retains the Arc behind this word for the lifetime of every instance.
    pub(crate) fn poll_word(&self) -> *const u32 {
        self.state.interrupt_code.as_ptr()
    }

    /// Registers or updates an interruptible committed RW memory range `[base, base + rw_len)`.
    pub(crate) fn set_region(&self, base: usize, rw_len: usize) {
        let mut regions = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = regions.iter_mut().find(|r| r.base == base) {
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
        regions.push(InterruptRegion {
            base,
            rw_len,
            slot_idx,
        });
    }

    /// Unregisters a memory range before `munmap`.
    pub(crate) fn remove_region(&self, base: usize) {
        let mut regions = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = regions.iter().position(|r| r.base == base) {
            let r = regions.swap_remove(pos);
            free_interrupt_slot(r.slot_idx);
        }
    }

    /// Preempts Wasm code executing in the target `Store` by removing access to its GC heap and
    /// private linear memories. Safe to call repeatedly from any thread.
    pub fn interrupt(&self) {
        let regions = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        self.state.manual_interrupted.store(true, Ordering::Relaxed);
        self.state
            .interrupt_code
            .store(TRAP_INTERRUPT_CODE, Ordering::Release);
        self.state.any_protected.store(true, Ordering::Release);
        for r in regions.iter() {
            if r.base == 0 || r.rw_len == 0 {
                continue;
            }
            let slot = &INTERRUPT_SLOTS[r.slot_idx];
            slot.start.store(r.base, Ordering::Relaxed);
            slot.len.store(r.rw_len, Ordering::Relaxed);
            slot.armed.store(true, Ordering::Release);
            // SAFETY: `[r.base, r.base + r.rw_len)` is a live committed RW region owned by the Store.
            unsafe {
                let _ = libc::mprotect(r.base as *mut libc::c_void, r.rw_len, libc::PROT_NONE);
            }
        }
    }

    /// Withdraws any pending manual interrupt and restores RW access to all protected Store regions.
    pub fn cancel(&self) {
        let regions = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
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
        for r in regions.iter() {
            if r.base == 0 || r.rw_len == 0 {
                continue;
            }
            INTERRUPT_SLOTS[r.slot_idx]
                .armed
                .store(false, Ordering::Release);
            // SAFETY: Restores RW permissions on the Store's own committed mapping.
            unsafe {
                let _ = libc::mprotect(
                    r.base as *mut libc::c_void,
                    r.rw_len,
                    libc::PROT_READ | libc::PROT_WRITE,
                );
            }
        }
        self.state.any_protected.store(false, Ordering::Release);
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

    /// Restores RW permissions on all regions after trapping or before host GC/memory operations.
    #[inline]
    pub(crate) fn restore_all_rw(&self) {
        if !self.state.any_protected.load(Ordering::Acquire) && !self.is_interrupted() {
            return;
        }
        let regions = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        if !self.state.any_protected.load(Ordering::Acquire) {
            return;
        }
        for r in regions.iter() {
            if r.base == 0 || r.rw_len == 0 {
                continue;
            }
            INTERRUPT_SLOTS[r.slot_idx]
                .armed
                .store(false, Ordering::Release);
            unsafe {
                let _ = libc::mprotect(
                    r.base as *mut libc::c_void,
                    r.rw_len,
                    libc::PROT_READ | libc::PROT_WRITE,
                );
            }
        }
        self.state.any_protected.store(false, Ordering::Release);
    }

    #[inline]
    pub fn is_interrupted(&self) -> bool {
        self.state.interrupt_code.load(Ordering::Acquire) != 0
    }
}

// ---- Process-wide signal installation ----

static INSTALL_ONCE: Once = Once::new();
static mut PREV_SIGSEGV: libc::sigaction = unsafe { std::mem::zeroed() };
static mut PREV_SIGBUS: libc::sigaction = unsafe { std::mem::zeroed() };
static mut PREV_SIGFPE: libc::sigaction = unsafe { std::mem::zeroed() };
static mut PREV_SIGILL: libc::sigaction = unsafe { std::mem::zeroed() };
#[cfg(target_arch = "aarch64")]
static mut PREV_SIGTRAP: libc::sigaction = unsafe { std::mem::zeroed() };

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

#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64")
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

#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
unsafe fn walk_safepoint_pcs_signal_safe(
    frame: *mut ActiveWasmFrame,
    len: &mut usize,
    mut cur_ret_rsp: usize,
    stop_rsp: usize,
) {
    while cur_ret_rsp != 0 && cur_ret_rsp < stop_rsp && *len < MAX_BACKTRACE_FRAMES {
        let ret_pc = unsafe { *(cur_ret_rsp as *const usize) };
        let Some((code_start, code_end, sp_hdr)) = lookup_wasm_code_range(ret_pc) else {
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
            while probe < scan_end && *len < MAX_BACKTRACE_FRAMES {
                let cand = unsafe { *(probe as *const usize) };
                if let Some((cs, ce, hdr)) = lookup_wasm_code_range(cand) {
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
                probe += 8;
            }
            if next_found != 0 {
                cur_ret_rsp = next_found;
            } else {
                break;
            }
        }
    }
}

/// Async-signal-safe Wasm backtrace capture using `ActiveWasmFrame::backtrace_pcs` + `SafepointsV3`.
#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
unsafe fn capture_signal_backtrace(frame: *mut ActiveWasmFrame, pc: usize, sp: usize, lr: usize) {
    let mut len = 0usize;
    unsafe { push_bt_pc(frame, &mut len, pc) };
    let store_ptr = unsafe { (*frame).store_ptr };
    if !store_ptr.is_null() {
        let stop_rsp = unsafe { (*store_ptr).gc_walk_stop_rsp as usize };
        if sp != 0 && stop_rsp > sp && stop_rsp - sp <= 16 * 1024 * 1024 {
            // Find the innermost call-site return address above the faulting leaf frame,
            // then switch to exact SafepointsV3/legacy frame-size stepping up to `stop_rsp`.
            let scan_start = (sp + 7) & !7;
            let scan_end = stop_rsp.min(scan_start.saturating_add(4096));
            let mut found_ret_rsp = 0usize;
            let mut probe = scan_start;
            while probe < scan_end {
                let candidate_pc = unsafe { *(probe as *const usize) };
                if let Some((cs, ce, hdr)) = lookup_wasm_code_range(candidate_pc) {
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
                probe += 8;
            }
            if found_ret_rsp != 0 {
                unsafe { walk_safepoint_pcs_signal_safe(frame, &mut len, found_ret_rsp, stop_rsp) };
            } else if lr != 0 && lr != pc && is_in_wasm_code(lr) {
                // AArch64 leaf function whose return address is still in X30 (LR).
                unsafe { push_bt_pc(frame, &mut len, lr) };
            }
        }
        // Walk paused outer Wasm stack segments across reentrant Wasm -> Host -> Wasm calls.
        let mut chain_ptr = unsafe { (*store_ptr).gc_stack_chain };
        while chain_ptr != 0 && len < MAX_BACKTRACE_FRAMES {
            let node = unsafe { *(chain_ptr as *const GcStackChainNode) };
            if node.outer_paused_ret_rsp != 0 && node.outer_stop_rsp != 0 {
                unsafe {
                    walk_safepoint_pcs_signal_safe(
                        frame,
                        &mut len,
                        node.outer_paused_ret_rsp as usize,
                        node.outer_stop_rsp as usize,
                    );
                }
            }
            chain_ptr = node.prev_chain;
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
    let in_wasm = is_in_wasm_code(pc);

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
                let frame = ACTIVE_FRAME.with(|c| c.get());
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

    // 2. If RIP is inside compiled Wasm code and we have an active frame, unwind with the exact trap.
    if in_wasm {
        let frame = ACTIVE_FRAME.with(|c| c.get());
        if !frame.is_null() {
            let stack_lo = unsafe { (*frame).stack_lo };
            let is_stack_guard_fault = matches!(sig, libc::SIGSEGV | libc::SIGBUS)
                && fault_addr >= 4096
                && ((stack_lo != 0
                    && fault_addr < stack_lo
                    && stack_lo.saturating_sub(fault_addr) <= 256 * 1024)
                    || (sp != 0 && fault_addr <= sp && sp.saturating_sub(fault_addr) <= 4096));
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
                capture_signal_backtrace(frame, pc, sp, lr);
                (*frame).trap_code = code;
                siglongjmp((*frame).jmp_buf.as_mut_ptr(), 1);
            }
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
                    slot.publish(10, 20, 0);
                    slot.publish(0, 0, 0);
                    slot.publish(30, 40, 0);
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
        let handle = InterruptHandle::new();
        // Empty committed prefixes occupy recovery slots without revoking any
        // access. The last region must stay out of the list used by mprotect.
        for base in 1..=MAX_INTERRUPT_RANGES {
            handle.set_region(base, 0);
        }
        let last = MAX_INTERRUPT_RANGES + 1;
        handle.set_region(last, 1);
        assert!(
            handle
                .state
                .mu
                .lock()
                .unwrap()
                .iter()
                .all(|r| r.base != last)
        );
        handle.interrupt();
        assert!(handle.is_interrupted());
        handle.cancel();
    }
}
