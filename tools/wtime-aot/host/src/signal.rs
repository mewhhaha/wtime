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

use crate::abi::{StoreState, TRAP_INTERRUPT_CODE};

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

/// Thread-local active Wasm invocation frame (linked list for arbitrary reentrancy).
#[repr(C)]
pub(crate) struct ActiveWasmFrame {
    pub(crate) prev: *mut ActiveWasmFrame,
    pub(crate) jmp_buf: std::mem::MaybeUninit<SigJmpBuf>,
    pub(crate) store_ptr: *mut StoreState,
    pub(crate) trap_code: u32,
}

thread_local! {
    static ACTIVE_FRAME: Cell<*mut ActiveWasmFrame> = const { Cell::new(std::ptr::null_mut()) };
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

#[inline]
fn is_in_wasm_code(pc: usize) -> bool {
    CODE_TABLE[..CODE_HIGH_WATER.load(Ordering::Acquire)]
        .iter()
        .any(|r| r.contains(pc))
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

    /// Withdraws any pending interrupt and restores RW access to all protected Store regions.
    pub fn cancel(&self) {
        let regions = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        self.state.interrupt_code.store(0, Ordering::Release);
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
        sa.sa_flags = libc::SA_SIGINFO | libc::SA_NODEFER;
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
unsafe fn ucontext_pc(ucontext: *const libc::c_void) -> usize {
    let uc = unsafe { &*(ucontext as *const libc::ucontext_t) };
    uc.uc_mcontext.gregs[libc::REG_RIP as usize] as usize
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[inline]
unsafe fn ucontext_pc(ucontext: *const libc::c_void) -> usize {
    let uc = unsafe { &*(ucontext as *const libc::ucontext_t) };
    uc.uc_mcontext.pc as usize
}

#[cfg(target_os = "macos")]
unsafe fn ucontext_pc(ucontext: *const libc::c_void) -> usize {
    let uc = unsafe { &*ucontext.cast::<libc::ucontext_t>() };
    let state = unsafe { &(*uc.uc_mcontext).__ss };
    #[cfg(target_arch = "x86_64")]
    {
        state.__rip as usize
    }
    #[cfg(target_arch = "aarch64")]
    {
        state.__pc as usize
    }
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
    let pc = unsafe { ucontext_pc(ucontext) };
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
            let code: u32 = match sig {
                libc::SIGSEGV | libc::SIGBUS => {
                    if fault_addr < 4096 {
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
