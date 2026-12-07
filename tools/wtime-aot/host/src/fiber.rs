//! Managed guest fibers (`total_stacks` / `async_stack_size`) and cooperative async execution.
//!
//! Each guest fiber owns an `mmap`-allocated stack guarded at the bottom by a `PROT_NONE`
//! page. Context switches save/restore full SysV x86-64 or AAPCS64 callee-saved register state
//! via `std::arch::global_asm!`, unlink/re-link `ActiveWasmFrame` across suspensions (supporting
//! nested host/Wasm reentrancy and deterministic `SA_ONSTACK` stack-overflow recovery), preserve
//! host `PKRU` around every poll/drop switch, and preserve live WasmGC roots across GC-during-suspend
//! via `GcStackChainNode` and pre-poll argument rooting. `CallAsync` is thread-bound (`!Send`)
//! and synchronous host callbacks also forbid fiber suspension while active.

use std::any::Any;
use std::cell::Cell;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

use crate::abi::{GcStackChainNode, StoreFuncRef, StoreState, WtStoreExportTrampFn};
use crate::config::EnginePool;
use crate::error::{Error, Result};
use crate::memory::{host_page_size, reset_private_pages};
use crate::signal::{
    ActiveWasmFrame, ensure_thread_altstack, resume_active_frame_chain, suspend_active_frame_to,
};
use crate::store::StoreInner;

// =========================================================================
// Architecture-Specific Fiber Context Switch (`global_asm!`)
// =========================================================================

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
std::arch::global_asm!(
    ".text",
    ".p2align 4",
    ".globl wtime_fiber_switch",
    ".type wtime_fiber_switch, @function",
    "wtime_fiber_switch:",
    "    push rbp",
    "    push rbx",
    "    push r12",
    "    push r13",
    "    push r14",
    "    push r15",
    "    sub rsp, 16",
    "    stmxcsr [rsp]",
    "    fnstcw [rsp + 4]",
    "    mov eax, [rsp]",
    "    mov r8w, [rsp + 4]",
    "    mov [rdi], rsp",
    "    mov rsp, rsi",
    "    xor eax, [rsp]",
    "    test eax, 0xffffffc0",
    "    jz 2f",
    "    ldmxcsr [rsp]",
    "2:",
    "    cmp r8w, [rsp + 4]",
    "    je 3f",
    "    fldcw [rsp + 4]",
    "3:",
    "    add rsp, 16",
    "    pop r15",
    "    pop r14",
    "    pop r13",
    "    pop r12",
    "    pop rbx",
    "    pop rbp",
    "    ret",
    ".size wtime_fiber_switch, .-wtime_fiber_switch",
    ".p2align 4",
    ".globl wtime_fiber_trampoline",
    ".type wtime_fiber_trampoline, @function",
    "wtime_fiber_trampoline:",
    "    mov rdi, r13",
    "    call r12",
    "    ud2",
    ".size wtime_fiber_trampoline, .-wtime_fiber_trampoline",
);

#[cfg(all(target_arch = "x86_64", target_os = "macos"))]
std::arch::global_asm!(
    ".text",
    ".p2align 4",
    ".globl _wtime_fiber_switch",
    "_wtime_fiber_switch:",
    "    push rbp",
    "    push rbx",
    "    push r12",
    "    push r13",
    "    push r14",
    "    push r15",
    "    sub rsp, 16",
    "    stmxcsr [rsp]",
    "    fnstcw [rsp + 4]",
    "    mov eax, [rsp]",
    "    mov r8w, [rsp + 4]",
    "    mov [rdi], rsp",
    "    mov rsp, rsi",
    "    xor eax, [rsp]",
    "    test eax, 0xffffffc0",
    "    jz 2f",
    "    ldmxcsr [rsp]",
    "2:",
    "    cmp r8w, [rsp + 4]",
    "    je 3f",
    "    fldcw [rsp + 4]",
    "3:",
    "    add rsp, 16",
    "    pop r15",
    "    pop r14",
    "    pop r13",
    "    pop r12",
    "    pop rbx",
    "    pop rbp",
    "    ret",
    ".p2align 4",
    ".globl _wtime_fiber_trampoline",
    "_wtime_fiber_trampoline:",
    "    mov rdi, r13",
    "    call r12",
    "    ud2",
);

#[cfg(all(target_arch = "aarch64", target_os = "linux"))]
std::arch::global_asm!(
    ".text",
    ".p2align 4",
    ".globl wtime_fiber_switch",
    ".type wtime_fiber_switch, @function",
    "wtime_fiber_switch:",
    "    sub sp, sp, #160",
    "    stp x19, x20, [sp, #0]",
    "    stp x21, x22, [sp, #16]",
    "    stp x23, x24, [sp, #32]",
    "    stp x25, x26, [sp, #48]",
    "    stp x27, x28, [sp, #64]",
    "    stp x29, x30, [sp, #80]",
    "    stp d8, d9, [sp, #96]",
    "    stp d10, d11, [sp, #112]",
    "    stp d12, d13, [sp, #128]",
    "    stp d14, d15, [sp, #144]",
    "    mov x9, sp",
    "    str x9, [x0]",
    "    mov sp, x1",
    "    ldp x19, x20, [sp, #0]",
    "    ldp x21, x22, [sp, #16]",
    "    ldp x23, x24, [sp, #32]",
    "    ldp x25, x26, [sp, #48]",
    "    ldp x27, x28, [sp, #64]",
    "    ldp x29, x30, [sp, #80]",
    "    ldp d8, d9, [sp, #96]",
    "    ldp d10, d11, [sp, #112]",
    "    ldp d12, d13, [sp, #128]",
    "    ldp d14, d15, [sp, #144]",
    "    add sp, sp, #160",
    "    ret",
    ".size wtime_fiber_switch, .-wtime_fiber_switch",
    ".p2align 4",
    ".globl wtime_fiber_trampoline",
    ".type wtime_fiber_trampoline, @function",
    "wtime_fiber_trampoline:",
    "    mov x0, x20",
    "    blr x19",
    "    brk #1",
    ".size wtime_fiber_trampoline, .-wtime_fiber_trampoline",
);

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
std::arch::global_asm!(
    ".text",
    ".p2align 4",
    ".globl _wtime_fiber_switch",
    "_wtime_fiber_switch:",
    "    sub sp, sp, #160",
    "    stp x19, x20, [sp, #0]",
    "    stp x21, x22, [sp, #16]",
    "    stp x23, x24, [sp, #32]",
    "    stp x25, x26, [sp, #48]",
    "    stp x27, x28, [sp, #64]",
    "    stp x29, x30, [sp, #80]",
    "    stp d8, d9, [sp, #96]",
    "    stp d10, d11, [sp, #112]",
    "    stp d12, d13, [sp, #128]",
    "    stp d14, d15, [sp, #144]",
    "    mov x9, sp",
    "    str x9, [x0]",
    "    mov sp, x1",
    "    ldp x19, x20, [sp, #0]",
    "    ldp x21, x22, [sp, #16]",
    "    ldp x23, x24, [sp, #32]",
    "    ldp x25, x26, [sp, #48]",
    "    ldp x27, x28, [sp, #64]",
    "    ldp x29, x30, [sp, #80]",
    "    ldp d8, d9, [sp, #96]",
    "    ldp d10, d11, [sp, #112]",
    "    ldp d12, d13, [sp, #128]",
    "    ldp d14, d15, [sp, #144]",
    "    add sp, sp, #160",
    "    ret",
    ".p2align 4",
    ".globl _wtime_fiber_trampoline",
    "_wtime_fiber_trampoline:",
    "    mov x0, x20",
    "    blr x19",
    "    brk #1",
);

#[cfg(all(target_arch = "x86_64", target_os = "windows"))]
std::arch::global_asm!(
    ".text",
    ".p2align 4",
    ".globl wtime_fiber_switch",
    "wtime_fiber_switch:",
    "    push rbp",
    "    push rbx",
    "    push rdi",
    "    push rsi",
    "    push r12",
    "    push r13",
    "    push r14",
    "    push r15",
    "    sub rsp, 0xc8",
    "    stmxcsr [rsp + 0x00]",
    "    fnstcw [rsp + 0x04]",
    "    mov rax, qword ptr gs:[0x08]",
    "    mov [rsp + 0x08], rax",
    "    mov rax, qword ptr gs:[0x10]",
    "    mov [rsp + 0x10], rax",
    "    mov rax, qword ptr gs:[0x1478]",
    "    mov [rsp + 0x18], rax",
    "    movups [rsp + 0x20], xmm6",
    "    movups [rsp + 0x30], xmm7",
    "    movups [rsp + 0x40], xmm8",
    "    movups [rsp + 0x50], xmm9",
    "    movups [rsp + 0x60], xmm10",
    "    movups [rsp + 0x70], xmm11",
    "    movups [rsp + 0x80], xmm12",
    "    movups [rsp + 0x90], xmm13",
    "    movups [rsp + 0xa0], xmm14",
    "    movups [rsp + 0xb0], xmm15",
    "    mov eax, [rsp + 0x00]",
    "    mov r8w, [rsp + 0x04]",
    "    mov [rcx], rsp",
    "    mov rsp, rdx",
    "    movups xmm6, [rsp + 0x20]",
    "    movups xmm7, [rsp + 0x30]",
    "    movups xmm8, [rsp + 0x40]",
    "    movups xmm9, [rsp + 0x50]",
    "    movups xmm10, [rsp + 0x60]",
    "    movups xmm11, [rsp + 0x70]",
    "    movups xmm12, [rsp + 0x80]",
    "    movups xmm13, [rsp + 0x90]",
    "    movups xmm14, [rsp + 0xa0]",
    "    movups xmm15, [rsp + 0xb0]",
    "    mov r9, [rsp + 0x08]",
    "    mov qword ptr gs:[0x08], r9",
    "    mov r9, [rsp + 0x10]",
    "    mov qword ptr gs:[0x10], r9",
    "    mov r9, [rsp + 0x18]",
    "    mov qword ptr gs:[0x1478], r9",
    "    xor eax, [rsp + 0x00]",
    "    test eax, 0xffffffc0",
    "    jz 2f",
    "    ldmxcsr [rsp + 0x00]",
    "2:",
    "    cmp r8w, [rsp + 0x04]",
    "    je 3f",
    "    fldcw [rsp + 0x04]",
    "3:",
    "    add rsp, 0xc8",
    "    pop r15",
    "    pop r14",
    "    pop r13",
    "    pop r12",
    "    pop rsi",
    "    pop rdi",
    "    pop rbx",
    "    pop rbp",
    "    ret",
    ".p2align 4",
    ".globl wtime_fiber_trampoline",
    "wtime_fiber_trampoline:",
    "    sub rsp, 32",
    "    mov rcx, r13",
    "    call r12",
    "    ud2",
);

#[cfg(any(
    all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "windows", target_arch = "x86_64")
))]
unsafe extern "C" {
    pub(crate) fn wtime_fiber_switch(old_sp: *mut usize, new_sp: usize);
    fn wtime_fiber_trampoline();
}

/// Computes a safe `OFF_STACK_FLOOR` value for a fiber stack `[lo, hi)`, clamping strictly above
/// `lo + headroom` for every fiber size so no Wasm prologue frame allocation or host/runtime
/// helper call can jump past the bottom guard page.
pub(crate) fn compute_fiber_stack_floor(lo: usize, hi: usize, max_wasm_stack: usize) -> u64 {
    let usable_bytes = hi.saturating_sub(lo);
    let max_span = max_wasm_stack.clamp(64 * 1024, 32 << 20);
    let cfg_floor = hi.saturating_sub(max_span);
    // Retain helper/host-call headroom above the bottom guard page on EVERY fiber size
    // (128 KiB on large fibers, scaling cleanly to `usable_bytes / 2` >= 32 KiB on small fibers)
    // so `stack_floor` is always strictly in `(lo, hi]`.
    let headroom = (128 * 1024).min(usable_bytes / 2);
    let min_floor = lo.saturating_add(headroom).min(hi);
    min_floor.max(cfg_floor).min(hi) as u64
}

/// RAII lease for a Windows CET-compatible native OS fiber (`CreateFiberEx` / `DeleteFiber`).
///
/// Selected automatically on Windows x86-64 when hardware-enforced CET user-mode shadow stacks
/// are active (`os_windows::is_cet_shadow_stack_active()`), so Windows natively allocates and
/// switches the fiber's shadow stack alongside its data stack across every `SwitchToFiber`.
#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
pub(crate) struct WinOsFiber {
    pub(crate) guest_fiber: *mut std::ffi::c_void,
    pub(crate) pool: Option<Arc<EnginePool>>,
}

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
impl Drop for WinOsFiber {
    fn drop(&mut self) {
        if !self.guest_fiber.is_null() {
            // SAFETY: Caller has switched back to the host fiber (or never entered `guest_fiber`)
            // before dropping `WinOsFiber`; `DeleteFiber` frees both OS stack and CET shadow stack.
            unsafe {
                crate::os_windows::DeleteFiber(self.guest_fiber);
            }
            self.guest_fiber = std::ptr::null_mut();
        }
        if let Some(pool) = self.pool.take() {
            pool.active_stacks.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// Per-thread refcounted state for Windows thread-to-fiber conversion (`ConvertThreadToFiberEx` /
/// `ConvertFiberToThread`), ensuring overlapping `CallAsync` futures and `ContFiber` switches
/// on the same OS thread never revert the thread back to a non-fiber while another lease is live.
#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WinThreadFiberLeaseState {
    host_fiber: usize,
    active_leases: usize,
    converted_by_us: bool,
}

#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
impl WinThreadFiberLeaseState {
    const EMPTY: Self = Self {
        host_fiber: 0,
        active_leases: 0,
        converted_by_us: false,
    };

    fn acquire<E>(
        &mut self,
        is_already_fiber: impl FnOnce() -> bool,
        get_current: impl FnOnce() -> std::result::Result<usize, E>,
        convert_to_fiber: impl FnOnce() -> std::result::Result<usize, E>,
    ) -> std::result::Result<usize, E> {
        if self.active_leases > 0 {
            self.active_leases = self
                .active_leases
                .checked_add(1)
                .expect("WinThreadFiberLeaseState refcount overflow");
            return Ok(self.host_fiber);
        }
        if is_already_fiber() {
            let cur = get_current()?;
            self.host_fiber = cur;
            self.active_leases = 1;
            self.converted_by_us = false;
            Ok(cur)
        } else {
            let host = convert_to_fiber()?;
            self.host_fiber = host;
            self.active_leases = 1;
            self.converted_by_us = true;
            Ok(host)
        }
    }

    fn release(&mut self, convert_to_thread: impl FnOnce()) {
        debug_assert!(self.active_leases > 0);
        self.active_leases = self.active_leases.saturating_sub(1);
        if self.active_leases == 0 {
            let should_revert = self.converted_by_us;
            self.host_fiber = 0;
            self.converted_by_us = false;
            if should_revert {
                convert_to_thread();
            }
        }
    }
}

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
thread_local! {
    static WIN_THREAD_FIBER_LEASE: Cell<WinThreadFiberLeaseState> =
        const { Cell::new(WinThreadFiberLeaseState::EMPTY) };
}

/// Refcounted thread-affine lease ensuring the current Windows OS thread remains converted to a
/// Win32 fiber across the entire lifetime of one or more overlapping `SwitchToFiber` callers
/// (`CallAsync` polls + pending yields + `Drop` unwinds, and `ContFiber` switches).
#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
pub(crate) struct WinThreadFiberGuard {
    pub(crate) host_fiber: *mut std::ffi::c_void,
}

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
impl WinThreadFiberGuard {
    pub(crate) fn ensure() -> Result<Self> {
        WIN_THREAD_FIBER_LEASE.with(|cell| {
            let mut state = cell.get();
            let host = state.acquire(
                || unsafe { crate::os_windows::IsThreadAFiber() != 0 },
                || {
                    let cur = unsafe { crate::os_windows::get_current_fiber() };
                    if cur.is_null() {
                        Err(Error::msg(
                            "Windows thread reported IsThreadAFiber but GetCurrentFiber returned null",
                        ))
                    } else {
                        Ok(cur as usize)
                    }
                },
                || {
                    let host = unsafe {
                        crate::os_windows::ConvertThreadToFiberEx(
                            std::ptr::null_mut(),
                            crate::os_windows::FIBER_FLAG_FLOAT_SWITCH,
                        )
                    };
                    if host.is_null() {
                        Err(Error::msg("ConvertThreadToFiberEx failed"))
                    } else {
                        Ok(host as usize)
                    }
                },
            )?;
            cell.set(state);
            Ok(Self {
                host_fiber: host as *mut std::ffi::c_void,
            })
        })
    }
}

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
impl Drop for WinThreadFiberGuard {
    fn drop(&mut self) {
        WIN_THREAD_FIBER_LEASE.with(|cell| {
            let mut state = cell.get();
            state.release(|| unsafe {
                let _ = crate::os_windows::ConvertFiberToThread();
            });
            cell.set(state);
        });
    }
}

// =========================================================================
// Guarded & Pooled `FiberStack`
// =========================================================================

/// Maximum contiguous virtual reservation per [`FiberStackSlab`] (64 MiB).
const MAX_FIBER_SLAB_BYTES: usize = 64 * 1024 * 1024;
/// Maximum number of stack slots in a single [`FiberStackSlab`].
const MAX_FIBER_SLAB_SLOTS: usize = 256;
/// Upper bound on activated slots retained across idle cold slabs before collapsing idle slabs
/// back to a single `PROT_NONE` VMA on Linux (`<= 16,384` VMAs, well below Linux's default
/// `vm.max_map_count = 65530`).
#[cfg(target_os = "linux")]
const MAX_RETAINED_COLD_SLOTS: usize = 8_192;

struct SlabState {
    activated: u32,
    leased: u32,
    cold_clean: Vec<u32>,
    cold_dirty: Vec<u32>,
    resetting: bool,
    counted_in_retained: bool,
}

enum ClaimAction {
    Ready,
    Activate,
    Clean,
}

/// Contiguous virtual-memory reservation carved into guard-paged `[PROT_NONE | RW stack]` slots.
///
/// Eliminates per-fiber `mmap`/`munmap` churn during high-concurrency fan-out while preserving
/// strict per-slot `PROT_NONE` (`PAGE_NOACCESS` on Windows) guard pages for every active fiber.
pub(crate) struct FiberStackSlab {
    base: *mut u8,
    total_bytes: usize,
    guard_bytes: usize,
    usable_bytes: usize,
    slot_stride: usize,
    capacity: u32,
    /// Lock-free count of currently claimable slots (`0` while full or resetting).
    available: AtomicUsize,
    state: Mutex<SlabState>,
    retained_cold: Arc<AtomicUsize>,
}

// SAFETY: Owns an exclusive anonymous mapping whose disjoint slots are synchronized via `state`.
unsafe impl Send for FiberStackSlab {}
unsafe impl Sync for FiberStackSlab {}

impl FiberStackSlab {
    fn allocate(
        usable_bytes: usize,
        capacity: u32,
        retained_cold: Arc<AtomicUsize>,
    ) -> Result<Arc<Self>> {
        let page = host_page_size();
        let guard_bytes = page;
        let slot_stride = guard_bytes
            .checked_add(usable_bytes)
            .ok_or_else(|| Error::msg("fiber stack slab stride overflow"))?;
        let total_bytes = slot_stride
            .checked_mul(capacity as usize)
            .ok_or_else(|| Error::msg("fiber stack slab size overflow"))?;

        #[cfg(unix)]
        let base = {
            #[cfg(target_os = "linux")]
            let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
            #[cfg(not(target_os = "linux"))]
            let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    total_bytes,
                    libc::PROT_NONE,
                    flags,
                    -1,
                    0,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(Error::msg("failed to reserve contiguous fiber stack slab"));
            }
            #[cfg(target_os = "linux")]
            unsafe {
                let _ = libc::madvise(ptr, total_bytes, libc::MADV_NOHUGEPAGE);
            }
            ptr.cast::<u8>()
        };
        #[cfg(windows)]
        let base = {
            let ptr = unsafe { crate::os_windows::reserve_region(total_bytes) };
            if ptr.is_null() {
                return Err(Error::msg("failed to reserve contiguous fiber stack slab"));
            }
            ptr.cast::<u8>()
        };

        Ok(Arc::new(Self {
            base,
            total_bytes,
            guard_bytes,
            usable_bytes,
            slot_stride,
            capacity,
            available: AtomicUsize::new((capacity as usize).saturating_sub(1)),
            state: Mutex::new(SlabState {
                activated: 1,
                leased: 1,
                cold_clean: Vec::new(),
                cold_dirty: Vec::new(),
                resetting: false,
                counted_in_retained: false,
            }),
            retained_cold,
        }))
    }

    #[inline]
    fn sync_available(&self, st: &SlabState) {
        let avail = if st.resetting {
            0
        } else {
            (self.capacity as usize).saturating_sub(st.leased as usize)
        };
        self.available.store(avail, Ordering::Release);
    }

    #[inline]
    fn slot_base(&self, slot_idx: u32) -> *mut u8 {
        unsafe { self.base.add((slot_idx as usize) * self.slot_stride) }
    }

    #[inline]
    fn slot_usable_ptr(&self, slot_idx: u32) -> *mut u8 {
        unsafe { self.slot_base(slot_idx).add(self.guard_bytes) }
    }

    fn activate_slot(&self, slot_idx: u32) -> Result<()> {
        let usable = self.slot_usable_ptr(slot_idx).cast::<std::ffi::c_void>();
        #[cfg(unix)]
        {
            let rc = unsafe {
                libc::mprotect(
                    usable,
                    self.usable_bytes,
                    libc::PROT_READ | libc::PROT_WRITE,
                )
            };
            if rc != 0 {
                return Err(Error::msg("failed to activate fiber stack slab slot"));
            }
        }
        #[cfg(windows)]
        {
            if !unsafe { crate::os_windows::commit_rw_pages(usable, self.usable_bytes) } {
                return Err(Error::msg("failed to commit fiber stack slab slot"));
            }
        }
        Ok(())
    }

    fn clean_slot(&self, slot_idx: u32) {
        let usable = self.slot_usable_ptr(slot_idx);
        #[cfg(unix)]
        unsafe {
            reset_private_pages(usable.cast(), self.usable_bytes);
        }
        #[cfg(windows)]
        unsafe {
            std::ptr::write_bytes(usable, 0, self.usable_bytes);
        }
    }

    fn try_claim_slot(&self) -> Option<(u32, ClaimAction)> {
        if self.available.load(Ordering::Acquire) == 0 {
            return None;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.resetting {
            self.available.store(0, Ordering::Release);
            return None;
        }
        if let Some(idx) = st.cold_clean.pop() {
            if st.counted_in_retained {
                self.retained_cold
                    .fetch_sub(st.activated as usize, Ordering::AcqRel);
                st.counted_in_retained = false;
            }
            st.leased += 1;
            self.sync_available(&st);
            return Some((idx, ClaimAction::Ready));
        }
        if st.activated < self.capacity {
            if st.counted_in_retained {
                self.retained_cold
                    .fetch_sub(st.activated as usize, Ordering::AcqRel);
                st.counted_in_retained = false;
            }
            let idx = st.activated;
            st.activated += 1;
            st.leased += 1;
            self.sync_available(&st);
            return Some((idx, ClaimAction::Activate));
        }
        if let Some(idx) = st.cold_dirty.pop() {
            if st.counted_in_retained {
                self.retained_cold
                    .fetch_sub(st.activated as usize, Ordering::AcqRel);
                st.counted_in_retained = false;
            }
            st.leased += 1;
            self.sync_available(&st);
            return Some((idx, ClaimAction::Clean));
        }
        self.sync_available(&st);
        None
    }

    fn finish_claimed_slot(
        self: &Arc<Self>,
        slot_idx: u32,
        action: ClaimAction,
    ) -> Result<FiberStack> {
        match action {
            ClaimAction::Ready => {}
            ClaimAction::Activate => {
                if let Err(err) = self.activate_slot(slot_idx) {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.leased = st.leased.saturating_sub(1);
                    if slot_idx + 1 == st.activated {
                        st.activated -= 1;
                    }
                    self.sync_available(&st);
                    return Err(err);
                }
            }
            ClaimAction::Clean => {
                self.clean_slot(slot_idx);
            }
        }
        Ok(FiberStack {
            base: self.slot_base(slot_idx),
            total_bytes: self.slot_stride,
            guard_bytes: self.guard_bytes,
            usable_bytes: self.usable_bytes,
            backing: FiberStackBacking::Slab {
                slab: Arc::clone(self),
                slot_idx,
            },
        })
    }

    fn release_cold_slot(&self, slot_idx: u32) {
        let reset_info = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.leased = st.leased.saturating_sub(1);
            st.cold_dirty.push(slot_idx);
            if st.leased == 0 && !st.resetting && !st.cold_dirty.is_empty() {
                st.resetting = true;
                self.available.store(0, Ordering::Release);
                let act = st.activated as usize;
                #[cfg(all(unix, not(target_os = "linux")))]
                let dirty_slots = std::mem::take(&mut st.cold_dirty);
                #[cfg(not(all(unix, not(target_os = "linux"))))]
                let dirty_slots: Vec<u32> = Vec::new();
                Some((act, dirty_slots))
            } else {
                self.sync_available(&st);
                None
            }
        };

        let Some((act, dirty_slots)) = reset_info else {
            return;
        };

        #[cfg(target_os = "linux")]
        {
            let _ = dirty_slots;
            let span = act * self.slot_stride;
            let rc = unsafe { libc::madvise(self.base.cast(), span, libc::MADV_DONTNEED) };
            if rc != 0 {
                for idx in 0..act as u32 {
                    self.clean_slot(idx);
                }
            }
            let over_budget = self
                .retained_cold
                .load(Ordering::Relaxed)
                .saturating_add(act)
                > MAX_RETAINED_COLD_SLOTS;
            let collapsed = if over_budget && span > 0 {
                unsafe { libc::mprotect(self.base.cast(), span, libc::PROT_NONE) == 0 }
            } else {
                false
            };
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if collapsed {
                st.cold_dirty.clear();
                st.cold_clean.clear();
                st.activated = 0;
                st.counted_in_retained = false;
            } else {
                let mut drained = std::mem::take(&mut st.cold_dirty);
                st.cold_clean.append(&mut drained);
                if !st.counted_in_retained {
                    self.retained_cold.fetch_add(act, Ordering::AcqRel);
                    st.counted_in_retained = true;
                }
            }
            st.resetting = false;
            self.sync_available(&st);
        }

        #[cfg(all(unix, not(target_os = "linux")))]
        {
            let _ = act;
            for idx in &dirty_slots {
                self.clean_slot(*idx);
            }
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.cold_clean.extend_from_slice(&dirty_slots);
            st.resetting = false;
            self.sync_available(&st);
        }

        #[cfg(windows)]
        {
            let _ = dirty_slots;
            let span = act * self.slot_stride;
            if span > 0 {
                let _ = unsafe { crate::os_windows::decommit_pages(self.base.cast(), span) };
            }
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.cold_dirty.clear();
            st.cold_clean.clear();
            st.activated = 0;
            st.counted_in_retained = false;
            st.resetting = false;
            self.sync_available(&st);
        }
    }
}

impl Drop for FiberStackSlab {
    fn drop(&mut self) {
        if let Ok(mut st) = self.state.lock()
            && st.counted_in_retained
        {
            self.retained_cold
                .fetch_sub(st.activated as usize, Ordering::AcqRel);
            st.counted_in_retained = false;
        }
        if !self.base.is_null() && self.total_bytes > 0 {
            #[cfg(unix)]
            unsafe {
                let _ = libc::munmap(self.base.cast(), self.total_bytes);
            }
            #[cfg(windows)]
            unsafe {
                let _ = crate::os_windows::release_region(self.base.cast());
            }
            self.base = std::ptr::null_mut();
            self.total_bytes = 0;
        }
    }
}

/// Lazily-grown pool of contiguous guard-paged [`FiberStackSlab`] arenas for one stack kind.
pub(crate) struct StackSlabPool {
    max_stacks: usize,
    slabs: RwLock<Vec<Arc<FiberStackSlab>>>,
    alloc_hint: AtomicUsize,
    retained_cold: Arc<AtomicUsize>,
}

impl StackSlabPool {
    pub(crate) fn new(max_stacks: usize) -> Self {
        Self {
            max_stacks,
            slabs: RwLock::new(Vec::new()),
            alloc_hint: AtomicUsize::new(0),
            retained_cold: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub(crate) fn acquire(&self, aligned_usable_bytes: usize) -> Result<FiberStack> {
        let claimed = {
            let slabs = self.slabs.read().unwrap_or_else(|e| e.into_inner());
            let len = slabs.len();
            let mut found = None;
            let mut total_capacity = 0usize;
            if len > 0 {
                let start = self.alloc_hint.load(Ordering::Relaxed) % len;
                for off in 0..len {
                    let i = (start + off) % len;
                    let slab = &slabs[i];
                    if slab.usable_bytes == aligned_usable_bytes {
                        total_capacity = total_capacity.saturating_add(slab.capacity as usize);
                        if let Some((idx, action)) = slab.try_claim_slot() {
                            if i != start {
                                self.alloc_hint.store(i, Ordering::Relaxed);
                            }
                            found = Some((Arc::clone(slab), idx, action));
                            break;
                        }
                    }
                }
            }
            (found, total_capacity)
        };

        if let Some((slab, idx, action)) = claimed.0 {
            return slab.finish_claimed_slot(idx, action);
        }

        let page = host_page_size();
        let slot_stride = page
            .checked_add(aligned_usable_bytes)
            .ok_or_else(|| Error::msg("fiber stack stride overflow"))?;
        let max_by_bytes = (MAX_FIBER_SLAB_BYTES / slot_stride).clamp(1, MAX_FIBER_SLAB_SLOTS);
        let remaining = self.max_stacks.saturating_sub(claimed.1).max(1);
        let slab_slots = remaining.min(max_by_bytes) as u32;

        let slab = FiberStackSlab::allocate(
            aligned_usable_bytes,
            slab_slots,
            Arc::clone(&self.retained_cold),
        )?;
        let stack = slab.finish_claimed_slot(0, ClaimAction::Activate)?;
        let mut slabs = self.slabs.write().unwrap_or_else(|e| e.into_inner());
        let new_idx = slabs.len();
        slabs.push(slab);
        self.alloc_hint.store(new_idx, Ordering::Relaxed);
        Ok(stack)
    }

    #[cfg(test)]
    pub(crate) fn slab_count(&self) -> usize {
        self.slabs.read().unwrap_or_else(|e| e.into_inner()).len()
    }
}

enum FiberStackBacking {
    Standalone,
    Slab {
        slab: Arc<FiberStackSlab>,
        slot_idx: u32,
    },
}

/// Guarded anonymous `mmap` stack owned by a single guest fiber (or resting scrubbed in `EnginePool`).
pub(crate) struct FiberStack {
    base: *mut u8,
    total_bytes: usize,
    guard_bytes: usize,
    pub(crate) usable_bytes: usize,
    backing: FiberStackBacking,
}

// SAFETY: Owns an exclusive anonymous mapping with no live aliases while idle or owned by one future.
unsafe impl Send for FiberStack {}

impl FiberStack {
    pub(crate) fn allocate(requested_usable_bytes: usize) -> Result<Self> {
        let page = host_page_size();
        let guard_bytes = page;
        let min_usable = (64 * 1024).max(page * 4);
        let usable_bytes = requested_usable_bytes
            .max(min_usable)
            .checked_add(page - 1)
            .ok_or_else(|| Error::msg("fiber stack size overflow"))?
            & !(page - 1);
        let total_bytes = guard_bytes
            .checked_add(usable_bytes)
            .ok_or_else(|| Error::msg("fiber stack total size overflow"))?;

        #[cfg(unix)]
        let base = {
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    total_bytes,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(Error::msg("failed to allocate guarded guest fiber stack"));
            }
            // Bottom page is strictly `PROT_NONE` so fiber stack overflow faults deterministically.
            let rc = unsafe { libc::mprotect(ptr, guard_bytes, libc::PROT_NONE) };
            if rc != 0 {
                unsafe {
                    let _ = libc::munmap(ptr, total_bytes);
                }
                return Err(Error::msg("failed to install PROT_NONE fiber guard page"));
            }
            ptr.cast::<u8>()
        };
        #[cfg(windows)]
        let base = {
            // Reserve `total_bytes` (`PAGE_NOACCESS`), then commit only the usable stack above
            // the bottom guard page so the guard page stays uncommitted `PAGE_NOACCESS`.
            let ptr = unsafe { crate::os_windows::reserve_region(total_bytes) };
            if ptr.is_null() {
                return Err(Error::msg("failed to reserve guarded guest fiber stack"));
            }
            let usable_ptr =
                unsafe { ptr.cast::<u8>().add(guard_bytes).cast::<std::ffi::c_void>() };
            if !unsafe { crate::os_windows::commit_rw_pages(usable_ptr, usable_bytes) } {
                unsafe {
                    let _ = crate::os_windows::release_region(ptr);
                }
                return Err(Error::msg("failed to commit guarded guest fiber stack"));
            }
            ptr.cast::<u8>()
        };
        Ok(Self {
            base,
            total_bytes,
            guard_bytes,
            usable_bytes,
            backing: FiberStackBacking::Standalone,
        })
    }

    #[inline]
    pub(crate) fn usable_lo(&self) -> usize {
        (self.base as usize) + self.guard_bytes
    }

    #[inline]
    pub(crate) fn usable_hi(&self) -> usize {
        (self.base as usize) + self.total_bytes
    }

    /// Computes a safe `OFF_STACK_FLOOR` value for this fiber stack, clamping strictly above
    /// `usable_lo + headroom` for every fiber size so no Wasm prologue frame allocation or
    /// host/runtime helper call can jump past the bottom `PROT_NONE` guard page.
    pub(crate) fn compute_stack_floor(&self, max_wasm_stack: usize) -> u64 {
        compute_fiber_stack_floor(self.usable_lo(), self.usable_hi(), max_wasm_stack)
    }

    /// Scrubs dirty usable stack pages before returning this stack to the warm pool.
    pub(crate) fn scrub_for_reuse(&mut self, keep_resident: usize) {
        #[cfg(test)]
        TEST_SCRUB_CALLS.with(|c| c.set(c.get() + 1));
        let page = host_page_size();
        let keep = (keep_resident.min(self.usable_bytes) + page - 1) & !(page - 1);
        let discard = self.usable_bytes.saturating_sub(keep);
        let lo = self.usable_lo();
        if discard > 0 {
            // Discard cold lower stack pages (`lo .. lo + discard`).
            unsafe {
                reset_private_pages(lo as *mut std::ffi::c_void, discard);
            }
        }
        if keep > 0 {
            // Zero any hot resident top-of-stack pages retained for warm reuse.
            unsafe {
                std::ptr::write_bytes((lo + discard) as *mut u8, 0, keep);
            }
        }
    }

    /// Initializes the top of this fiber stack so the first `wtime_fiber_switch` enters
    /// `entry(arg)` with strict ABI stack alignment (`rsp % 16 == 8` on x86-64, `sp % 16 == 0`
    /// on AArch64) and default FP control state.
    #[cfg(all(any(target_os = "linux", target_os = "macos"), target_arch = "x86_64"))]
    pub(crate) unsafe fn init_context<T>(
        &mut self,
        entry: extern "C" fn(*mut T) -> !,
        arg: *mut T,
    ) -> usize {
        let hi = self.usable_hi();
        debug_assert_eq!(hi & 15, 0);
        let init_sp = hi - 72;
        unsafe {
            std::ptr::write_bytes(init_sp as *mut u8, 0, 72);
            // `[hi - 8]`  = return address popped by `wtime_fiber_switch` (`wtime_fiber_trampoline`)
            // `[hi - 32]` = r12 = entry
            // `[hi - 40]` = r13 = arg
            // `[hi - 72]` = mxcsr (0x1f80) | (x87 fcw 0x037f << 32)
            *((hi - 8) as *mut usize) = wtime_fiber_trampoline as *const () as usize;
            *((hi - 32) as *mut usize) = entry as usize;
            *((hi - 40) as *mut usize) = arg as usize;
            *((hi - 72) as *mut u32) = 0x1f80;
            *((hi - 68) as *mut u16) = 0x037f;
        }
        init_sp
    }

    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    pub(crate) unsafe fn init_context<T>(
        &mut self,
        entry: extern "C" fn(*mut T) -> !,
        arg: *mut T,
    ) -> usize {
        let hi = self.usable_hi();
        let lo = self.usable_lo();
        let dealloc = self.base as usize;
        debug_assert_eq!(hi & 15, 0);
        let init_sp = hi - 0x110;
        unsafe {
            std::ptr::write_bytes(init_sp as *mut u8, 0, 0x110);
            // `[init_sp + 0x00]` = mxcsr (`0x1f80`), `[init_sp + 0x04]` = x87 fcw (`0x037f`)
            // `[init_sp + 0x08]` = TEB StackBase (`hi`)
            // `[init_sp + 0x10]` = TEB StackLimit (`lo`)
            // `[init_sp + 0x18]` = TEB DeallocationStack (`self.base`)
            // `[init_sp + 0x20..0xc0]` = xmm6..xmm15 (zeroed)
            // `[init_sp + 0xd8]` = r13 = arg
            // `[init_sp + 0xe0]` = r12 = entry
            // `[init_sp + 0x108]` = return address (`wtime_fiber_trampoline`)
            *(init_sp as *mut u32) = 0x1f80;
            *((init_sp + 0x04) as *mut u16) = 0x037f;
            *((init_sp + 0x08) as *mut usize) = hi;
            *((init_sp + 0x10) as *mut usize) = lo;
            *((init_sp + 0x18) as *mut usize) = dealloc;
            *((init_sp + 0xd8) as *mut usize) = arg as usize;
            *((init_sp + 0xe0) as *mut usize) = entry as usize;
            *((init_sp + 0x108) as *mut usize) = wtime_fiber_trampoline as *const () as usize;
        }
        init_sp
    }

    #[cfg(all(any(target_os = "linux", target_os = "macos"), target_arch = "aarch64"))]
    pub(crate) unsafe fn init_context<T>(
        &mut self,
        entry: extern "C" fn(*mut T) -> !,
        arg: *mut T,
    ) -> usize {
        let hi = self.usable_hi();
        debug_assert_eq!(hi & 15, 0);
        let init_sp = hi - 160;
        unsafe {
            std::ptr::write_bytes(init_sp as *mut u8, 0, 160);
            // `[init_sp + 0]`  = x19 = entry
            // `[init_sp + 8]`  = x20 = arg
            // `[init_sp + 88]` = x30 (LR) = wtime_fiber_trampoline
            *(init_sp as *mut usize) = entry as usize;
            *((init_sp + 8) as *mut usize) = arg as usize;
            *((init_sp + 88) as *mut usize) = wtime_fiber_trampoline as *const () as usize;
        }
        init_sp
    }

    /// Initializes a continuation fiber context strictly below `top_hi` (allowing `ContFiber`
    /// metadata to be embedded in `[top_hi .. usable_hi)` with zero heap allocation) matching
    /// `cont::cont_fiber_switch` (6 callee-saved GPRs + return address, 56 bytes total).
    #[cfg(all(any(target_os = "linux", target_os = "macos"), target_arch = "x86_64"))]
    pub(crate) unsafe fn init_context_cont_at<T>(
        &mut self,
        top_hi: usize,
        entry: extern "C" fn(*mut T) -> !,
        arg: *mut T,
    ) -> usize {
        debug_assert_eq!(top_hi & 15, 0);
        debug_assert!(top_hi <= self.usable_hi() && top_hi >= self.usable_lo() + 56);
        let init_sp = top_hi - 56;
        unsafe {
            std::ptr::write_bytes(init_sp as *mut u8, 0, 56);
            // `[top_hi - 8]`  = return address popped by `wtime_cont_switch` (`wtime_fiber_trampoline`)
            // `[top_hi - 32]` = r12 = entry
            // `[top_hi - 40]` = r13 = arg
            *((top_hi - 8) as *mut usize) = wtime_fiber_trampoline as *const () as usize;
            *((top_hi - 32) as *mut usize) = entry as usize;
            *((top_hi - 40) as *mut usize) = arg as usize;
        }
        init_sp
    }

    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    pub(crate) unsafe fn init_context_cont_at<T>(
        &mut self,
        top_hi: usize,
        entry: extern "C" fn(*mut T) -> !,
        arg: *mut T,
    ) -> usize {
        let lo = self.usable_lo();
        let dealloc = self.base as usize;
        debug_assert_eq!(top_hi & 15, 0);
        debug_assert!(top_hi <= self.usable_hi() && top_hi >= lo + 0x110);
        let init_sp = top_hi - 0x110;
        unsafe {
            std::ptr::write_bytes(init_sp as *mut u8, 0, 0x110);
            *(init_sp as *mut u32) = 0x1f80;
            *((init_sp + 0x04) as *mut u16) = 0x037f;
            *((init_sp + 0x08) as *mut usize) = top_hi;
            *((init_sp + 0x10) as *mut usize) = lo;
            *((init_sp + 0x18) as *mut usize) = dealloc;
            *((init_sp + 0xd8) as *mut usize) = arg as usize;
            *((init_sp + 0xe0) as *mut usize) = entry as usize;
            *((init_sp + 0x108) as *mut usize) = wtime_fiber_trampoline as *const () as usize;
        }
        init_sp
    }

    #[cfg(all(any(target_os = "linux", target_os = "macos"), target_arch = "aarch64"))]
    pub(crate) unsafe fn init_context_cont_at<T>(
        &mut self,
        top_hi: usize,
        entry: extern "C" fn(*mut T) -> !,
        arg: *mut T,
    ) -> usize {
        debug_assert_eq!(top_hi & 15, 0);
        debug_assert!(top_hi <= self.usable_hi() && top_hi >= self.usable_lo() + 160);
        let init_sp = top_hi - 160;
        unsafe {
            std::ptr::write_bytes(init_sp as *mut u8, 0, 160);
            *(init_sp as *mut usize) = entry as usize;
            *((init_sp + 8) as *mut usize) = arg as usize;
            *((init_sp + 88) as *mut usize) = wtime_fiber_trampoline as *const () as usize;
        }
        init_sp
    }
}

#[cfg(test)]
thread_local! {
    static TEST_SCRUB_CALLS: Cell<usize> = const { Cell::new(0) };
}

impl Drop for FiberStack {
    fn drop(&mut self) {
        if self.base.is_null() || self.total_bytes == 0 {
            return;
        }
        match std::mem::replace(&mut self.backing, FiberStackBacking::Standalone) {
            FiberStackBacking::Standalone => {
                #[cfg(unix)]
                unsafe {
                    let _ = libc::munmap(self.base.cast(), self.total_bytes);
                }
                #[cfg(windows)]
                unsafe {
                    let _ = crate::os_windows::release_region(self.base.cast());
                }
            }
            FiberStackBacking::Slab { slab, slot_idx } => {
                slab.release_cold_slot(slot_idx);
            }
        }
        self.base = std::ptr::null_mut();
        self.total_bytes = 0;
    }
}

/// Selects which warm stack bucket a [`PooledFiberStack`] returns to in [`EnginePool`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FiberStackKind {
    Async,
    Cont,
}

/// RAII lease for a guarded `FiberStack`, returning it scrubbed to `EnginePool` on drop.
pub(crate) struct PooledFiberStack {
    stack: Option<FiberStack>,
    pool: Option<Arc<EnginePool>>,
    kind: FiberStackKind,
}

impl PooledFiberStack {
    pub(crate) fn new(
        stack: FiberStack,
        pool: Option<Arc<EnginePool>>,
        kind: FiberStackKind,
    ) -> Self {
        Self {
            stack: Some(stack),
            pool,
            kind,
        }
    }

    #[inline]
    pub(crate) fn stack(&self) -> &FiberStack {
        self.stack.as_ref().expect("fiber stack still leased")
    }

    #[inline]
    pub(crate) fn stack_mut(&mut self) -> &mut FiberStack {
        self.stack.as_mut().expect("fiber stack still leased")
    }
}

impl Drop for PooledFiberStack {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            if let Some(mut stack) = self.stack.take()
                && pool.try_reserve_warm_stack()
            {
                // Reserve a warm slot BEFORE scrubbing so overflow stacks evicted past
                // `max_unused_warm_slots` skip `madvise`/`memset` and `munmap` directly.
                stack.scrub_for_reuse(pool.async_stack_keep_resident);
                pool.push_reserved_warm_stack(self.kind, stack);
            }
            // Otherwise `stack` drops here and calls `munmap`.
            pool.active_stacks.fetch_sub(1, Ordering::AcqRel);
        }
        // OnDemand: `self.stack` drops here and calls `munmap`.
    }
}

// =========================================================================
// Thread-Local Active Fiber State & Suspend/Resume Primitives
// =========================================================================

pub(crate) struct FiberControl {
    pub(crate) host_sp: usize,
    pub(crate) fiber_sp: usize,
    pub(crate) store_ptr: *mut StoreInner,
    pub(crate) poll_cx: *mut Context<'static>,
    pub(crate) aborting: bool,
    pub(crate) finished: bool,
    pub(crate) stack_lo: usize,
    pub(crate) stack_hi: usize,
    pub(crate) stack_floor: u64,
    pub(crate) root_frame: *mut ActiveWasmFrame,
    /// Nesting depth of active synchronous host callbacks on the enclosing async fiber
    /// (`> 0` forbids async suspension).
    pub(crate) sync_host_callback_depth: usize,
    /// Host thread's `PKRU` captured at the start of the current `CallAsync::poll` or `Drop`.
    pub(crate) host_pkru: u32,
    /// When `true` on Windows x86-64 (CET active), suspend/resume switches via Win32 `SwitchToFiber`.
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    pub(crate) win_os_fiber_mode: bool,
    /// Host Win32 fiber pointer to return to on suspend/exit (updated on every `poll`/`drop`).
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    pub(crate) win_host_fiber: *mut std::ffi::c_void,
    /// Guest Win32 fiber pointer created via `CreateFiberEx` when `win_os_fiber_mode == true`.
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    pub(crate) win_guest_fiber: *mut std::ffi::c_void,
    /// Active guest Win32 fiber to resume on the next `CallAsync::poll` or `Drop` (equals
    /// `win_guest_fiber` normally, or the suspended nested `ContFiber`'s `win_guest_fiber` when
    /// an async host import or fuel yield suspended from inside a Wasm continuation).
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    pub(crate) win_resume_fiber: *mut std::ffi::c_void,
}

thread_local! {
    static ACTIVE_FIBER: Cell<*mut FiberControl> = const { Cell::new(std::ptr::null_mut()) };
    static ACTIVE_ASYNC_FIBER: Cell<*mut FiberControl> = const { Cell::new(std::ptr::null_mut()) };
}

#[inline]
pub(crate) fn current_fiber_control() -> Option<*mut FiberControl> {
    let ptr = ACTIVE_FIBER.with(Cell::get);
    if ptr.is_null() { None } else { Some(ptr) }
}

#[inline(always)]
pub(crate) fn replace_active_fiber(ctrl: *mut FiberControl) -> *mut FiberControl {
    ACTIVE_FIBER.with(|slot| slot.replace(ctrl))
}

#[inline(always)]
pub(crate) fn set_active_fiber(ctrl: *mut FiberControl) {
    ACTIVE_FIBER.with(|slot| slot.set(ctrl));
}

#[inline]
pub(crate) fn current_async_fiber() -> Option<*mut FiberControl> {
    let ptr = ACTIVE_ASYNC_FIBER.with(Cell::get);
    if ptr.is_null() { None } else { Some(ptr) }
}

#[inline(always)]
pub(crate) fn is_active_async_fiber_for(store_ptr: *const StoreInner) -> bool {
    let ptr = ACTIVE_ASYNC_FIBER.with(Cell::get);
    !ptr.is_null() && unsafe { std::ptr::eq((*ptr).store_ptr, store_ptr) }
}

#[inline]
pub(crate) fn replace_active_async_fiber(ctrl: *mut FiberControl) -> *mut FiberControl {
    ACTIVE_ASYNC_FIBER.with(|slot| slot.replace(ctrl))
}

#[inline]
pub(crate) fn set_active_async_fiber(ctrl: *mut FiberControl) {
    ACTIVE_ASYNC_FIBER.with(|slot| slot.set(ctrl));
}

/// Returns `(stack_lo, stack_hi, stack_floor)` when executing on a managed guest fiber.
#[inline]
pub(crate) fn current_fiber_bounds() -> Option<(usize, usize, u64)> {
    let ptr = current_fiber_control()?;
    let ctrl = unsafe { &*ptr };
    Some((ctrl.stack_lo, ctrl.stack_hi, ctrl.stack_floor))
}

/// Records the first `ActiveWasmFrame` pushed while executing on an active guest fiber so
/// `suspend_current_fiber` detaches the entire fiber frame chain (including when `call_async`
/// entered a host function that subsequently re-entered native Wasm).
#[inline]
pub(crate) fn on_push_active_frame(frame: *mut ActiveWasmFrame) {
    if let Some(ptr) = current_fiber_control() {
        let ctrl = unsafe { &mut *ptr };
        if ctrl.root_frame.is_null() {
            ctrl.root_frame = frame;
        }
    }
}

/// Clears `FiberControl::root_frame` when the outermost `ActiveWasmFrame` established on the
/// current guest fiber pops (leaving nested inner frame pops undisturbed).
#[inline]
pub(crate) fn on_pop_active_frame(frame: *mut ActiveWasmFrame) {
    if let Some(ptr) = current_fiber_control() {
        let ctrl = unsafe { &mut *ptr };
        if ctrl.root_frame == frame {
            ctrl.root_frame = std::ptr::null_mut();
        }
    }
}

/// RAII guard tracking execution inside a synchronous Rust host callback on the active async fiber.
/// While `sync_host_callback_depth > 0`, async fiber suspension is strictly forbidden (even across
/// nested Wasm continuation fibers) so synchronous host stack frames (which may hold `!Send` guards
/// or assume non-suspending Rust semantics) can never be suspended or unwound mid-call. Also
/// delimits Wasm stack-switching continuations by saving and clearing `ACTIVE_CONT_FIBER` across
/// the Rust callback boundary.
pub(crate) struct SyncHostCallbackGuard {
    async_ctrl: Option<*mut FiberControl>,
    prev_cont_fiber: *mut crate::cont::ContFiber,
}

impl SyncHostCallbackGuard {
    #[inline]
    pub(crate) fn enter() -> Self {
        let async_ctrl = current_async_fiber();
        if let Some(ptr) = async_ctrl {
            unsafe {
                (*ptr).sync_host_callback_depth = (*ptr).sync_host_callback_depth.saturating_add(1);
            }
        }
        let prev_cont_fiber = crate::cont::replace_active_cont_fiber(std::ptr::null_mut());
        Self {
            async_ctrl,
            prev_cont_fiber,
        }
    }
}

impl Drop for SyncHostCallbackGuard {
    #[inline]
    fn drop(&mut self) {
        crate::cont::set_active_cont_fiber(self.prev_cont_fiber);
        if let Some(ptr) = self.async_ctrl {
            unsafe {
                (*ptr).sync_host_callback_depth = (*ptr).sync_host_callback_depth.saturating_sub(1);
            }
        }
    }
}

/// Suspends the currently running guest fiber (either the root `CallAsync` fiber or a nested Wasm
/// `ContFiber` executing beneath `CallAsync`) directly back to the host `CallAsync::poll` caller.
///
/// Unlinks the entire `[ACTIVE_FRAME ..= async_ctrl.root_frame]` chain from the OS thread before
/// switching to the host stack, saves the active inner fiber and continuation TLS pointers, and
/// restores them (re-installing `sigaltstack` if needed) on resume.
pub(crate) fn suspend_current_fiber() -> Result<()> {
    let async_ptr = current_async_fiber()
        .ok_or_else(|| Error::msg("cannot suspend outside of an async guest fiber"))?;
    let async_ctrl = unsafe { &mut *async_ptr };
    if async_ctrl.sync_host_callback_depth > 0 {
        return Err(Error::msg(
            "cannot suspend guest fiber while inside a synchronous host callback",
        ));
    }
    if async_ctrl.aborting {
        return Err(Error::msg("async Wasm call cancelled before completion"));
    }
    let root_frame = async_ctrl.root_frame;
    let saved_chain_head = if !root_frame.is_null() {
        unsafe { suspend_active_frame_to(root_frame) }
    } else {
        std::ptr::null_mut()
    };

    let saved_active_fiber = ACTIVE_FIBER.with(Cell::get);
    let saved_active_cont = crate::cont::replace_active_cont_fiber(std::ptr::null_mut());

    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    if async_ctrl.win_os_fiber_mode {
        let cur_win_fiber = if !saved_active_fiber.is_null() {
            unsafe { (*saved_active_fiber).win_guest_fiber }
        } else {
            async_ctrl.win_guest_fiber
        };
        async_ctrl.win_resume_fiber = cur_win_fiber;
        unsafe {
            crate::os_windows::SwitchToFiber(async_ctrl.win_host_fiber);
        }
    } else {
        unsafe {
            wtime_fiber_switch(&mut async_ctrl.fiber_sp, async_ctrl.host_sp);
        }
    }

    #[cfg(all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    unsafe {
        wtime_fiber_switch(&mut async_ctrl.fiber_sp, async_ctrl.host_sp);
    }

    set_active_fiber(saved_active_fiber);
    crate::cont::set_active_cont_fiber(saved_active_cont);

    ensure_thread_altstack();
    if !root_frame.is_null() {
        unsafe { resume_active_frame_chain(saved_chain_head, root_frame) };
    }
    let async_ctrl = unsafe { &mut *async_ptr };
    if async_ctrl.aborting {
        return Err(Error::msg("async Wasm call cancelled before completion"));
    }
    Ok(())
}

/// Drives an inner Rust `Future` to completion from inside an async host callback running under
/// `CallAsync` (including inside nested Wasm `stack-switching` continuations), cooperatively
/// yielding `Poll::Pending` back to the host executor.
pub(crate) fn block_on_fiber<F: Future>(store_ptr: *mut StoreInner, fut: F) -> Result<F::Output> {
    let mut fut = std::pin::pin!(fut);
    loop {
        let async_ptr = current_async_fiber()
            .filter(|&ptr| unsafe { std::ptr::eq((*ptr).store_ptr, store_ptr) })
            .ok_or_else(|| {
                Error::msg(
                    "async host import cannot be invoked synchronously; use TypedFunc::call_async",
                )
            })?;
        let async_ctrl = unsafe { &mut *async_ptr };
        if async_ctrl.sync_host_callback_depth > 0 {
            return Err(Error::msg(
                "async host import cannot be invoked beneath a synchronous host callback",
            ));
        }
        if async_ctrl.aborting {
            return Err(Error::msg("async Wasm call cancelled before completion"));
        }
        let cx_ptr = async_ctrl.poll_cx;
        if cx_ptr.is_null() {
            return Err(Error::msg("missing async poll Context on guest fiber"));
        }
        let cx = unsafe { &mut *cx_ptr };
        match fut.as_mut().poll(cx) {
            Poll::Ready(out) => return Ok(out),
            Poll::Pending => {
                suspend_current_fiber()?;
            }
        }
    }
}

/// Like [`block_on_fiber`], but when invoked outside an async guest fiber (or beneath a
/// synchronous host callback) polls `fut` once synchronously with a no-op waker so non-suspending
/// cross-component calls succeed under both `call` and `call_async`, while still cooperatively
/// suspending whenever an async fiber is active.
pub(crate) fn block_on_fiber_or_sync_ready<F: Future>(
    store_ptr: *mut StoreInner,
    fut: F,
) -> Result<F::Output> {
    let on_fiber = current_async_fiber()
        .filter(|&ptr| unsafe {
            std::ptr::eq((*ptr).store_ptr, store_ptr) && (*ptr).sync_host_callback_depth == 0
        })
        .is_some();
    if on_fiber {
        return block_on_fiber(store_ptr, fut);
    }
    let mut fut = std::pin::pin!(fut);
    let noop = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(noop);
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(out) => Ok(out),
        Poll::Pending => Err(Error::msg(
            "async component function cannot suspend synchronously; use call_async",
        )),
    }
}

/// Native `StoreState::fuel_yield_fn` callback invoked by `HELPER_STORE_FUEL_YIELD` when
/// `[store_ptr + STORE_OFF_FUEL]` drops below the required check cost while
/// `fuel_async_yield_interval` is active on a guest fiber.
///
/// Reconciles consumed fuel back into `StoreInner::fuel`; if total fuel is genuinely `< cost`,
/// immediately returns `TRAP_OUT_OF_FUEL`. Otherwise links a stack-pinned `GcStackChainNode`
/// so GC-during-suspend relocates all live WasmGC roots on the suspended fiber stack, wakes the
/// current task's `Waker`, suspends back to the host executor, and refills the next quantum on
/// resume. Never suspends while inside a synchronous host callback (`sync_host_callback_depth > 0`).
#[cfg(target_arch = "x86_64")]
pub(crate) extern "sysv64" fn store_fuel_yield_cb(
    store_ptr: *mut StoreState,
    ctx_ptr: *mut u8,
    ret_rsp: u64,
    cost: u64,
) -> u32 {
    store_fuel_yield_impl(store_ptr, ctx_ptr, ret_rsp, cost)
}

#[cfg(not(target_arch = "x86_64"))]
pub(crate) extern "C" fn store_fuel_yield_cb(
    store_ptr: *mut StoreState,
    ctx_ptr: *mut u8,
    ret_rsp: u64,
    cost: u64,
) -> u32 {
    store_fuel_yield_impl(store_ptr, ctx_ptr, ret_rsp, cost)
}

#[inline(always)]
fn store_fuel_yield_impl(
    store_ptr: *mut StoreState,
    _ctx_ptr: *mut u8,
    ret_rsp: u64,
    cost: u64,
) -> u32 {
    let store = unsafe { &mut *(store_ptr as *mut StoreInner) };
    if let Some(loaded) = store.fuel_active_loaded.take() {
        store.sync_fuel_from_guest(loaded);
    }
    let avail = store.fuel.unwrap_or(0);
    if avail < cost {
        // Leave remaining fuel intact in `StoreState::fuel` and trap OutOfFuel.
        let rem = avail.min(i64::MAX as u64) as i64;
        store.state.fuel = rem;
        store.fuel_active_loaded = Some(rem);
        return wtime_aot::x64::TRAP_OUT_OF_FUEL;
    }

    // Check if we are running under an active `CallAsync` fiber for this Store outside synchronous
    // host callbacks (including inside nested Wasm `ContFiber`s).
    let async_ptr = match current_async_fiber() {
        Some(ptr)
            if unsafe {
                std::ptr::eq((*ptr).store_ptr, store_ptr as *mut StoreInner)
                    && (*ptr).sync_host_callback_depth == 0
                    && !(*ptr).poll_cx.is_null()
            } =>
        {
            ptr
        }
        _ => {
            // Outside an async fiber OR inside a synchronous host callback: never suspend; refill
            // remaining Store fuel directly so execution completes or hits genuine `OutOfFuel`.
            let reloaded = avail.min(i64::MAX as u64) as i64;
            store.state.fuel = reloaded;
            store.fuel_active_loaded = Some(reloaded);
            return 0;
        }
    };

    let async_ctrl = unsafe { &mut *async_ptr };
    if async_ctrl.aborting {
        return crate::abi::TRAP_INTERRUPT_CODE;
    }

    // Pin a `GcStackChainNode` on the fiber stack so GC triggered while suspended walks and
    // relocates all live WasmGC registers & stack spill slots at `ret_rsp`.
    let prev_chain = store.state.gc_stack_chain;
    let prev_stop = store.state.gc_walk_stop_rsp;
    let node = GcStackChainNode {
        prev_chain,
        outer_paused_ret_rsp: ret_rsp,
        outer_stop_rsp: prev_stop,
    };
    store.state.gc_stack_chain = std::ptr::addr_of!(node) as u64;
    store.state.gc_walk_stop_rsp = 0;

    // Restore host PKRU before invoking arbitrary `Waker` code or suspending back to the host.
    let _mpk_escape = crate::mpk::PkeyHostEscapeGuard::enter(store.mpk_pkey());
    if !async_ctrl.poll_cx.is_null() {
        // Schedule immediate re-poll on the host async executor after yielding this fuel slice.
        let cx = unsafe { &mut *async_ctrl.poll_cx };
        cx.waker().wake_by_ref();
    }
    let suspend_res = suspend_current_fiber();
    drop(_mpk_escape);

    // Re-borrow `store` cleanly after resuming from suspension (GC may have mutated `store.gc`).
    let store = unsafe { &mut *(store_ptr as *mut StoreInner) };
    store.state.gc_stack_chain = prev_chain;
    store.state.gc_walk_stop_rsp = prev_stop;

    if suspend_res.is_err() {
        return crate::abi::TRAP_INTERRUPT_CODE;
    }

    let avail_after = store.fuel.unwrap_or(0);
    if avail_after < cost {
        let rem = avail_after.min(i64::MAX as u64) as i64;
        store.state.fuel = rem;
        store.fuel_active_loaded = Some(rem);
        return wtime_aot::x64::TRAP_OUT_OF_FUEL;
    }

    let interval = store.fuel_async_yield_interval.unwrap_or(u64::MAX);
    let next_slice = avail_after.min(interval.max(cost)).min(i64::MAX as u64) as i64;
    store.state.fuel = next_slice;
    store.fuel_active_loaded = Some(next_slice);
    0
}

// =========================================================================
// `CallAsync<'a, Results>` Future
// =========================================================================

pub(crate) struct FiberRunState {
    pub(crate) ctrl: FiberControl,
    store_ptr: *mut StoreInner,
    fr: StoreFuncRef,
    cached_tramp: Option<WtStoreExportTrampFn>,
    args: Vec<u64>,
    rets: Vec<u64>,
    outcome: Option<std::result::Result<Result<()>, Box<dyn Any + Send>>>,
}

fn run_fiber_body(state_ptr: *mut FiberRunState) {
    let state = unsafe { &mut *state_ptr };
    let store_ptr = state.store_ptr;
    let fr = state.fr;
    let cached_tramp = state.cached_tramp;
    let args_ptr = state.args.as_ptr();
    let args_len = state.args.len();
    let rets_ptr = state.rets.as_mut_ptr();
    let rets_len = state.rets.len();
    let stack_lo = state.ctrl.stack_lo;
    let stack_hi = state.ctrl.stack_hi;
    let stack_floor = state.ctrl.stack_floor;

    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let inner = unsafe { &mut *store_ptr };
        let args = if args_len == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(args_ptr, args_len) }
        };
        let rets = if rets_len == 0 {
            &mut []
        } else {
            unsafe { std::slice::from_raw_parts_mut(rets_ptr, rets_len) }
        };

        // Enable resumable native fuel-yield callback iff `fuel_async_yield_interval` is configured.
        let prev_yield_fn = inner.state.fuel_yield_fn;
        if inner.engine.config().consume_fuel && inner.fuel_async_yield_interval.is_some() {
            inner.state.fuel_yield_fn = Some(store_fuel_yield_cb);
        }

        // Save previous OS stack floor metadata and install exact fiber stack bounds.
        let prev_lo = inner.stamped_stack_lo;
        let prev_hi = inner.stamped_stack_hi;
        let prev_floor = inner.stamped_stack_floor;
        let prev_entry_sp = inner.stamped_entry_sp;
        let prev_is_os = inner.stamped_floor_is_os_bound;
        let prev_stamped_len = inner.stamped_instances_len;
        let prev_fast_tok = inner.fast_ready_token;
        let prev_fast_len = inner.fast_ready_instances_len;

        inner.stamp_exact_stack_bounds(stack_lo, stack_hi, stack_floor);

        let call_res = crate::instance::invoke_store_func_on_fiber(
            inner,
            fr,
            cached_tramp,
            args,
            rets,
            stack_lo,
            stack_hi,
            stack_floor,
        );

        inner.state.fuel_yield_fn = prev_yield_fn;
        inner.stamped_stack_lo = prev_lo;
        inner.stamped_stack_hi = prev_hi;
        inner.stamped_stack_floor = prev_floor;
        inner.stamped_entry_sp = prev_entry_sp;
        inner.stamped_floor_is_os_bound = prev_is_os;
        inner.stamped_instances_len = 0; // force re-stamp on next OS-stack entry
        let _ = prev_stamped_len;
        inner.fast_ready_token = prev_fast_tok;
        inner.fast_ready_instances_len = usize::MAX;
        let _ = prev_fast_len;
        call_res
    }));

    let state = unsafe { &mut *state_ptr };
    state.outcome = Some(res);
    state.ctrl.root_frame = std::ptr::null_mut();
    state.ctrl.finished = true;
}

extern "C" fn fiber_call_entry(state_ptr: *mut FiberRunState) -> ! {
    run_fiber_body(state_ptr);
    let state = unsafe { &mut *state_ptr };

    #[cfg(any(
        all(
            any(target_os = "linux", target_os = "macos"),
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
        all(target_os = "windows", target_arch = "x86_64")
    ))]
    unsafe {
        wtime_fiber_switch(&mut state.ctrl.fiber_sp, state.ctrl.host_sp);
    }
    unreachable!("resumed completed guest fiber");
}

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
unsafe extern "system" fn win_os_fiber_entry(param: *mut std::ffi::c_void) {
    crate::signal::ensure_fiber_stack_guarantee();
    let state_ptr = param.cast::<FiberRunState>();
    let state = unsafe { &mut *state_ptr };
    let max_wasm_stack = unsafe { (*state.store_ptr).engine.config().max_wasm_stack };
    if let Some((lo, hi)) = crate::os_windows::current_thread_stack_limits() {
        state.ctrl.stack_lo = lo;
        state.ctrl.stack_hi = hi;
        state.ctrl.stack_floor = compute_fiber_stack_floor(lo, hi, max_wasm_stack);
    } else {
        let approx_hi = (std::ptr::addr_of!(state_ptr) as usize + 4095) & !4095;
        let approx_lo = approx_hi.saturating_sub(max_wasm_stack.clamp(64 * 1024, 2 << 20));
        state.ctrl.stack_lo = approx_lo;
        state.ctrl.stack_hi = approx_hi;
        state.ctrl.stack_floor = compute_fiber_stack_floor(approx_lo, approx_hi, max_wasm_stack);
    }
    run_fiber_body(state_ptr);
    let state = unsafe { &mut *state_ptr };
    unsafe {
        crate::os_windows::SwitchToFiber(state.ctrl.win_host_fiber);
    }
    unreachable!("resumed completed Windows OS guest fiber");
}

fn noop_waker() -> Waker {
    unsafe fn clone(_: *const ()) -> RawWaker {
        RawWaker::new(std::ptr::null(), &VTABLE)
    }
    unsafe fn noop(_: *const ()) {}
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
    // SAFETY: No-op vtable never dereferences the null data pointer.
    unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
}

/// Future returned by [`crate::TypedFunc::call_async`] and [`crate::Func::call_async`].
///
/// Runs the target Wasm function on a managed, guard-page-protected guest fiber (pooled when
/// `PoolingAllocationConfig::total_stacks` is enabled), cooperatively yielding `Poll::Pending`
/// whenever an async host callback (`Linker::func_wrap_async`) suspends or the Store's
/// `fuel_async_yield_interval` quantum expires.
///
/// Intentionally `!Send` (thread-bound to the polling OS thread) so host stack frames inside a
/// suspended fiber can never migrate non-`Send` locals across OS threads; synchronous host
/// callbacks also forbid suspension while active.
pub struct CallAsync<'a, Results> {
    store: &'a mut StoreInner,
    init_err: Option<Error>,
    stack: Option<PooledFiberStack>,
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    win_os_fiber: Option<WinOsFiber>,
    /// Retained thread-affine Windows fiber conversion lease kept alive across pending polls so
    /// `Drop` can ALWAYS unwind a suspended CET guest fiber without a fallible re-conversion.
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    win_thread_fiber: Option<WinThreadFiberGuard>,
    run_state: Option<Box<FiberRunState>>,
    /// Traced reference arguments `(arg_word_idx, host_root_slot, generation)` kept rooted in
    /// `StoreInner::gc.host_roots` until the first poll consumes `run_state.args`, so calling
    /// `CallAsync::gc()` before the first poll relocates young references safely.
    rooted_args: Vec<(usize, u32, u32)>,
    /// Optional dynamic result buffer used by [`crate::Func::call_async`] (`Results = ()`).
    dynamic_results: Option<(&'a mut [crate::gc::Val], Vec<wtime_types::ValType>)>,
    started: bool,
    completed: bool,
    _marker: PhantomData<Results>,
    _not_send: PhantomData<*const ()>,
}

impl<Results> Unpin for CallAsync<'_, Results> {}

fn root_traced_call_args(
    store: &mut StoreInner,
    canon_type_id: u32,
    args: &[u64],
) -> Vec<(usize, u32, u32)> {
    let ft = crate::types::FuncType::from_canon(Arc::clone(&store.engine.inner), canon_type_id);
    let (wparams, _) = ft.wasm_params_results();
    let mut rooted = Vec::new();
    let mut wi = 0usize;
    for &vt in &wparams {
        match vt {
            wtime_types::ValType::V128 => {
                wi += 2;
            }
            wtime_types::ValType::Ref(rt) => {
                let (is_traced, is_extern) = match rt.heap {
                    wtime_types::HeapType::Extern | wtime_types::HeapType::NoExtern => (true, true),
                    wtime_types::HeapType::Func
                    | wtime_types::HeapType::NoFunc
                    | wtime_types::HeapType::Exn
                    | wtime_types::HeapType::NoExn
                    | wtime_types::HeapType::Cont
                    | wtime_types::HeapType::NoCont => (false, false),
                    wtime_types::HeapType::Defined(idx)
                    | wtime_types::HeapType::ExactDefined(idx) => {
                        let reg = store
                            .engine
                            .inner
                            .types
                            .read()
                            .unwrap_or_else(|e| e.into_inner());
                        let is_untraced = matches!(
                            reg.infos[idx.0 as usize].composite,
                            crate::types::CanonComposite::Func { .. }
                                | crate::types::CanonComposite::Cont { .. }
                        );
                        (!is_untraced, false)
                    }
                    _ => (true, false),
                };
                if is_traced
                    && let Some(&word) = args.get(wi)
                    && word != 0
                {
                    let (slot, gen_id) = store.gc.alloc_host_root(word, is_extern, false, true);
                    rooted.push((wi, slot, gen_id));
                }
                wi += 1;
            }
            _ => {
                wi += 1;
            }
        }
    }
    rooted
}

impl<'a, Results: crate::instance::WasmResults> CallAsync<'a, Results> {
    pub(crate) fn with_error(store: &'a mut StoreInner, err: Error) -> Self {
        Self {
            store,
            init_err: Some(err),
            stack: None,
            #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
            win_os_fiber: None,
            #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
            win_thread_fiber: None,
            run_state: None,
            rooted_args: Vec::new(),
            dynamic_results: None,
            started: false,
            completed: false,
            _marker: PhantomData,
            _not_send: PhantomData,
        }
    }

    pub(crate) fn new(
        store: &'a mut StoreInner,
        fr: StoreFuncRef,
        cached_tramp: Option<WtStoreExportTrampFn>,
        args: Vec<u64>,
        rets_words: usize,
        params_need_rooting: bool,
        pre_err: Option<Error>,
    ) -> Self {
        Self::new_inner(
            store,
            fr,
            cached_tramp,
            args,
            rets_words,
            params_need_rooting,
            pre_err,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_inner(
        store: &'a mut StoreInner,
        fr: StoreFuncRef,
        cached_tramp: Option<WtStoreExportTrampFn>,
        args: Vec<u64>,
        rets_words: usize,
        params_need_rooting: bool,
        pre_err: Option<Error>,
        dynamic_results: Option<(&'a mut [crate::gc::Val], Vec<wtime_types::ValType>)>,
    ) -> Self {
        if let Some(err) = pre_err {
            return Self::with_error(store, err);
        }

        // When Windows CET user-mode shadow stacks are active, run guest fibers on native Win32
        // OS fibers (`CreateFiberEx` / `SwitchToFiber`) which maintain hardware CET shadow stacks.
        #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
        if crate::os_windows::is_cet_shadow_stack_active() {
            let pool = if let Some(pool) = &store.engine.inner.pool {
                if let Err(err) =
                    EnginePool::try_acquire(&pool.active_stacks, pool.max_stacks, "stacks")
                {
                    return Self::with_error(store, err);
                }
                Some(Arc::clone(pool))
            } else {
                None
            };

            let page = host_page_size();
            let req = store.engine.config().async_stack_size;
            let reserve_size =
                req.max((64 * 1024).max(page * 4)).saturating_add(page - 1) & !(page - 1);
            let commit_size = (64 * 1024).min(reserve_size);

            let rooted_args = if params_need_rooting && !args.is_empty() {
                root_traced_call_args(store, fr.canon_type_id, &args)
            } else {
                Vec::new()
            };

            let store_ptr = store as *mut StoreInner;
            let mut run_state = Box::new(FiberRunState {
                ctrl: FiberControl {
                    host_sp: 0,
                    fiber_sp: 0,
                    store_ptr,
                    poll_cx: std::ptr::null_mut(),
                    aborting: false,
                    finished: false,
                    stack_lo: 0,
                    stack_hi: 0,
                    stack_floor: 0,
                    root_frame: std::ptr::null_mut(),
                    sync_host_callback_depth: 0,
                    host_pkru: 0,
                    win_os_fiber_mode: true,
                    win_host_fiber: std::ptr::null_mut(),
                    win_guest_fiber: std::ptr::null_mut(),
                    win_resume_fiber: std::ptr::null_mut(),
                },
                store_ptr,
                fr,
                cached_tramp,
                args,
                rets: vec![0u64; rets_words],
                outcome: None,
            });
            let state_ptr = run_state.as_mut() as *mut FiberRunState;
            let guest_fiber = unsafe {
                crate::os_windows::CreateFiberEx(
                    commit_size,
                    reserve_size,
                    crate::os_windows::FIBER_FLAG_FLOAT_SWITCH,
                    win_os_fiber_entry,
                    state_ptr.cast::<std::ffi::c_void>(),
                )
            };
            if guest_fiber.is_null() {
                if let Some(pool) = pool {
                    pool.active_stacks.fetch_sub(1, Ordering::AcqRel);
                }
                for (_, slot, gen_id) in rooted_args {
                    store.gc.free_host_root(slot, gen_id);
                }
                return Self::with_error(
                    store,
                    Error::msg("CreateFiberEx failed while creating Windows CET guest fiber"),
                );
            }
            run_state.ctrl.win_guest_fiber = guest_fiber;
            run_state.ctrl.win_resume_fiber = guest_fiber;
            return Self {
                store,
                init_err: None,
                stack: None,
                win_os_fiber: Some(WinOsFiber { guest_fiber, pool }),
                win_thread_fiber: None,
                run_state: Some(run_state),
                rooted_args,
                dynamic_results,
                started: false,
                completed: false,
                _marker: PhantomData,
                _not_send: PhantomData,
            };
        }

        let mut stack = match store.engine.acquire_fiber_stack() {
            Ok(s) => s,
            Err(err) => return Self::with_error(store, err),
        };

        let rooted_args = if params_need_rooting && !args.is_empty() {
            root_traced_call_args(store, fr.canon_type_id, &args)
        } else {
            Vec::new()
        };

        let stack_lo = stack.stack().usable_lo();
        let stack_hi = stack.stack().usable_hi();
        let stack_floor = stack
            .stack()
            .compute_stack_floor(store.engine.config().max_wasm_stack);
        let store_ptr = store as *mut StoreInner;
        let mut run_state = Box::new(FiberRunState {
            ctrl: FiberControl {
                host_sp: 0,
                fiber_sp: 0,
                store_ptr,
                poll_cx: std::ptr::null_mut(),
                aborting: false,
                finished: false,
                stack_lo,
                stack_hi,
                stack_floor,
                root_frame: std::ptr::null_mut(),
                sync_host_callback_depth: 0,
                host_pkru: 0,
                #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
                win_os_fiber_mode: false,
                #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
                win_host_fiber: std::ptr::null_mut(),
                #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
                win_guest_fiber: std::ptr::null_mut(),
                #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
                win_resume_fiber: std::ptr::null_mut(),
            },
            store_ptr,
            fr,
            cached_tramp,
            args,
            rets: vec![0u64; rets_words],
            outcome: None,
        });

        #[cfg(any(
            all(
                any(target_os = "linux", target_os = "macos"),
                any(target_arch = "x86_64", target_arch = "aarch64")
            ),
            all(target_os = "windows", target_arch = "x86_64")
        ))]
        {
            let state_ptr = run_state.as_mut() as *mut FiberRunState;
            let init_sp = unsafe { stack.stack_mut().init_context(fiber_call_entry, state_ptr) };
            run_state.ctrl.fiber_sp = init_sp;
        }

        Self {
            store,
            init_err: None,
            stack: Some(stack),
            #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
            win_os_fiber: None,
            #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
            win_thread_fiber: None,
            run_state: Some(run_state),
            rooted_args,
            dynamic_results,
            started: false,
            completed: false,
            _marker: PhantomData,
            _not_send: PhantomData,
        }
    }

    /// Triggers a full Store GC while this async call is pending or suspended between polls
    /// (relocating both pre-poll reference arguments and live WasmGC roots on the suspended fiber).
    pub fn gc(&mut self) -> Result<()> {
        unsafe { crate::gc::collect_store_gc(self.store, 0, 0, true).map_err(Error::from) }
    }
}

impl<'a> CallAsync<'a, ()> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_dynamic(
        store: &'a mut StoreInner,
        fr: StoreFuncRef,
        cached_tramp: Option<WtStoreExportTrampFn>,
        args: Vec<u64>,
        rets_words: usize,
        params_need_rooting: bool,
        pre_err: Option<Error>,
        results: &'a mut [crate::gc::Val],
        result_types: Vec<wtime_types::ValType>,
    ) -> Self {
        Self::new_inner(
            store,
            fr,
            cached_tramp,
            args,
            rets_words,
            params_need_rooting,
            pre_err,
            Some((results, result_types)),
        )
    }
}

impl<Results> CallAsync<'_, Results> {
    fn release_rooted_args(&mut self) {
        for (_, slot, gen_id) in self.rooted_args.drain(..) {
            self.store.gc.free_host_root(slot, gen_id);
        }
    }
}

impl<Results: crate::instance::WasmResults> Future for CallAsync<'_, Results> {
    type Output = Result<Results>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.as_mut().get_mut();
        if this.completed {
            return Poll::Ready(Err(Error::msg("CallAsync polled after completion")));
        }
        if let Some(err) = this.init_err.take() {
            this.completed = true;
            this.release_rooted_args();
            return Poll::Ready(Err(err));
        }

        #[cfg(not(any(
            all(
                any(target_os = "linux", target_os = "macos"),
                any(target_arch = "x86_64", target_arch = "aarch64")
            ),
            all(target_os = "windows", target_arch = "x86_64")
        )))]
        {
            let _ = cx;
            this.completed = true;
            this.release_rooted_args();
            this.stack.take();
            this.run_state.take();
            return Poll::Ready(Err(Error::msg(
                "guest fibers require Linux/macOS (x86-64/AArch64) or Windows (x86-64)",
            )));
        }

        #[cfg(any(
            all(
                any(target_os = "linux", target_os = "macos"),
                any(target_arch = "x86_64", target_arch = "aarch64")
            ),
            all(target_os = "windows", target_arch = "x86_64")
        ))]
        {
            if !this.started && !this.rooted_args.is_empty() {
                let mut refreshed = Vec::with_capacity(this.rooted_args.len());
                for &(wi, slot, gen_id) in &this.rooted_args {
                    match this.store.gc.read_host_root(slot, gen_id) {
                        Ok(word) => refreshed.push((wi, word)),
                        Err(err) => {
                            this.completed = true;
                            this.release_rooted_args();
                            this.stack.take();
                            #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
                            this.win_os_fiber.take();
                            this.run_state.take();
                            return Poll::Ready(Err(err));
                        }
                    }
                }
                if let Some(ref mut run_state) = this.run_state {
                    for (wi, word) in refreshed {
                        run_state.args[wi] = word;
                    }
                }
            }

            let Some(ref mut run_state) = this.run_state else {
                this.completed = true;
                this.release_rooted_args();
                return Poll::Ready(Err(Error::msg("CallAsync missing fiber state")));
            };

            #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
            if run_state.ctrl.win_os_fiber_mode {
                if this.win_thread_fiber.is_none() {
                    match WinThreadFiberGuard::ensure() {
                        Ok(g) => {
                            this.win_thread_fiber = Some(g);
                        }
                        Err(err) => {
                            this.completed = true;
                            this.release_rooted_args();
                            this.stack.take();
                            this.win_os_fiber.take();
                            this.run_state.take();
                            return Poll::Ready(Err(err));
                        }
                    }
                }
                run_state.ctrl.win_host_fiber = this
                    .win_thread_fiber
                    .as_ref()
                    .expect("retained Windows thread fiber lease")
                    .host_fiber;
            }

            this.started = true;
            run_state.ctrl.poll_cx = (cx as *mut Context<'_>).cast::<Context<'static>>();
            let _shared_mem_guards =
                crate::memory::SharedMemoryReadGuards::acquire(&this.store.shared_memories);
            let ctrl_ptr = std::ptr::addr_of_mut!(run_state.ctrl);
            let prev_fiber = ACTIVE_FIBER.with(|slot| slot.replace(ctrl_ptr));
            let prev_async_fiber = replace_active_async_fiber(ctrl_ptr);
            let _cont_boundary = crate::cont::ContBoundaryGuard::enter();
            let saved_host_pkru = if crate::mpk::any_pool_created() {
                let cur = unsafe { crate::mpk::read_pkru() };
                run_state.ctrl.host_pkru = cur;
                Some(cur)
            } else {
                None
            };
            #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
            if run_state.ctrl.win_os_fiber_mode {
                unsafe {
                    crate::os_windows::SwitchToFiber(run_state.ctrl.win_resume_fiber);
                }
            } else {
                unsafe {
                    wtime_fiber_switch(&mut run_state.ctrl.host_sp, run_state.ctrl.fiber_sp);
                }
            }
            #[cfg(all(
                any(target_os = "linux", target_os = "macos"),
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            unsafe {
                wtime_fiber_switch(&mut run_state.ctrl.host_sp, run_state.ctrl.fiber_sp);
            }
            if let Some(host_pkru) = saved_host_pkru {
                unsafe { crate::mpk::write_pkru(host_pkru) };
            }
            drop(_cont_boundary);
            drop(_shared_mem_guards);
            set_active_async_fiber(prev_async_fiber);
            ACTIVE_FIBER.with(|slot| slot.set(prev_fiber));
            run_state.ctrl.poll_cx = std::ptr::null_mut();

            let is_finished = run_state.ctrl.finished;
            // Arguments are consumed synchronously on entry into the fiber before any suspension
            // point, so pre-poll argument roots can be released immediately after the first switch.
            if !this.rooted_args.is_empty() {
                this.release_rooted_args();
            }

            if !is_finished {
                return Poll::Pending;
            }

            this.completed = true;
            // Release fiber stack / OS fiber BEFORE dropping the thread fiber lease or reading results.
            this.stack.take();
            #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
            {
                this.win_os_fiber.take();
                this.win_thread_fiber.take();
            }
            let mut finished_state = this.run_state.take().expect("run_state present");
            match finished_state
                .outcome
                .take()
                .expect("finished fiber stored outcome")
            {
                Ok(Ok(())) => {
                    if let Some((out_vals, wresults)) = this.dynamic_results.take() {
                        let mut cursor = 0usize;
                        for (slot, &vt) in out_vals.iter_mut().zip(&wresults) {
                            let n = if vt == wtime_types::ValType::V128 {
                                2
                            } else {
                                1
                            };
                            match crate::gc::Val::from_abi_words(
                                this.store,
                                vt,
                                &finished_state.rets[cursor..cursor + n],
                            ) {
                                Ok(v) => *slot = v,
                                Err(err) => return Poll::Ready(Err(err)),
                            }
                            cursor += n;
                        }
                        let mut rc = 0usize;
                        Poll::Ready(Results::read_flat(this.store, &[], &mut rc))
                    } else {
                        let mut rc = 0usize;
                        Poll::Ready(Results::read_flat(
                            this.store,
                            &finished_state.rets,
                            &mut rc,
                        ))
                    }
                }
                Ok(Err(err)) => Poll::Ready(Err(err)),
                Err(panic_payload) => std::panic::resume_unwind(panic_payload),
            }
        }
    }
}

impl<Results> Drop for CallAsync<'_, Results> {
    fn drop(&mut self) {
        #[cfg(any(
            all(
                any(target_os = "linux", target_os = "macos"),
                any(target_arch = "x86_64", target_arch = "aarch64")
            ),
            all(target_os = "windows", target_arch = "x86_64")
        ))]
        if self.started
            && !self.completed
            && let Some(ref mut run_state) = self.run_state
            && !run_state.ctrl.finished
        {
            // Cooperatively unwind the suspended guest fiber so all Rust `Drop`s,
            // `CallbackRootScopeGuard`s, and `GcStackChainNode`s clean up before returning stack.
            run_state.ctrl.aborting = true;
            let waker = noop_waker();
            let mut cx = Context::from_waker(&waker);
            let _shared_mem_guards =
                crate::memory::SharedMemoryReadGuards::acquire(&self.store.shared_memories);
            let ctrl_ptr = std::ptr::addr_of_mut!(run_state.ctrl);
            let prev_fiber = ACTIVE_FIBER.with(|slot| slot.replace(ctrl_ptr));
            let prev_async_fiber = replace_active_async_fiber(ctrl_ptr);
            let _cont_boundary = crate::cont::ContBoundaryGuard::enter();
            let saved_host_pkru = if crate::mpk::any_pool_created() {
                let cur = unsafe { crate::mpk::read_pkru() };
                run_state.ctrl.host_pkru = cur;
                Some(cur)
            } else {
                None
            };
            #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
            if run_state.ctrl.win_os_fiber_mode {
                if self.win_thread_fiber.is_none() {
                    self.win_thread_fiber = WinThreadFiberGuard::ensure().ok();
                }
                if let Some(ref g) = self.win_thread_fiber {
                    run_state.ctrl.win_host_fiber = g.host_fiber;
                }
            }
            let mut spins = 0usize;
            while !run_state.ctrl.finished && spins < 1024 {
                run_state.ctrl.poll_cx = (&mut cx as *mut Context<'_>).cast::<Context<'static>>();
                #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
                if run_state.ctrl.win_os_fiber_mode {
                    if self.win_thread_fiber.is_none() {
                        break;
                    }
                    unsafe {
                        crate::os_windows::SwitchToFiber(run_state.ctrl.win_resume_fiber);
                    }
                } else {
                    unsafe {
                        wtime_fiber_switch(&mut run_state.ctrl.host_sp, run_state.ctrl.fiber_sp);
                    }
                }
                #[cfg(all(
                    any(target_os = "linux", target_os = "macos"),
                    any(target_arch = "x86_64", target_arch = "aarch64")
                ))]
                unsafe {
                    wtime_fiber_switch(&mut run_state.ctrl.host_sp, run_state.ctrl.fiber_sp);
                }
                run_state.ctrl.poll_cx = std::ptr::null_mut();
                spins += 1;
            }
            if let Some(host_pkru) = saved_host_pkru {
                unsafe { crate::mpk::write_pkru(host_pkru) };
            }
            drop(_cont_boundary);
            drop(_shared_mem_guards);
            set_active_async_fiber(prev_async_fiber);
            ACTIVE_FIBER.with(|slot| slot.set(prev_fiber));
        }
        self.release_rooted_args();
        let unwound_cleanly = !self.started
            || self.completed
            || self.run_state.as_ref().is_none_or(|rs| rs.ctrl.finished);
        if unwound_cleanly {
            // Dropping `self.stack` / `self.win_os_fiber` frees/returns the fiber stack before `run_state`.
            self.stack.take();
            #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
            {
                self.win_os_fiber.take();
                self.win_thread_fiber.take();
            }
            self.run_state.take();
        } else {
            // Never free a fiber stack while `StoreState::gc_stack_chain` / `ActiveWasmFrame` may
            // still point into it.
            std::mem::forget(self.stack.take());
            #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
            {
                std::mem::forget(self.win_os_fiber.take());
                self.win_thread_fiber.take();
            }
            std::mem::forget(self.run_state.take());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_stack_floor_always_retains_guard_headroom_for_small_and_large_fibers() {
        for &(req_stack, max_wasm) in &[
            (64 * 1024, 256 * 1024),
            (128 * 1024, 256 * 1024),
            (128 * 1024, 32 << 20),
            (256 * 1024, 512 * 1024),
            (512 * 1024, 32 << 20),
            (1024 * 1024, 256 * 1024),
        ] {
            let stack = FiberStack::allocate(req_stack).expect("allocate fiber stack");
            let lo = stack.usable_lo();
            let hi = stack.usable_hi();
            let expected_headroom = (128 * 1024).min(stack.usable_bytes / 2);
            let floor = stack.compute_stack_floor(max_wasm) as usize;
            assert!(
                floor >= lo + expected_headroom,
                "floor {floor:#x} must stay >= lo+headroom ({:#x}) for req={req_stack} max={max_wasm}",
                lo + expected_headroom
            );
            assert!(
                floor <= hi,
                "floor {floor:#x} must stay <= hi ({hi:#x}) for req={req_stack} max={max_wasm}"
            );
        }
    }

    #[test]
    fn win_thread_fiber_lease_refcounts_overlapping_acquisitions_without_premature_revert() {
        let mut state = WinThreadFiberLeaseState::EMPTY;
        let mut convert_calls = 0usize;
        let mut revert_calls = 0usize;

        // First lease converts OS thread to fiber.
        let f1 = state
            .acquire::<()>(
                || false,
                || unreachable!(),
                || {
                    convert_calls += 1;
                    Ok(0x1000)
                },
            )
            .unwrap();
        assert_eq!(f1, 0x1000);
        assert_eq!(convert_calls, 1);

        // Second overlapping lease reuses the existing fiber without syscalls.
        let f2 = state
            .acquire::<()>(|| unreachable!(), || unreachable!(), || unreachable!())
            .unwrap();
        assert_eq!(f2, 0x1000);
        assert_eq!(convert_calls, 1);

        // Releasing first lease (FIFO or LIFO) MUST NOT revert the thread while second is live.
        state.release(|| revert_calls += 1);
        assert_eq!(revert_calls, 0);
        assert_eq!(state.active_leases, 1);

        // Releasing final lease reverts thread to non-fiber cleanly.
        state.release(|| revert_calls += 1);
        assert_eq!(revert_calls, 1);
        assert_eq!(state, WinThreadFiberLeaseState::EMPTY);

        // Pre-existing fiber thread: never converts and never reverts on final release.
        let f3 = state
            .acquire::<()>(|| true, || Ok(0x2000), || unreachable!())
            .unwrap();
        assert_eq!(f3, 0x2000);
        state.release(|| revert_calls += 1);
        assert_eq!(revert_calls, 1);
        assert_eq!(state, WinThreadFiberLeaseState::EMPTY);

        // Failed conversion leaves state clean.
        assert!(
            state
                .acquire::<&str>(|| false, || unreachable!(), || Err("oom"))
                .is_err()
        );
        assert_eq!(state, WinThreadFiberLeaseState::EMPTY);
    }

    #[test]
    fn cont_stack_size_defaults_and_pools_separately_from_async_stack() {
        use crate::{Config, Engine, InstanceAllocationStrategy, PoolingAllocationConfig};

        // Default: async = 64 MiB, cont = 2 MiB (32x leaner virtual stack reservation).
        let default_engine = Engine::new(&Config::new()).unwrap();
        assert_eq!(default_engine.get_async_stack_size(), 64 << 20);
        assert_eq!(default_engine.get_cont_stack_size(), 2 << 20);

        // Explicit small async_stack_size caps unset cont_stack_size cleanly.
        let mut small_async = Config::new();
        small_async.async_stack_size(256 * 1024);
        let small_engine = Engine::new(&small_async).unwrap();
        assert_eq!(small_engine.get_async_stack_size(), 256 * 1024);
        assert_eq!(small_engine.get_cont_stack_size(), 256 * 1024);

        // Separate async (1 MiB) and cont (64 KiB) stacks never cross-contaminate warm pools.
        let mut pool_cfg = PoolingAllocationConfig::new();
        pool_cfg
            .total_stacks(8)
            .max_unused_warm_slots(4)
            .async_stack_keep_resident(64 * 1024);
        let mut cfg = Config::new();
        cfg.allocation_strategy(InstanceAllocationStrategy::Pooling(pool_cfg))
            .async_stack_size(1 << 20)
            .cont_stack_size(64 * 1024);
        let engine = Engine::new(&cfg).unwrap();
        assert_eq!(engine.get_async_stack_size(), 1 << 20);
        assert_eq!(engine.get_cont_stack_size(), 64 * 1024);

        let async_stack = engine.acquire_fiber_stack().unwrap();
        let async_lo = async_stack.stack().usable_lo();
        assert_eq!(async_stack.stack().usable_bytes, 1 << 20);
        drop(async_stack);
        assert_eq!(
            engine
                .pooling_allocator_metrics()
                .unwrap()
                .warm_stack_slots(),
            1
        );

        // Acquiring a cont stack MUST allocate a compact 64 KiB stack rather than reusing the
        // 1 MiB async stack sitting in `free_stacks`.
        let cont_stack = engine.acquire_cont_fiber_stack().unwrap();
        let cont_lo = cont_stack.stack().usable_lo();
        assert_eq!(cont_stack.stack().usable_bytes, 64 * 1024);
        assert_ne!(cont_lo, async_lo);
        assert_eq!(
            engine
                .pooling_allocator_metrics()
                .unwrap()
                .warm_stack_slots(),
            1
        );
        drop(cont_stack);
        assert_eq!(
            engine
                .pooling_allocator_metrics()
                .unwrap()
                .warm_stack_slots(),
            2
        );

        // Re-acquiring each kind reuses its exact warm stack.
        let cont_reused = engine.acquire_cont_fiber_stack().unwrap();
        assert_eq!(cont_reused.stack().usable_lo(), cont_lo);
        assert_eq!(cont_reused.stack().usable_bytes, 64 * 1024);
        let async_reused = engine.acquire_fiber_stack().unwrap();
        assert_eq!(async_reused.stack().usable_lo(), async_lo);
        assert_eq!(async_reused.stack().usable_bytes, 1 << 20);
        assert_eq!(
            engine
                .pooling_allocator_metrics()
                .unwrap()
                .warm_stack_slots(),
            0
        );
        drop(cont_reused);
        drop(async_reused);
        assert_eq!(engine.pooling_allocator_metrics().unwrap().stacks(), 0);
        assert_eq!(
            engine
                .pooling_allocator_metrics()
                .unwrap()
                .warm_stack_slots(),
            2
        );
    }

    #[test]
    fn pooled_fiber_stack_drop_skips_scrub_for_overflow_evictions() {
        use crate::{Config, Engine, InstanceAllocationStrategy, PoolingAllocationConfig};

        let mut pool_cfg = PoolingAllocationConfig::new();
        pool_cfg
            .total_stacks(32)
            .max_unused_warm_slots(4)
            .async_stack_keep_resident(64 * 1024);
        let mut cfg = Config::new();
        cfg.allocation_strategy(InstanceAllocationStrategy::Pooling(pool_cfg))
            .cont_stack_size(64 * 1024);
        let engine = Engine::new(&cfg).unwrap();

        TEST_SCRUB_CALLS.with(|c| c.set(0));
        let mut leased = Vec::new();
        for _ in 0..16 {
            leased.push(engine.acquire_cont_fiber_stack().unwrap());
        }
        assert_eq!(engine.pooling_allocator_metrics().unwrap().stacks(), 16);
        drop(leased);

        // Only the 4 stacks retained in the warm pool may be scrubbed; the 12 overflow stacks
        // must skip `scrub_for_reuse` and `munmap` directly.
        assert_eq!(TEST_SCRUB_CALLS.with(Cell::get), 4);
        assert_eq!(engine.pooling_allocator_metrics().unwrap().stacks(), 0);
        assert_eq!(
            engine
                .pooling_allocator_metrics()
                .unwrap()
                .warm_stack_slots(),
            4
        );

        // Drain all 4 warm stacks + 2 cold stacks, drop all 6 -> exactly 4 more scrubs.
        TEST_SCRUB_CALLS.with(|c| c.set(0));
        let mut second = Vec::new();
        for _ in 0..6 {
            second.push(engine.acquire_cont_fiber_stack().unwrap());
        }
        assert_eq!(
            engine
                .pooling_allocator_metrics()
                .unwrap()
                .warm_stack_slots(),
            0
        );
        drop(second);
        assert_eq!(TEST_SCRUB_CALLS.with(Cell::get), 4);
        assert_eq!(
            engine
                .pooling_allocator_metrics()
                .unwrap()
                .warm_stack_slots(),
            4
        );

        // `max_unused_warm_slots(0)` must never scrub any dropped stack.
        let mut zero_pool = PoolingAllocationConfig::new();
        zero_pool
            .total_stacks(8)
            .max_unused_warm_slots(0)
            .async_stack_keep_resident(64 * 1024);
        let mut zero_cfg = Config::new();
        zero_cfg
            .allocation_strategy(InstanceAllocationStrategy::Pooling(zero_pool))
            .cont_stack_size(64 * 1024);
        let zero_engine = Engine::new(&zero_cfg).unwrap();
        TEST_SCRUB_CALLS.with(|c| c.set(0));
        let mut zero_leased = Vec::new();
        for _ in 0..4 {
            zero_leased.push(zero_engine.acquire_cont_fiber_stack().unwrap());
        }
        drop(zero_leased);
        assert_eq!(TEST_SCRUB_CALLS.with(Cell::get), 0);
        assert_eq!(
            zero_engine
                .pooling_allocator_metrics()
                .unwrap()
                .warm_stack_slots(),
            0
        );
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "linux", target_os = "macos", target_os = "windows")
    ))]
    #[test]
    fn fiber_switch_preserves_modified_mxcsr_control_bits() {
        struct MxcsrTestState {
            host_sp: usize,
            fiber_sp: usize,
            observed_in_fiber: u32,
        }

        #[inline(never)]
        unsafe fn read_mxcsr() -> u32 {
            let mut val: u32 = 0;
            unsafe {
                std::arch::asm!(
                    "stmxcsr [{ptr}]",
                    ptr = in(reg) &mut val,
                    options(nostack, preserves_flags),
                );
            }
            val
        }

        #[inline(never)]
        unsafe fn write_mxcsr(val: u32) {
            unsafe {
                std::arch::asm!(
                    "ldmxcsr [{ptr}]",
                    ptr = in(reg) &val,
                    options(nostack, preserves_flags),
                );
            }
        }

        extern "C" fn fiber_entry(state_ptr: *mut MxcsrTestState) -> ! {
            let state = unsafe { &mut *state_ptr };
            state.observed_in_fiber = unsafe { read_mxcsr() };
            // Change rounding mode inside fiber to round-up (bits 13..14 = 0b10 -> 0x5f80)
            // before switching back to host; host MUST see its own saved MXCSR restored.
            unsafe {
                write_mxcsr(0x5f80);
                wtime_fiber_switch(&mut state.fiber_sp, state.host_sp);
            }
            unreachable!("resumed completed mxcsr test fiber")
        }

        let mut stack = FiberStack::allocate(64 * 1024).unwrap();
        let mut state = MxcsrTestState {
            host_sp: 0,
            fiber_sp: 0,
            observed_in_fiber: 0,
        };
        state.fiber_sp = unsafe { stack.init_context(fiber_entry, &mut state) };

        let saved_orig = unsafe { read_mxcsr() };
        // Set host rounding mode to round-toward-zero (bits 13..14 = 0b11 -> 0x7f80).
        let host_custom: u32 = (saved_orig & !0x6000) | 0x6000;
        unsafe { write_mxcsr(host_custom) };
        unsafe { wtime_fiber_switch(&mut state.host_sp, state.fiber_sp) };
        let after_host = unsafe { read_mxcsr() };
        unsafe { write_mxcsr(saved_orig) };

        assert_eq!(
            state.observed_in_fiber & 0xffffffc0,
            0x1f80,
            "fresh fiber must start with default MXCSR control bits"
        );
        assert_eq!(
            after_host & 0xffffffc0,
            host_custom & 0xffffffc0,
            "host MXCSR control bits must be restored after switching back from fiber"
        );
    }

    #[test]
    fn stack_slab_pool_reuses_slabs_and_zeroes_cold_slots_between_waves() {
        let mut pool_cfg = crate::config::PoolingAllocationConfig::new();
        pool_cfg
            .total_stacks(300)
            .max_unused_warm_slots(4)
            .async_stack_keep_resident(0);
        let mut cfg = crate::config::Config::new();
        cfg.allocation_strategy(crate::config::InstanceAllocationStrategy::Pooling(pool_cfg))
            .cont_stack_size(64 * 1024);
        let engine = crate::config::Engine::new(&cfg).unwrap();

        // Wave 1: allocate 280 stacks (spans 2 slabs: 256 + 44) and write a sentinel byte pattern.
        let mut wave1 = Vec::with_capacity(280);
        for _ in 0..280 {
            let mut s = engine.acquire_cont_fiber_stack().unwrap();
            unsafe {
                let top = (s.stack_mut().usable_hi() - 64) as *mut u8;
                std::ptr::write_bytes(top, 0xA5, 64);
            }
            wave1.push(s);
        }
        let slab_count_wave1 = engine.inner.pool.as_ref().unwrap().cont_slabs.slab_count();
        assert_eq!(
            slab_count_wave1, 2,
            "280 slots should occupy exactly 2 slabs"
        );
        drop(wave1);

        let metrics = engine.pooling_allocator_metrics().unwrap();
        assert_eq!(metrics.stacks(), 0);
        assert_eq!(metrics.warm_stack_slots(), 4);

        // Wave 2: re-acquire 280 stacks; must reuse existing 2 slabs AND deliver strictly zeroed
        // memory (no stale 0xA5 bytes from Wave 1 across either warm or cold slab resets).
        let mut wave2 = Vec::with_capacity(280);
        for _ in 0..280 {
            let s = engine.acquire_cont_fiber_stack().unwrap();
            let slice = unsafe {
                std::slice::from_raw_parts((s.stack().usable_hi() - 64) as *const u8, 64)
            };
            assert!(
                slice.iter().all(|&b| b == 0),
                "reused slab fiber stack must be strictly zeroed for cross-Store isolation"
            );
            wave2.push(s);
        }
        assert_eq!(
            engine.inner.pool.as_ref().unwrap().cont_slabs.slab_count(),
            slab_count_wave1,
            "Wave 2 must reuse existing slabs without reserving additional slabs"
        );
        drop(wave2);
        assert_eq!(engine.pooling_allocator_metrics().unwrap().stacks(), 0);
    }
}
