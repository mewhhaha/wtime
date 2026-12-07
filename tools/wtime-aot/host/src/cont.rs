//! Fiber-backed WebAssembly `stack-switching` host runtime (`StoreContOpFn`).
//!
//! Implements all seven continuation operations (`cont.new`, `cont.bind`, `resume`, `resume_throw`,
//! `resume_throw_ref`, `suspend`, `switch`) on guarded, pooled guest fibers (`PooledFiberStack` /
//! Windows CET `WinOsFiber`), preserving exact WasmGC root relocation across active and suspended
//! fiber stacks, multi-level `resume` bubbling, `ActiveWasmFrame` signal recovery, `OFF_STACK_FLOOR`
//! bounds, and cooperative cleanup of abandoned continuations on `Store::drop`.

use std::cell::Cell;
use std::collections::HashMap;
use std::mem::MaybeUninit;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU8, AtomicUsize};
use std::sync::{Arc, Mutex};

use wtime_aot::x64::store_rt::{TY_F32, TY_F64, TY_I32, TY_I64, TY_V128};
use wtime_aot::x64::{
    INTERNAL_EXN_SIGNAL, OFF_STACK_FLOOR, OFF_STORE_INSTANCE_ID, STORE_CONT_OP_BIND,
    STORE_CONT_OP_NEW, STORE_CONT_OP_RESUME, STORE_CONT_OP_RESUME_THROW,
    STORE_CONT_OP_RESUME_THROW_REF, STORE_CONT_OP_SUSPEND, STORE_CONT_OP_SWITCH, TRAP_ALLOC_FAILED,
    TRAP_UNREACHABLE,
};
use wtime_types::{HeapType as WHeapType, ValType as WValType};

use crate::abi::{
    GcStackChainNode, StoreFuncRef, StoreState, TRAP_HOST_PANIC, TRAP_HOST_STORED_ERROR,
    TRAP_INTERRUPT_CODE, WtStoreExportTrampFn,
};
use crate::error::{Error, Result, Trap, WasmBacktrace};
#[cfg(any(
    all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "windows", target_arch = "x86_64")
))]
use crate::fiber::wtime_fiber_switch;
use crate::fiber::{
    FiberControl, PooledFiberStack, is_active_async_fiber_for, replace_active_async_fiber,
    replace_active_fiber, set_active_async_fiber, set_active_fiber,
};
#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
use crate::fiber::{WinOsFiber, WinThreadFiberGuard, compute_fiber_stack_floor};
#[cfg(unix)]
use crate::signal::sigsetjmp;
use crate::signal::{
    ActiveWasmFrame, ensure_thread_altstack, pop_active_frame, push_active_frame,
    resume_active_frame_chain, suspend_active_frame_to, update_active_frames_code_ranges,
};
#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
use crate::signal::{check_windows_cet_trap_compat, win_try_call};
use crate::store::{StoreInner, ThrownExnSignal, store_exn_alloc_impl};
use crate::types::{CanonComposite, CanonTypeInfo, FuncType};

/// Internal non-catchable trap code returned to a suspended continuation fiber during cooperative
/// unwind (`Store::drop` or failed `switch` cleanup). Distinct from `INTERNAL_EXN_SIGNAL` so no
/// Wasm `try_table` can intercept it.
const TRAP_CONT_ABORT: u32 = 0x7fff_0005;

// =========================================================================
// Thread-Local Active Continuation Fiber & Prompt Chain
// =========================================================================

thread_local! {
    static ACTIVE_CONT_FIBER: Cell<*mut ContFiber> = const { Cell::new(std::ptr::null_mut()) };
}

#[inline]
pub(crate) fn current_cont_fiber() -> Option<*mut ContFiber> {
    let ptr = ACTIVE_CONT_FIBER.with(Cell::get);
    if ptr.is_null() { None } else { Some(ptr) }
}

#[inline]
fn current_cont_fiber_for_store(store_ptr: *mut StoreInner) -> Option<*mut ContFiber> {
    let ptr = current_cont_fiber()?;
    if unsafe { (*ptr).store_ptr } == store_ptr {
        Some(ptr)
    } else {
        None
    }
}

#[inline]
pub(crate) fn replace_active_cont_fiber(ptr: *mut ContFiber) -> *mut ContFiber {
    ACTIVE_CONT_FIBER.with(|slot| slot.replace(ptr))
}

#[inline]
pub(crate) fn set_active_cont_fiber(ptr: *mut ContFiber) {
    ACTIVE_CONT_FIBER.with(|slot| slot.set(ptr));
}

/// RAII delimiter blocking Wasm `suspend`/`switch` from bubbling across a Rust host callback
/// boundary onto an enclosing continuation fiber.
///
/// Saves and clears thread-local `ACTIVE_CONT_FIBER` on entry and restores it on drop, so:
/// - Re-entering Wasm inside a host callback cannot capture or detach the outer continuation;
/// - A fresh nested `resume` started inside the callback still works within its own delimited
///   prompt chain without seeing the outer prompt chain.
pub(crate) struct ContBoundaryGuard(*mut ContFiber);

impl ContBoundaryGuard {
    #[inline]
    pub(crate) fn enter() -> Self {
        Self(replace_active_cont_fiber(std::ptr::null_mut()))
    }
}

impl Drop for ContBoundaryGuard {
    #[inline]
    fn drop(&mut self) {
        set_active_cont_fiber(self.0);
    }
}

/// Inline stack capacity for ABI word transfers (`resume`, `suspend`, `switch`, return buffers).
/// Covers up to 16 `u64` words (e.g., 16 scalars/refs or 8 `v128`s) with zero heap allocation,
/// spilling transparently to `Vec` for larger signatures.
const INLINE_WORDS: usize = 16;

/// Small inline-first buffer used for fiber entry args/returns that avoids heap allocation on the
/// common path and spills transparently to `Vec<T>` when capacity exceeds `N`.
#[cfg(any(
    test,
    all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "windows", target_arch = "x86_64")
))]
pub(crate) enum InlineBuf<T: Copy + Default, const N: usize> {
    Inline { buf: [T; N], len: usize },
    Heap(Vec<T>),
}

#[cfg(any(
    test,
    all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "windows", target_arch = "x86_64")
))]
impl<T: Copy + Default, const N: usize> InlineBuf<T, N> {
    #[cfg(test)]
    #[inline]
    pub(crate) fn new() -> Self {
        Self::Inline {
            buf: [T::default(); N],
            len: 0,
        }
    }

    #[inline]
    pub(crate) fn zeroed(len: usize) -> Self {
        if len <= N {
            Self::Inline {
                buf: [T::default(); N],
                len,
            }
        } else {
            Self::Heap(vec![T::default(); len])
        }
    }

    #[inline]
    pub(crate) fn from_slice(slice: &[T]) -> Self {
        if slice.len() <= N {
            let mut buf = [T::default(); N];
            buf[..slice.len()].copy_from_slice(slice);
            Self::Inline {
                buf,
                len: slice.len(),
            }
        } else {
            Self::Heap(slice.to_vec())
        }
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn from_two_slices(a: &[T], b: &[T]) -> Self {
        let total = a.len().saturating_add(b.len());
        if total <= N {
            let mut buf = [T::default(); N];
            buf[..a.len()].copy_from_slice(a);
            buf[a.len()..total].copy_from_slice(b);
            Self::Inline { buf, len: total }
        } else {
            let mut v = Vec::with_capacity(total);
            v.extend_from_slice(a);
            v.extend_from_slice(b);
            Self::Heap(v)
        }
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn push(&mut self, val: T) {
        match self {
            Self::Inline { buf, len } => {
                if *len < N {
                    buf[*len] = val;
                    *len += 1;
                } else {
                    let mut v = Vec::with_capacity(N.saturating_mul(2).max(1));
                    v.extend_from_slice(&buf[..*len]);
                    v.push(val);
                    *self = Self::Heap(v);
                }
            }
            Self::Heap(v) => v.push(val),
        }
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn extend_from_slice(&mut self, slice: &[T]) {
        if slice.is_empty() {
            return;
        }
        match self {
            Self::Inline { buf, len } => {
                let new_len = len.saturating_add(slice.len());
                if new_len <= N {
                    buf[*len..new_len].copy_from_slice(slice);
                    *len = new_len;
                } else {
                    let mut v = Vec::with_capacity(new_len);
                    v.extend_from_slice(&buf[..*len]);
                    v.extend_from_slice(slice);
                    *self = Self::Heap(v);
                }
            }
            Self::Heap(v) => v.extend_from_slice(slice),
        }
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[T] {
        match self {
            Self::Inline { buf, len } => &buf[..*len],
            Self::Heap(v) => v.as_slice(),
        }
    }

    #[inline]
    pub(crate) fn as_mut_slice(&mut self) -> &mut [T] {
        match self {
            Self::Inline { buf, len } => &mut buf[..*len],
            Self::Heap(v) => v.as_mut_slice(),
        }
    }
}

#[cfg(any(
    test,
    all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "windows", target_arch = "x86_64")
))]
impl<T: Copy + Default, const N: usize> Deref for InlineBuf<T, N> {
    type Target = [T];

    #[inline]
    fn deref(&self) -> &[T] {
        self.as_slice()
    }
}

#[cfg(any(
    test,
    all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "windows", target_arch = "x86_64")
))]
impl<T: Copy + Default, const N: usize> DerefMut for InlineBuf<T, N> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [T] {
        self.as_mut_slice()
    }
}

#[cfg(any(
    test,
    all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "windows", target_arch = "x86_64")
))]
type WordBuf = InlineBuf<u64, INLINE_WORDS>;

/// Zero-copy prompt descriptor pointing directly at the caller's `[global_tag_id, is_switch]`
/// pairs in `payload[3..3 + 2 * handlers_len]` (immutable while the `resume` loop is active).
struct ActivePrompt {
    parent: *const ActivePrompt,
    handlers_ptr: *const u64,
    handlers_len: usize,
    /// When `true`, catches any unhandled Wasm `suspend` tag (used by host-driven
    /// `call_resumable`). `switch` is never caught by `catch_all_suspend`.
    catch_all_suspend: bool,
}

impl ActivePrompt {
    #[inline]
    fn find_suspend_handler(&self, global_tag_id: u32) -> Option<usize> {
        if self.catch_all_suspend {
            return Some(0);
        }
        let len = self.handlers_len;
        if len == 0 {
            return None;
        }
        let ptr = self.handlers_ptr;
        for i in 0..len {
            let tag = unsafe { *ptr.add(i * 2) } as u32;
            if tag == global_tag_id && unsafe { *ptr.add(i * 2 + 1) } == 0 {
                return Some(i);
            }
        }
        None
    }

    #[inline]
    fn has_switch_handler(&self, global_tag_id: u32) -> bool {
        let len = self.handlers_len;
        if len == 0 {
            return false;
        }
        let ptr = self.handlers_ptr;
        for i in 0..len {
            let tag = unsafe { *ptr.add(i * 2) } as u32;
            if tag == global_tag_id && unsafe { *ptr.add(i * 2 + 1) } != 0 {
                return true;
            }
        }
        false
    }
}

fn any_prompt_handles_suspend(mut cur: *const ActivePrompt, global_tag_id: u32) -> bool {
    while !cur.is_null() {
        let p = unsafe { &*cur };
        if p.find_suspend_handler(global_tag_id).is_some() {
            return true;
        }
        cur = p.parent;
    }
    false
}

fn any_prompt_handles_switch(mut cur: *const ActivePrompt, global_tag_id: u32) -> bool {
    while !cur.is_null() {
        let p = unsafe { &*cur };
        if p.has_switch_handler(global_tag_id) {
            return true;
        }
        cur = p.parent;
    }
    false
}

// =========================================================================
// Continuation Messages, Fiber State & Arena
// =========================================================================

#[derive(Clone, Copy)]
enum ResumeTag {
    None,
    Values,
    Throw(u64),
    Abort,
}

enum FiberExitTag {
    None,
    Returned,
    Exception(u64),
    Trap {
        code: u32,
        backtrace: Option<WasmBacktrace>,
    },
    Suspend {
        global_tag_id: u32,
    },
    Switch {
        global_tag_id: u32,
        target_handle: u64,
        out_cont_cid: u32,
    },
}

pub(crate) struct ContFiber {
    ctrl: FiberControl,
    #[allow(dead_code)]
    stack: Option<PooledFiberStack>,
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    #[allow(dead_code)]
    win_os_fiber: Option<WinOsFiber>,
    store_ptr: *mut StoreInner,
    func_ref: StoreFuncRef,
    rets_words: usize,
    /// In-place ABI word transfer slot avoiding per-switch zero-init and large struct moves.
    /// Words are stored in `xfer_inline[..xfer_len]` when `xfer_len <= INLINE_WORDS`, else `xfer_heap`.
    xfer_inline: [u64; INLINE_WORDS],
    xfer_heap: Vec<u64>,
    xfer_len: usize,
    resume_tag: ResumeTag,
    exit_tag: FiberExitTag,
    synced_code_ranges_ptr: usize,
    synced_code_ranges_len: usize,
    parent_prompt: *const ActivePrompt,
    entry_chain_head: u64,
    is_suspended: bool,
    paused_ret_rsp: u64,
    saved_walk_stop_rsp: u64,
    detached_chain_head: u64,
    detached_chain_tail: u64,
    saved_ret_spill_ptr: *mut u8,
    saved_arg_spill_ptr: *const u8,
    saved_entry_instance: Option<usize>,
    bubbled_child: *mut ContFiber,
}

impl ContFiber {
    #[inline]
    fn write_xfer_slice(&mut self, src: &[u64]) {
        let len = src.len();
        self.xfer_len = len;
        if len <= INLINE_WORDS {
            if len > 0 {
                self.xfer_inline[..len].copy_from_slice(src);
            }
        } else {
            self.xfer_heap.clear();
            self.xfer_heap.extend_from_slice(src);
        }
    }

    #[inline]
    fn write_xfer_two_slices(&mut self, a: &[u64], b: &[u64]) {
        let total = a.len().saturating_add(b.len());
        self.xfer_len = total;
        if total <= INLINE_WORDS {
            if !a.is_empty() {
                self.xfer_inline[..a.len()].copy_from_slice(a);
            }
            if !b.is_empty() {
                self.xfer_inline[a.len()..total].copy_from_slice(b);
            }
        } else {
            self.xfer_heap.clear();
            self.xfer_heap.reserve(total);
            self.xfer_heap.extend_from_slice(a);
            self.xfer_heap.extend_from_slice(b);
        }
    }

    #[inline]
    fn push_xfer(&mut self, val: u64) {
        let len = self.xfer_len;
        if len < INLINE_WORDS {
            self.xfer_inline[len] = val;
            self.xfer_len = len + 1;
        } else if len == INLINE_WORDS {
            self.xfer_heap.clear();
            self.xfer_heap.reserve(INLINE_WORDS + 1);
            self.xfer_heap.extend_from_slice(&self.xfer_inline);
            self.xfer_heap.push(val);
            self.xfer_len = len + 1;
        } else {
            self.xfer_heap.push(val);
            self.xfer_len = len + 1;
        }
    }

    #[inline]
    fn xfer_slice(&self) -> &[u64] {
        if self.xfer_len <= INLINE_WORDS {
            &self.xfer_inline[..self.xfer_len]
        } else {
            &self.xfer_heap[..self.xfer_len]
        }
    }
}

// SAFETY: Owned exclusively by `StoreInner` under `&mut Store` (and `StoreInner` is heap-pinned
// inside `Box<StoreInner>`).
unsafe impl Send for ContFiber {}

pub(crate) enum ContBody {
    Start {
        func_ref: StoreFuncRef,
        rets_words: usize,
    },
    Suspended(Box<ContFiber>),
}

pub(crate) struct ContSlot {
    pub(crate) cont_cid: u32,
    pub(crate) bound_words: Vec<u64>,
    pub(crate) bound_traced_indices: Vec<usize>,
    pub(crate) bound_cont_indices: Vec<usize>,
    pub(crate) bound_func_indices: Vec<usize>,
    pub(crate) bound_exn_indices: Vec<usize>,
    pub(crate) body: ContBody,
}

/// Root yielded by [`ContArena::visit_roots`] for GC root tracing.
pub(crate) enum ContRoot {
    Slot(*mut u64),
    StackSegment { paused_ret_rsp: u64, stop_rsp: u64 },
}

pub(crate) struct ContSlotEntry {
    pub(crate) generation: u32,
    pub(crate) last_cont_cid: u32,
    pub(crate) slot: Option<ContSlot>,
}

/// RAII guard pinning a `ContArena` handle from host Rust code (e.g. [`HostSuspension`]) so
/// `Store::gc()` never reclaims it while alive, and enqueuing unpin on drop without `&mut Store`.
pub(crate) struct HostContPinGuard {
    handle: u64,
    dropped_queue: Arc<Mutex<Vec<u64>>>,
    disarmed: bool,
}

impl HostContPinGuard {
    #[inline]
    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for HostContPinGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            self.dropped_queue
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(self.handle);
        }
    }
}

/// Per-`Store` generational arena holding all live one-shot Wasm continuations.
pub(crate) struct ContArena {
    slots: Vec<ContSlotEntry>,
    free_indices: Vec<usize>,
    live_count: usize,
    live_suspended_fibers: usize,
    /// Host-pinned continuation handles (refcounted) protecting live [`HostSuspension`]s from GC.
    host_pinned_conts: HashMap<u64, u32>,
    /// Handles whose [`HostContPinGuard`] dropped without `&mut Store`; drained on GC/snapshot.
    dropped_host_cont_pins: Arc<Mutex<Vec<u64>>>,
    /// 1-entry inline cache: `(tag_fcid, resume_func_cid) -> suspended_cont_cid`.
    last_suspend_cid: (u32, u32, u32),
    /// Per-Store overflow cache: `(tag_fcid, resume_func_cid) -> suspended_cont_cid`.
    suspend_cid_cache: HashMap<(u32, u32), u32>,
    /// 1-entry inline cache: `(inst_id, local_cont_ty) -> (func_cid, arg_words, ret_words)`.
    last_resume_sig: (usize, u32, u32, usize, usize),
    /// 1-entry inline cache: `global_tag_id -> (tag_fcid, param_words, result_words)`.
    last_suspend_tag: (u32, u32, usize, usize),
}

impl Default for ContArena {
    fn default() -> Self {
        Self::new()
    }
}

enum TakeResumeSlot {
    Suspended(Box<ContFiber>, Vec<u64>),
    Start {
        func_ref: StoreFuncRef,
        rets_words: usize,
    },
    Consumed,
}

impl ContArena {
    pub(crate) fn new() -> Self {
        Self {
            slots: Vec::new(),
            free_indices: Vec::new(),
            live_count: 0,
            live_suspended_fibers: 0,
            host_pinned_conts: HashMap::new(),
            dropped_host_cont_pins: Arc::new(Mutex::new(Vec::new())),
            last_suspend_cid: (u32::MAX, u32::MAX, u32::MAX),
            suspend_cid_cache: HashMap::new(),
            last_resume_sig: (usize::MAX, u32::MAX, u32::MAX, 0, 0),
            last_suspend_tag: (u32::MAX, u32::MAX, 0, 0),
        }
    }

    pub(crate) fn pin_host_cont(&mut self, handle: u64) -> HostContPinGuard {
        let count = self.host_pinned_conts.entry(handle).or_insert(0);
        *count = count.saturating_add(1);
        HostContPinGuard {
            handle,
            dropped_queue: Arc::clone(&self.dropped_host_cont_pins),
            disarmed: false,
        }
    }

    pub(crate) fn unpin_host_cont_now(&mut self, handle: u64) {
        if let std::collections::hash_map::Entry::Occupied(mut e) =
            self.host_pinned_conts.entry(handle)
        {
            if *e.get() <= 1 {
                e.remove();
            } else {
                *e.get_mut() -= 1;
            }
        }
    }

    pub(crate) fn has_dropped_host_pins(&self) -> bool {
        !self
            .dropped_host_cont_pins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    pub(crate) fn drain_dropped_host_pins(&mut self) {
        let dropped: Vec<u64> = {
            let mut q = self
                .dropped_host_cont_pins
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *q)
        };
        for h in dropped {
            self.unpin_host_cont_now(h);
        }
    }

    pub(crate) fn pinned_host_handles(&self) -> Vec<u64> {
        self.host_pinned_conts.keys().copied().collect()
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.live_count == 0
    }

    #[inline]
    pub(crate) fn has_live_continuations(&self) -> bool {
        self.live_count > 0
    }

    #[inline]
    pub(crate) fn has_suspended_fibers(&self) -> bool {
        self.live_suspended_fibers > 0
    }

    #[inline]
    pub(crate) fn slots(&self) -> &[ContSlotEntry] {
        &self.slots
    }

    #[inline]
    pub(crate) fn free_indices(&self) -> &[usize] {
        &self.free_indices
    }

    /// Replaces the arena contents with validated unstarted continuations restored from a
    /// `StoreSnapshot`. Caller must verify `self.has_suspended_fibers() == false`.
    pub(crate) fn replace_from_snapshot(
        &mut self,
        slots: Vec<ContSlotEntry>,
        free_indices: Vec<usize>,
    ) {
        debug_assert!(!self.has_suspended_fibers());
        let live_count = slots.iter().filter(|e| e.slot.is_some()).count();
        debug_assert!(
            slots
                .iter()
                .filter_map(|e| e.slot.as_ref())
                .all(|s| matches!(s.body, ContBody::Start { .. }))
        );
        self.slots = slots;
        self.free_indices = free_indices;
        self.live_count = live_count;
        self.live_suspended_fibers = 0;
        self.host_pinned_conts.clear();
        self.dropped_host_cont_pins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.last_suspend_cid = (u32::MAX, u32::MAX, u32::MAX);
        self.suspend_cid_cache.clear();
        self.last_resume_sig = (usize::MAX, u32::MAX, u32::MAX, 0, 0);
        self.last_suspend_tag = (u32::MAX, u32::MAX, 0, 0);
    }

    /// Returns the canonical continuation type ID for `handle` when the slot's generation still
    /// matches (including after the continuation has been consumed, before the slot is reused).
    #[inline]
    pub(crate) fn cont_type_of_including_consumed(&self, handle: u64) -> Option<u32> {
        let (idx, gen_id) = Self::decode_handle(handle)?;
        let entry = self.slots.get(idx)?;
        if entry.generation != gen_id {
            return None;
        }
        Some(
            entry
                .slot
                .as_ref()
                .map_or(entry.last_cont_cid, |s| s.cont_cid),
        )
    }

    /// Returns `true` if `handle` names either a live continuation or a previously allocated
    /// (now consumed, possibly recycled) slot whose generation is `<= entry.generation`.
    #[inline]
    pub(crate) fn is_valid_handle_including_recycled(&self, handle: u64) -> bool {
        let Some((idx, gen_id)) = Self::decode_handle(handle) else {
            return false;
        };
        self.slots
            .get(idx)
            .is_some_and(|entry| gen_id <= entry.generation)
    }

    #[inline]
    pub(crate) fn decode_handle(handle: u64) -> Option<(usize, u32)> {
        if handle == 0 {
            return None;
        }
        let low = (handle & 0xffff_ffff) as usize;
        let idx = low.checked_sub(1)?;
        let gen_id = (handle >> 32) as u32;
        if gen_id == 0 {
            return None;
        }
        Some((idx, gen_id))
    }

    #[inline]
    pub(crate) fn encode_handle(idx: usize, gen_id: u32) -> u64 {
        ((gen_id as u64) << 32) | ((idx as u64) + 1)
    }

    #[inline]
    pub(crate) fn get(&self, handle: u64) -> Option<&ContSlot> {
        let (idx, gen_id) = Self::decode_handle(handle)?;
        let entry = self.slots.get(idx)?;
        if entry.generation != gen_id {
            return None;
        }
        entry.slot.as_ref()
    }

    #[inline]
    pub(crate) fn is_live(&self, handle: u64) -> bool {
        self.get(handle).is_some()
    }

    pub(crate) fn insert(&mut self, slot: ContSlot) -> u64 {
        let is_suspended = matches!(slot.body, ContBody::Suspended(_));
        let cont_cid = slot.cont_cid;
        let mut reuse_idx = None;
        while let Some(idx) = self.free_indices.pop() {
            if self.slots[idx].generation < u32::MAX {
                reuse_idx = Some(idx);
                break;
            }
        }
        let (idx, gen_id) = if let Some(idx) = reuse_idx {
            let entry = &mut self.slots[idx];
            entry.generation += 1;
            entry.last_cont_cid = cont_cid;
            entry.slot = Some(slot);
            (idx, entry.generation)
        } else {
            let idx = self.slots.len();
            assert!(idx < u32::MAX as usize, "ContArena slot table overflow");
            self.slots.push(ContSlotEntry {
                generation: 1,
                last_cont_cid: cont_cid,
                slot: Some(slot),
            });
            (idx, 1)
        };
        self.live_count += 1;
        if is_suspended {
            self.live_suspended_fibers += 1;
        }
        Self::encode_handle(idx, gen_id)
    }

    pub(crate) fn take(&mut self, handle: u64) -> Option<ContSlot> {
        let (idx, gen_id) = Self::decode_handle(handle)?;
        let entry = self.slots.get_mut(idx)?;
        if entry.generation != gen_id {
            return None;
        }
        let slot = entry.slot.take()?;
        self.live_count = self.live_count.saturating_sub(1);
        if matches!(slot.body, ContBody::Suspended(_)) {
            self.live_suspended_fibers = self.live_suspended_fibers.saturating_sub(1);
        }
        if entry.generation < u32::MAX {
            self.free_indices.push(idx);
        }
        Some(slot)
    }

    /// Single-lookup fast path for resuming an already-suspended continuation: consumes the slot
    /// directly without separate `is_live` + `get` + `take` lookups.
    #[inline]
    fn take_if_suspended(&mut self, handle: u64) -> TakeResumeSlot {
        let Some((idx, gen_id)) = Self::decode_handle(handle) else {
            return TakeResumeSlot::Consumed;
        };
        let Some(entry) = self.slots.get_mut(idx) else {
            return TakeResumeSlot::Consumed;
        };
        if entry.generation != gen_id {
            return TakeResumeSlot::Consumed;
        }
        match entry.slot.as_ref().map(|s| &s.body) {
            Some(ContBody::Suspended(_)) => {
                let slot = entry.slot.take().expect("checked Some");
                self.live_count = self.live_count.saturating_sub(1);
                self.live_suspended_fibers = self.live_suspended_fibers.saturating_sub(1);
                if entry.generation < u32::MAX {
                    self.free_indices.push(idx);
                }
                let ContBody::Suspended(fiber) = slot.body else {
                    unreachable!("checked Suspended")
                };
                TakeResumeSlot::Suspended(fiber, slot.bound_words)
            }
            Some(ContBody::Start {
                func_ref,
                rets_words,
            }) => TakeResumeSlot::Start {
                func_ref: *func_ref,
                rets_words: *rets_words,
            },
            None => TakeResumeSlot::Consumed,
        }
    }

    /// Removes every live continuation whose handle is not in `live_handles`, returning
    /// `(reclaimed_total, dead_suspended_fibers)` for cooperative unwind.
    #[allow(clippy::vec_box)]
    pub(crate) fn take_unreachable(
        &mut self,
        live_handles: &std::collections::HashSet<u64>,
    ) -> (usize, Vec<Box<ContFiber>>) {
        if self.live_count == 0 {
            return (0, Vec::new());
        }
        let mut reclaimed = 0usize;
        let mut dead_suspended = Vec::new();
        for (idx, entry) in self.slots.iter_mut().enumerate() {
            if entry.slot.is_none() {
                continue;
            }
            let handle = Self::encode_handle(idx, entry.generation);
            if live_handles.contains(&handle) {
                continue;
            }
            let Some(slot) = entry.slot.take() else {
                continue;
            };
            reclaimed += 1;
            self.live_count = self.live_count.saturating_sub(1);
            if let ContBody::Suspended(fiber) = slot.body {
                self.live_suspended_fibers = self.live_suspended_fibers.saturating_sub(1);
                dead_suspended.push(fiber);
            }
            if entry.generation < u32::MAX {
                self.free_indices.push(idx);
            }
        }
        (reclaimed, dead_suspended)
    }

    /// Traces all GC/Extern roots in live continuations' `bound_words` and all suspended
    /// continuation fiber stacks (including recursively captured bubbled child fibers).
    pub(crate) unsafe fn visit_roots(&mut self, mut visit: impl FnMut(ContRoot)) {
        if self.live_count == 0 {
            return;
        }
        for entry in &mut self.slots {
            let Some(ref mut slot) = entry.slot else {
                continue;
            };
            for &wi in &slot.bound_traced_indices {
                if let Some(word) = slot.bound_words.get_mut(wi) {
                    visit(ContRoot::Slot(word as *mut u64));
                }
            }
            if let ContBody::Suspended(ref mut fiber) = slot.body {
                unsafe {
                    trace_suspended_fiber_chain(fiber.as_mut() as *mut ContFiber, &mut visit);
                }
            }
        }
    }

    /// Cooperatively unwinds and releases all remaining suspended continuation fibers.
    /// Must be called from `StoreInner::drop` while instances and GC state are still intact.
    pub(crate) fn abort_all(&mut self, store_ptr: *mut StoreInner) {
        if self.live_count == 0 {
            return;
        }
        let mut suspended: Vec<Box<ContFiber>> = Vec::with_capacity(self.live_suspended_fibers);
        for entry in &mut self.slots {
            if let Some(slot) = entry.slot.take() {
                self.live_count = self.live_count.saturating_sub(1);
                if let ContBody::Suspended(fiber) = slot.body {
                    self.live_suspended_fibers = self.live_suspended_fibers.saturating_sub(1);
                    suspended.push(fiber);
                }
            }
        }
        self.free_indices.clear();
        if suspended.is_empty() {
            return;
        }
        for mut fiber in suspended {
            abort_cont_fiber(store_ptr, &mut fiber);
            drop(fiber);
        }
    }
}

unsafe fn trace_suspended_fiber_chain(
    mut fiber_ptr: *mut ContFiber,
    visit: &mut impl FnMut(ContRoot),
) {
    while !fiber_ptr.is_null() {
        let fiber = unsafe { &*fiber_ptr };
        if !fiber.is_suspended {
            break;
        }
        if fiber.paused_ret_rsp != 0 && fiber.saved_walk_stop_rsp != 0 {
            visit(ContRoot::StackSegment {
                paused_ret_rsp: fiber.paused_ret_rsp,
                stop_rsp: fiber.saved_walk_stop_rsp,
            });
        }
        let mut chain_ptr = fiber.detached_chain_head;
        while chain_ptr != 0 {
            let node = unsafe { *(chain_ptr as *const GcStackChainNode) };
            if node.outer_paused_ret_rsp != 0 && node.outer_stop_rsp != 0 {
                visit(ContRoot::StackSegment {
                    paused_ret_rsp: node.outer_paused_ret_rsp,
                    stop_rsp: node.outer_stop_rsp,
                });
            }
            chain_ptr = node.prev_chain;
        }
        fiber_ptr = fiber.bubbled_child;
    }
}

/// Visits every suspended Wasm stack segment belonging to `fiber_ptr` (and any captured bubbled
/// child fibers), yielding `(paused_ret_rsp, stop_rsp, stack_lo, stack_hi)`.
pub(crate) unsafe fn visit_suspended_fiber_segments(
    mut fiber_ptr: *const ContFiber,
    mut visit: impl FnMut(u64, u64, usize, usize),
) {
    while !fiber_ptr.is_null() {
        let fiber = unsafe { &*fiber_ptr };
        if !fiber.is_suspended {
            break;
        }
        let lo = fiber.ctrl.stack_lo;
        let hi = fiber.ctrl.stack_hi;
        if fiber.paused_ret_rsp != 0 && fiber.saved_walk_stop_rsp != 0 {
            visit(fiber.paused_ret_rsp, fiber.saved_walk_stop_rsp, lo, hi);
        }
        let mut chain_ptr = fiber.detached_chain_head;
        while chain_ptr != 0 {
            let node = unsafe { *(chain_ptr as *const GcStackChainNode) };
            if node.outer_paused_ret_rsp != 0 && node.outer_stop_rsp != 0 {
                visit(node.outer_paused_ret_rsp, node.outer_stop_rsp, lo, hi);
            }
            chain_ptr = node.prev_chain;
        }
        fiber_ptr = fiber.bubbled_child.cast_const();
    }
}

// =========================================================================
// Stack Bounds Save / Restore Helper
// =========================================================================

struct SavedStackBounds {
    lo: usize,
    hi: usize,
    floor: u64,
    entry_sp: usize,
    is_os_bound: bool,
    instances_len: usize,
}

fn save_stack_bounds(store: &StoreInner) -> SavedStackBounds {
    SavedStackBounds {
        lo: store.stamped_stack_lo,
        hi: store.stamped_stack_hi,
        floor: store.stamped_stack_floor,
        entry_sp: store.stamped_entry_sp,
        is_os_bound: store.stamped_floor_is_os_bound,
        instances_len: store.stamped_instances_len,
    }
}

#[inline]
fn restore_stack_bounds(store: &mut StoreInner, saved: SavedStackBounds) {
    if saved.floor == 0 {
        store.stamped_instances_len = 0;
        store.fast_ready_token = 0;
        store.fast_ready_instances_len = usize::MAX;
        store.stamp_stack_floors();
        return;
    }
    if store.instances.len() == 1 {
        let ptr = unsafe {
            store.instances[0]
                .ctx_buf
                .as_mut_ptr()
                .offset(OFF_STACK_FLOOR as isize)
                .cast::<u64>()
        };
        unsafe { *ptr = saved.floor };
    } else {
        for inst in &mut store.instances {
            let ptr = unsafe {
                inst.ctx_buf
                    .as_mut_ptr()
                    .offset(OFF_STACK_FLOOR as isize)
                    .cast::<u64>()
            };
            unsafe { *ptr = saved.floor };
        }
    }
    store.stamped_stack_lo = saved.lo;
    store.stamped_stack_hi = saved.hi;
    store.stamped_stack_floor = saved.floor;
    store.stamped_entry_sp = saved.entry_sp;
    store.stamped_floor_is_os_bound = saved.is_os_bound;
    store.stamped_instances_len = store.instances.len();
    let _ = saved.instances_len;
    store.fast_ready_token = 0;
    store.fast_ready_instances_len = usize::MAX;
}

// =========================================================================
// Fiber Creation, Entry Point, Suspend, Switch & Cooperative Abort
// =========================================================================

#[cfg(any(
    all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "windows", target_arch = "x86_64")
))]
fn run_cont_fiber_body(fiber_ptr: *mut ContFiber) {
    let (store_ptr, fr, rets_words, stack_lo, stack_hi, stack_floor, init_tag) = unsafe {
        let f = &mut *fiber_ptr;
        let tag = f.resume_tag;
        f.resume_tag = ResumeTag::None;
        (
            f.store_ptr,
            f.func_ref,
            f.rets_words,
            f.ctrl.stack_lo,
            f.ctrl.stack_hi,
            f.ctrl.stack_floor,
            tag,
        )
    };

    let args = match init_tag {
        ResumeTag::Values => {
            let f = unsafe { &*fiber_ptr };
            WordBuf::from_slice(f.xfer_slice())
        }
        ResumeTag::Throw(exn_ptr) => {
            let f = unsafe { &mut *fiber_ptr };
            f.exit_tag = FiberExitTag::Exception(exn_ptr);
            f.ctrl.root_frame = std::ptr::null_mut();
            f.ctrl.finished = true;
            return;
        }
        ResumeTag::Abort | ResumeTag::None => {
            let f = unsafe { &mut *fiber_ptr };
            f.exit_tag = FiberExitTag::Trap {
                code: TRAP_CONT_ABORT,
                backtrace: None,
            };
            f.ctrl.root_frame = std::ptr::null_mut();
            f.ctrl.finished = true;
            return;
        }
    };

    let exit = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let inner = unsafe { &mut *store_ptr };
        let mut rets = WordBuf::zeroed(rets_words);

        // Host function wrapped in `cont.new`.
        if fr.host_func_id != u32::MAX {
            let Some(entry) = inner.host_funcs.get(fr.host_func_id as usize) else {
                inner.pending_host_error = Some(Error::msg(format!(
                    "invalid host function id {}",
                    fr.host_func_id
                )));
                inner.state.last_trap_code = TRAP_HOST_STORED_ERROR;
                return FiberExitTag::Trap {
                    code: TRAP_HOST_STORED_ERROR,
                    backtrace: None,
                };
            };
            let cb_ptr = Arc::as_ptr(&entry.cb);
            let user_data = inner.user_data_ptr;
            let fuel_was_active = if let Some(loaded) = inner.fuel_active_loaded.take() {
                inner.sync_fuel_from_guest(loaded);
                true
            } else {
                false
            };
            let _mpk_escape = crate::mpk::PkeyHostEscapeGuard::enter(inner.mpk_pkey());
            let _cont_boundary = ContBoundaryGuard::enter();
            let res = unsafe {
                (&*cb_ptr)(
                    inner as *mut StoreInner,
                    user_data,
                    args.as_ptr(),
                    rets.as_mut_ptr(),
                )
            };
            drop(_cont_boundary);
            drop(_mpk_escape);
            let inner = unsafe { &mut *store_ptr };
            if fuel_was_active {
                let reloaded = inner.sync_fuel_to_guest();
                inner.fuel_active_loaded = Some(reloaded);
            }
            return match res {
                Ok(()) => {
                    unsafe { (*fiber_ptr).write_xfer_slice(&rets) };
                    FiberExitTag::Returned
                }
                Err(err) => {
                    if let Some(sig) = err.downcast_ref::<ThrownExnSignal>() {
                        FiberExitTag::Exception(sig.exn_ptr)
                    } else {
                        inner.pending_host_error = Some(err);
                        inner.state.last_trap_code = TRAP_HOST_STORED_ERROR;
                        FiberExitTag::Trap {
                            code: TRAP_HOST_STORED_ERROR,
                            backtrace: None,
                        }
                    }
                }
            };
        }

        if let Err(err) = inner.check_entry_epoch() {
            inner.pending_host_error = Some(err);
            inner.state.last_trap_code = TRAP_INTERRUPT_CODE;
            return FiberExitTag::Trap {
                code: TRAP_INTERRUPT_CODE,
                backtrace: None,
            };
        }
        #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
        if let Err(err) = check_windows_cet_trap_compat() {
            inner.pending_host_error = Some(err);
            inner.state.last_trap_code = TRAP_HOST_STORED_ERROR;
            return FiberExitTag::Trap {
                code: TRAP_HOST_STORED_ERROR,
                backtrace: None,
            };
        }

        let ft = FuncType::from_canon(Arc::clone(&inner.engine.inner), fr.canon_type_id);
        let Some(tramp) = inner.find_export_tramp_for_func_type(&ft) else {
            inner.pending_host_error = Some(Error::msg(
                "no export-entry trampoline for continuation function signature",
            ));
            inner.state.last_trap_code = TRAP_HOST_STORED_ERROR;
            return FiberExitTag::Trap {
                code: TRAP_HOST_STORED_ERROR,
                backtrace: None,
            };
        };

        inner.sync_type_descs();
        inner.sync_pinned_code_ranges();
        inner.stamp_exact_stack_bounds(stack_lo, stack_hi, stack_floor);
        ensure_thread_altstack();

        let entry_inst_id = unsafe {
            *(fr.ctx_ptr
                .offset(OFF_STORE_INSTANCE_ID as isize)
                .cast::<u64>())
        } as usize;
        inner.active_entry_instance = Some(entry_inst_id);

        let saved_init_ptr = inner.state.gc_init_roots_ptr;
        let saved_init_len = inner.state.gc_init_roots_len;
        let (code_ranges_ptr, code_ranges_len) = inner.pinned_code_ranges_raw();
        unsafe {
            let f = &mut *fiber_ptr;
            f.synced_code_ranges_ptr = code_ranges_ptr as usize;
            f.synced_code_ranges_len = code_ranges_len;
        }
        let store_state_ptr = std::ptr::addr_of_mut!(inner.state);

        let mut frame = ActiveWasmFrame {
            prev: std::ptr::null_mut(),
            jmp_buf: MaybeUninit::uninit(),
            store_ptr: store_state_ptr,
            trap_code: 0,
            recovery_ready: AtomicU8::new(0),
            #[cfg(windows)]
            os_stack_overflow: false,
            stack_lo,
            stack_hi,
            stack_floor: stack_floor as usize,
            code_ranges_ptr: AtomicUsize::new(code_ranges_ptr as usize),
            code_ranges_len: AtomicUsize::new(code_ranges_len),
            backtrace_len: 0,
            backtrace_pcs: MaybeUninit::uninit(),
        };

        let mpk_guard = crate::mpk::PkeyGuestGuard::enter(inner.mpk_pkey());
        let status: Result<u32> = unsafe {
            push_active_frame(&mut frame);
            #[cfg(unix)]
            let rc: Result<u32> = Ok(if sigsetjmp(frame.jmp_buf.as_mut_ptr(), 0) == 0 {
                let tramp_fn: WtStoreExportTrampFn = tramp;
                tramp_fn(fr.ctx_ptr, fr.code_ptr, args.as_ptr(), rets.as_mut_ptr())
            } else {
                mpk_guard.restore_now();
                let inner = &mut *store_ptr;
                inner.state.gc_walk_stop_rsp = 0;
                inner.state.gc_stack_chain = (*fiber_ptr).entry_chain_head;
                inner.state.gc_init_roots_ptr = saved_init_ptr;
                inner.state.gc_init_roots_len = saved_init_len;
                inner.interrupt.restore_all_rw();
                frame.trap_code
            });
            #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
            let rc: Result<u32> = match win_try_call(&mut frame, || {
                let tramp_fn: WtStoreExportTrampFn = tramp;
                tramp_fn(fr.ctx_ptr, fr.code_ptr, args.as_ptr(), rets.as_mut_ptr())
            }) {
                Ok(Some(v)) => Ok(v),
                Ok(None) => {
                    if frame.os_stack_overflow {
                        crate::os_windows::reset_stack_overflow_guard();
                    }
                    mpk_guard.restore_now();
                    let inner = &mut *store_ptr;
                    inner.state.gc_walk_stop_rsp = 0;
                    inner.state.gc_stack_chain = (*fiber_ptr).entry_chain_head;
                    inner.state.gc_init_roots_ptr = saved_init_ptr;
                    inner.state.gc_init_roots_len = saved_init_len;
                    inner.interrupt.restore_all_rw();
                    Ok(frame.trap_code)
                }
                Err(err) => Err(err),
            };
            pop_active_frame(&mut frame);
            rc
        };
        drop(mpk_guard);

        let inner = unsafe { &mut *store_ptr };
        match status {
            Ok(0) => {
                unsafe { (*fiber_ptr).write_xfer_slice(&rets) };
                FiberExitTag::Returned
            }
            Ok(code) if code == u32::from(INTERNAL_EXN_SIGNAL) => {
                let exn_ptr = inner.state.exn_active_ptr;
                inner.state.exn_active_ptr = 0;
                FiberExitTag::Exception(exn_ptr)
            }
            Ok(code) => {
                let signal_bt = if frame.backtrace_len > 0 {
                    let pcs = unsafe {
                        std::slice::from_raw_parts(
                            frame.backtrace_pcs.as_ptr().cast::<usize>(),
                            frame.backtrace_len,
                        )
                    };
                    Some(inner.resolve_backtrace_pcs(pcs))
                } else {
                    None
                };
                FiberExitTag::Trap {
                    code,
                    backtrace: signal_bt,
                }
            }
            Err(err) => {
                inner.pending_host_error = Some(err);
                inner.state.last_trap_code = TRAP_HOST_STORED_ERROR;
                FiberExitTag::Trap {
                    code: TRAP_HOST_STORED_ERROR,
                    backtrace: None,
                }
            }
        }
    })) {
        Ok(exit) => exit,
        Err(panic_payload) => {
            let inner = unsafe { &mut *store_ptr };
            inner.pending_host_panic = Some(panic_payload);
            inner.state.last_trap_code = TRAP_HOST_PANIC;
            FiberExitTag::Trap {
                code: TRAP_HOST_PANIC,
                backtrace: None,
            }
        }
    };

    let f = unsafe { &mut *fiber_ptr };
    f.exit_tag = exit;
    f.ctrl.root_frame = std::ptr::null_mut();
    f.ctrl.finished = true;
}

#[cfg(any(
    all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    all(target_os = "windows", target_arch = "x86_64")
))]
extern "C" fn cont_fiber_entry(fiber_ptr: *mut ContFiber) -> ! {
    run_cont_fiber_body(fiber_ptr);
    let f = unsafe { &mut *fiber_ptr };
    unsafe {
        wtime_fiber_switch(&mut f.ctrl.fiber_sp, f.ctrl.host_sp);
    }
    unreachable!("resumed completed continuation fiber");
}

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
unsafe extern "system" fn win_cont_fiber_entry(param: *mut std::ffi::c_void) {
    crate::signal::ensure_fiber_stack_guarantee();
    let fiber_ptr = param.cast::<ContFiber>();
    let f = unsafe { &mut *fiber_ptr };
    let max_wasm_stack = unsafe { (*f.store_ptr).engine.config().max_wasm_stack };
    if let Some((lo, hi)) = crate::os_windows::current_thread_stack_limits() {
        f.ctrl.stack_lo = lo;
        f.ctrl.stack_hi = hi;
        f.ctrl.stack_floor = compute_fiber_stack_floor(lo, hi, max_wasm_stack);
    } else {
        let approx_hi = (std::ptr::addr_of!(fiber_ptr) as usize + 4095) & !4095;
        let approx_lo = approx_hi.saturating_sub(max_wasm_stack.clamp(64 * 1024, 2 << 20));
        f.ctrl.stack_lo = approx_lo;
        f.ctrl.stack_hi = approx_hi;
        f.ctrl.stack_floor = compute_fiber_stack_floor(approx_lo, approx_hi, max_wasm_stack);
    }
    run_cont_fiber_body(fiber_ptr);
    let f = unsafe { &mut *fiber_ptr };
    unsafe {
        crate::os_windows::SwitchToFiber(f.ctrl.win_host_fiber);
    }
    unreachable!("resumed completed Windows OS continuation fiber");
}

fn acquire_cont_fiber(
    store: &mut StoreInner,
    func_ref: StoreFuncRef,
    rets_words: usize,
) -> Result<Box<ContFiber>> {
    #[cfg(not(any(
        all(
            any(target_os = "linux", target_os = "macos"),
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
        all(target_os = "windows", target_arch = "x86_64")
    )))]
    {
        let _ = (store, func_ref, rets_words);
        return Err(Error::msg(
            "stack-switching guest fibers require Linux/macOS (x86-64/AArch64) or Windows (x86-64)",
        ));
    }

    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    if crate::os_windows::is_cet_shadow_stack_active() {
        let pool = if let Some(pool) = &store.engine.inner.pool {
            crate::config::EnginePool::try_acquire(&pool.active_stacks, pool.max_stacks, "stacks")?;
            Some(Arc::clone(pool))
        } else {
            None
        };
        let page = crate::memory::host_page_size();
        let req = store.engine.config().effective_cont_stack_size();
        let reserve_size =
            req.max((64 * 1024).max(page * 4)).saturating_add(page - 1) & !(page - 1);
        let commit_size = (64 * 1024).min(reserve_size);
        let store_ptr = store as *mut StoreInner;
        let mut fiber = Box::new(ContFiber {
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
            stack: None,
            win_os_fiber: None,
            store_ptr,
            func_ref,
            rets_words,
            xfer_inline: [0u64; INLINE_WORDS],
            xfer_heap: Vec::new(),
            xfer_len: 0,
            resume_tag: ResumeTag::None,
            exit_tag: FiberExitTag::None,
            synced_code_ranges_ptr: 0,
            synced_code_ranges_len: 0,
            parent_prompt: std::ptr::null(),
            entry_chain_head: 0,
            is_suspended: false,
            paused_ret_rsp: 0,
            saved_walk_stop_rsp: 0,
            detached_chain_head: 0,
            detached_chain_tail: 0,
            saved_ret_spill_ptr: std::ptr::null_mut(),
            saved_arg_spill_ptr: std::ptr::null(),
            saved_entry_instance: None,
            bubbled_child: std::ptr::null_mut(),
        });
        let fiber_ptr = fiber.as_mut() as *mut ContFiber;
        let guest_fiber = unsafe {
            crate::os_windows::CreateFiberEx(
                commit_size,
                reserve_size,
                crate::os_windows::FIBER_FLAG_FLOAT_SWITCH,
                win_cont_fiber_entry,
                fiber_ptr.cast::<std::ffi::c_void>(),
            )
        };
        if guest_fiber.is_null() {
            if let Some(pool) = pool {
                pool.active_stacks
                    .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            }
            return Err(Error::msg(
                "CreateFiberEx failed while creating Windows CET continuation fiber",
            ));
        }
        fiber.ctrl.win_guest_fiber = guest_fiber;
        fiber.win_os_fiber = Some(WinOsFiber { guest_fiber, pool });
        return Ok(fiber);
    }

    #[cfg(any(
        all(
            any(target_os = "linux", target_os = "macos"),
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
        all(target_os = "windows", target_arch = "x86_64")
    ))]
    {
        let mut stack = store.engine.acquire_cont_fiber_stack()?;
        let stack_lo = stack.stack().usable_lo();
        let stack_hi = stack.stack().usable_hi();
        let stack_floor = stack
            .stack()
            .compute_stack_floor(store.engine.config().max_wasm_stack);
        let store_ptr = store as *mut StoreInner;
        let mut fiber = Box::new(ContFiber {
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
            stack: None,
            #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
            win_os_fiber: None,
            store_ptr,
            func_ref,
            rets_words,
            xfer_inline: [0u64; INLINE_WORDS],
            xfer_heap: Vec::new(),
            xfer_len: 0,
            resume_tag: ResumeTag::None,
            exit_tag: FiberExitTag::None,
            synced_code_ranges_ptr: 0,
            synced_code_ranges_len: 0,
            parent_prompt: std::ptr::null(),
            entry_chain_head: 0,
            is_suspended: false,
            paused_ret_rsp: 0,
            saved_walk_stop_rsp: 0,
            detached_chain_head: 0,
            detached_chain_tail: 0,
            saved_ret_spill_ptr: std::ptr::null_mut(),
            saved_arg_spill_ptr: std::ptr::null(),
            saved_entry_instance: None,
            bubbled_child: std::ptr::null_mut(),
        });
        let fiber_ptr = fiber.as_mut() as *mut ContFiber;
        let init_sp = unsafe { stack.stack_mut().init_context(cont_fiber_entry, fiber_ptr) };
        fiber.ctrl.fiber_sp = init_sp;
        fiber.stack = Some(stack);
        Ok(fiber)
    }
}

/// Switches from the parent prompt into `child`, delivering `msg_tag` (with any value payload
/// already written into `child`'s in-place transfer buffer), and returns the `FiberExitTag` when
/// `child` finishes, traps, throws, suspends, or switches.
#[inline]
fn switch_into_child(
    store_ptr: *mut StoreInner,
    child: &mut ContFiber,
    msg_tag: ResumeTag,
    prompt_ptr: *const ActivePrompt,
    caller_ret_rsp: u64,
) -> Result<FiberExitTag> {
    let (
        prev_bounds,
        prev_chain,
        prev_stop,
        prev_ret_spill,
        prev_arg_spill,
        prev_entry_inst,
        chain_node,
    ) = {
        let store = unsafe { &mut *store_ptr };
        let prev_bounds = save_stack_bounds(store);
        let prev_chain = store.state.gc_stack_chain;
        let prev_stop = store.state.gc_walk_stop_rsp;
        let prev_ret_spill = store.state.ret_spill_ptr;
        let prev_arg_spill = store.state.arg_spill_ptr;
        let prev_entry_inst = store.active_entry_instance;
        let chain_node = GcStackChainNode {
            prev_chain,
            outer_stop_rsp: prev_stop,
            outer_paused_ret_rsp: caller_ret_rsp,
        };
        (
            prev_bounds,
            prev_chain,
            prev_stop,
            prev_ret_spill,
            prev_arg_spill,
            prev_entry_inst,
            chain_node,
        )
    };
    let prompt_chain = std::ptr::addr_of!(chain_node) as u64;

    {
        let store = unsafe { &mut *store_ptr };
        if child.is_suspended {
            if child.detached_chain_head != 0 {
                unsafe {
                    (*(child.detached_chain_tail as *mut GcStackChainNode)).prev_chain =
                        prompt_chain;
                }
                store.state.gc_stack_chain = child.detached_chain_head;
                child.detached_chain_head = 0;
                child.detached_chain_tail = 0;
            } else {
                store.state.gc_stack_chain = prompt_chain;
            }
            store.state.gc_walk_stop_rsp = child.saved_walk_stop_rsp;
            store.state.ret_spill_ptr = child.saved_ret_spill_ptr;
            store.state.arg_spill_ptr = child.saved_arg_spill_ptr;
            store.active_entry_instance = child.saved_entry_instance;
            child.is_suspended = false;
            child.paused_ret_rsp = 0;
            child.bubbled_child = std::ptr::null_mut();
        } else {
            store.state.gc_stack_chain = prompt_chain;
            store.state.gc_walk_stop_rsp = 0;
        }

        child.entry_chain_head = prompt_chain;
        child.parent_prompt = prompt_ptr;
        child.resume_tag = msg_tag;

        if child.ctrl.stack_floor != 0 {
            store.stamp_exact_stack_bounds(
                child.ctrl.stack_lo,
                child.ctrl.stack_hi,
                child.ctrl.stack_floor,
            );
        }
    }

    // When already executing inside `CallAsync` for this Store, `CallAsync::poll` acquires and
    // drops `SharedMemoryReadGuards` around each poll so read guards are never held across
    // `Poll::Pending` when a continuation suspends through an async host import or fuel yield.
    // Check `shared_memories.is_empty()` first so the common single-threaded path avoids a TLS read.
    let _shared_mem_guards = if !unsafe { (*store_ptr).shared_memories.is_empty() }
        && !is_active_async_fiber_for(store_ptr)
    {
        let store = unsafe { &*store_ptr };
        Some(crate::memory::SharedMemoryReadGuards::acquire(
            &store.shared_memories,
        ))
    } else {
        None
    };
    let child_ptr = child as *mut ContFiber;
    let child_ctrl_ptr = std::ptr::addr_of_mut!(child.ctrl);
    let prev_active_fiber = replace_active_fiber(child_ctrl_ptr);
    let prev_active_cont = ACTIVE_CONT_FIBER.with(|slot| slot.replace(child_ptr));

    let switch_err = perform_switch_to_child(child);

    ACTIVE_CONT_FIBER.with(|slot| slot.set(prev_active_cont));
    set_active_fiber(prev_active_fiber);
    drop(_shared_mem_guards);

    // Re-borrow `store` cleanly after returning from the child fiber.
    {
        let store = unsafe { &mut *store_ptr };
        store.state.gc_stack_chain = prev_chain;
        store.state.gc_walk_stop_rsp = prev_stop;
        store.state.ret_spill_ptr = prev_ret_spill;
        store.state.arg_spill_ptr = prev_arg_spill;
        store.active_entry_instance = prev_entry_inst;
        restore_stack_bounds(store, prev_bounds);
    }

    // Keep `chain_node` alive on stack until `gc_stack_chain` has been restored.
    let _ = chain_node;
    switch_err?;
    let exit = std::mem::replace(&mut child.exit_tag, FiberExitTag::None);
    debug_assert!(!matches!(exit, FiberExitTag::None));
    Ok(exit)
}

fn perform_switch_to_child(child: &mut ContFiber) -> Result<()> {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        if child.ctrl.win_os_fiber_mode {
            let guard = WinThreadFiberGuard::ensure()?;
            // Return to the caller's ACTUAL Win32 fiber (`get_current_fiber()`), which may be an
            // enclosing `CallAsync` fiber or outer `ContFiber`, rather than `guard.host_fiber`
            // (the outermost thread fiber).
            let cur_fiber = unsafe { crate::os_windows::get_current_fiber() };
            child.ctrl.win_host_fiber = if cur_fiber.is_null() {
                guard.host_fiber
            } else {
                cur_fiber
            };
            unsafe {
                crate::os_windows::SwitchToFiber(child.ctrl.win_guest_fiber);
            }
            drop(guard);
            return Ok(());
        }
        unsafe {
            wtime_fiber_switch(&mut child.ctrl.host_sp, child.ctrl.fiber_sp);
        }
        Ok(())
    }

    #[cfg(all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        unsafe {
            wtime_fiber_switch(&mut child.ctrl.host_sp, child.ctrl.fiber_sp);
        }
        Ok(())
    }

    #[cfg(not(any(
        all(
            any(target_os = "linux", target_os = "macos"),
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
        all(target_os = "windows", target_arch = "x86_64")
    )))]
    {
        let _ = child;
        Err(Error::msg(
            "stack-switching guest fibers require Linux/macOS (x86-64/AArch64) or Windows (x86-64)",
        ))
    }
}

/// Suspends the currently running continuation fiber back to its parent prompt, detaching its
/// `ActiveWasmFrame` chain and internal `GcStackChainNode` segment, and returns the next
/// `ResumeTag` when later resumed (with any resumed words in `(*fiber_ptr).xfer_slice()`).
#[inline]
fn suspend_current_cont_fiber(
    store_ptr: *mut StoreInner,
    fiber_ptr: *mut ContFiber,
    caller_ret_rsp: u64,
    bubbled_child: *mut ContFiber,
    exit: FiberExitTag,
) -> ResumeTag {
    let root_frame = {
        let store = unsafe { &mut *store_ptr };
        let fiber = unsafe { &mut *fiber_ptr };

        // Detach ONLY this fiber's internal `GcStackChainNode`s (stopping at `entry_chain_head`).
        let entry_head = fiber.entry_chain_head;
        let cur_head = store.state.gc_stack_chain;
        if cur_head != entry_head && cur_head != 0 {
            let mut tail = cur_head;
            while tail != 0 {
                let next = unsafe { (*(tail as *const GcStackChainNode)).prev_chain };
                if next == entry_head || next == 0 {
                    unsafe {
                        (*(tail as *mut GcStackChainNode)).prev_chain = 0;
                    }
                    break;
                }
                tail = next;
            }
            fiber.detached_chain_head = cur_head;
            fiber.detached_chain_tail = tail;
        } else {
            fiber.detached_chain_head = 0;
            fiber.detached_chain_tail = 0;
        }
        store.state.gc_stack_chain = entry_head;

        fiber.paused_ret_rsp = caller_ret_rsp;
        fiber.saved_walk_stop_rsp = store.state.gc_walk_stop_rsp;
        fiber.saved_ret_spill_ptr = store.state.ret_spill_ptr;
        fiber.saved_arg_spill_ptr = store.state.arg_spill_ptr;
        fiber.saved_entry_instance = store.active_entry_instance;
        fiber.bubbled_child = bubbled_child;
        fiber.is_suspended = true;
        fiber.exit_tag = exit;
        fiber.ctrl.root_frame
    };

    let saved_chain_head = if !root_frame.is_null() {
        unsafe { suspend_active_frame_to(root_frame) }
    } else {
        std::ptr::null_mut()
    };

    {
        let fiber = unsafe { &mut *fiber_ptr };
        #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
        if fiber.ctrl.win_os_fiber_mode {
            unsafe {
                crate::os_windows::SwitchToFiber(fiber.ctrl.win_host_fiber);
            }
        } else {
            unsafe {
                wtime_fiber_switch(&mut fiber.ctrl.fiber_sp, fiber.ctrl.host_sp);
            }
        }

        #[cfg(all(
            any(target_os = "linux", target_os = "macos"),
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        unsafe {
            wtime_fiber_switch(&mut fiber.ctrl.fiber_sp, fiber.ctrl.host_sp);
        }
    }

    // Resumed! Re-link this fiber's `ActiveWasmFrame` chain and refresh `pinned_code_ranges`
    // ONLY when new modules were instantiated while this continuation was suspended.
    ensure_thread_altstack();
    if !root_frame.is_null() {
        unsafe { resume_active_frame_chain(saved_chain_head, root_frame) };
        let store = unsafe { &mut *store_ptr };
        store.sync_pinned_code_ranges();
        let (cr_ptr, cr_len) = store.pinned_code_ranges_raw();
        let fiber = unsafe { &mut *fiber_ptr };
        if fiber.synced_code_ranges_ptr != cr_ptr as usize || fiber.synced_code_ranges_len != cr_len
        {
            fiber.synced_code_ranges_ptr = cr_ptr as usize;
            fiber.synced_code_ranges_len = cr_len;
            unsafe {
                update_active_frames_code_ranges(
                    std::ptr::addr_of_mut!(store.state),
                    cr_ptr,
                    cr_len,
                );
            }
        }
    }

    let fiber = unsafe { &mut *fiber_ptr };
    fiber.bubbled_child = std::ptr::null_mut();
    if fiber.ctrl.aborting {
        return ResumeTag::Abort;
    }
    let tag = fiber.resume_tag;
    fiber.resume_tag = ResumeTag::None;
    match tag {
        ResumeTag::None => ResumeTag::Abort,
        other => other,
    }
}

/// Cooperatively unwinds a suspended continuation fiber (and any nested bubbled child fibers) so
/// every `ActiveWasmFrame`, `Drop` guard, and `PooledFiberStack` / `WinOsFiber` cleans up cleanly.
pub(crate) fn abort_cont_fiber(store_ptr: *mut StoreInner, fiber: &mut ContFiber) {
    if fiber.ctrl.finished {
        return;
    }
    fiber.ctrl.aborting = true;

    let (
        prev_bounds,
        prev_chain,
        prev_stop,
        prev_exn,
        prev_ret_spill,
        prev_arg_spill,
        prev_last_trap,
        prev_host_err,
        prev_host_panic,
        prev_bt,
        prev_entry_inst,
    ) = {
        let store = unsafe { &mut *store_ptr };
        (
            save_stack_bounds(store),
            store.state.gc_stack_chain,
            store.state.gc_walk_stop_rsp,
            store.state.exn_active_ptr,
            store.state.ret_spill_ptr,
            store.state.arg_spill_ptr,
            store.state.last_trap_code,
            store.pending_host_error.take(),
            store.pending_host_panic.take(),
            store.pending_trap_backtrace.take(),
            store.active_entry_instance,
        )
    };

    let saved_host_pkru = if crate::mpk::any_pool_created() {
        Some(unsafe { crate::mpk::read_pkru() })
    } else {
        None
    };

    let fiber_ptr = fiber as *mut ContFiber;
    let fiber_ctrl_ptr = std::ptr::addr_of_mut!(fiber.ctrl);
    let prev_active_fiber = replace_active_fiber(fiber_ctrl_ptr);
    let prev_async_fiber = replace_active_async_fiber(std::ptr::null_mut());
    let prev_active_cont = ACTIVE_CONT_FIBER.with(|slot| slot.replace(fiber_ptr));

    let mut spins = 0usize;
    while !fiber.ctrl.finished && spins < 1024 {
        {
            let store = unsafe { &mut *store_ptr };
            if fiber.is_suspended {
                if fiber.detached_chain_head != 0 {
                    unsafe {
                        (*(fiber.detached_chain_tail as *mut GcStackChainNode)).prev_chain =
                            prev_chain;
                    }
                    store.state.gc_stack_chain = fiber.detached_chain_head;
                    fiber.detached_chain_head = 0;
                    fiber.detached_chain_tail = 0;
                } else {
                    store.state.gc_stack_chain = prev_chain;
                }
                store.state.gc_walk_stop_rsp = fiber.saved_walk_stop_rsp;
                fiber.is_suspended = false;
                fiber.paused_ret_rsp = 0;
                fiber.bubbled_child = std::ptr::null_mut();
            }
        }
        fiber.entry_chain_head = prev_chain;
        fiber.parent_prompt = std::ptr::null();
        fiber.resume_tag = ResumeTag::Abort;
        if perform_switch_to_child(fiber).is_err() {
            break;
        }
        fiber.exit_tag = FiberExitTag::None;
        spins += 1;
    }

    ACTIVE_CONT_FIBER.with(|slot| slot.set(prev_active_cont));
    set_active_async_fiber(prev_async_fiber);
    set_active_fiber(prev_active_fiber);
    if let Some(pkru) = saved_host_pkru {
        unsafe { crate::mpk::write_pkru(pkru) };
    }

    let store = unsafe { &mut *store_ptr };
    store.state.gc_stack_chain = prev_chain;
    store.state.gc_walk_stop_rsp = prev_stop;
    store.state.exn_active_ptr = prev_exn;
    store.state.ret_spill_ptr = prev_ret_spill;
    store.state.arg_spill_ptr = prev_arg_spill;
    store.state.last_trap_code = prev_last_trap;
    store.pending_host_error = prev_host_err;
    store.pending_host_panic = prev_host_panic;
    store.pending_trap_backtrace = prev_bt;
    store.active_entry_instance = prev_entry_inst;
    restore_stack_bounds(store, prev_bounds);
}

// =========================================================================
// Type & Value Helpers
// =========================================================================

#[inline]
pub(crate) fn val_type_words(vt: WValType) -> usize {
    if vt == WValType::V128 { 2 } else { 1 }
}

#[inline]
pub(crate) fn val_types_words(vts: &[WValType]) -> usize {
    vts.iter().map(|&vt| val_type_words(vt)).sum()
}

#[inline]
pub(crate) fn is_traced_val_type(infos: &[CanonTypeInfo], vt: WValType) -> bool {
    match vt {
        WValType::Ref(rt) => match rt.heap {
            WHeapType::Any
            | WHeapType::Eq
            | WHeapType::I31
            | WHeapType::Struct
            | WHeapType::Array
            | WHeapType::None
            | WHeapType::Extern
            | WHeapType::NoExtern => true,
            WHeapType::Defined(idx) | WHeapType::ExactDefined(idx) => {
                infos.get(idx.0 as usize).is_some_and(|info| {
                    !matches!(
                        info.composite,
                        CanonComposite::Func { .. } | CanonComposite::Cont { .. }
                    )
                })
            }
            _ => false,
        },
        _ => false,
    }
}

#[inline]
pub(crate) fn is_cont_val_type(infos: &[CanonTypeInfo], vt: WValType) -> bool {
    match vt {
        WValType::Ref(rt) => match rt.heap {
            WHeapType::Cont | WHeapType::NoCont => true,
            WHeapType::Defined(idx) | WHeapType::ExactDefined(idx) => infos
                .get(idx.0 as usize)
                .is_some_and(|info| matches!(info.composite, CanonComposite::Cont { .. })),
            _ => false,
        },
        _ => false,
    }
}

#[inline]
pub(crate) fn is_func_val_type(infos: &[CanonTypeInfo], vt: WValType) -> bool {
    match vt {
        WValType::Ref(rt) => match rt.heap {
            WHeapType::Func | WHeapType::NoFunc => true,
            WHeapType::Defined(idx) | WHeapType::ExactDefined(idx) => infos
                .get(idx.0 as usize)
                .is_some_and(|info| matches!(info.composite, CanonComposite::Func { .. })),
            _ => false,
        },
        _ => false,
    }
}

#[inline]
pub(crate) fn is_exn_val_type(vt: WValType) -> bool {
    matches!(
        vt,
        WValType::Ref(rt) if matches!(rt.heap, WHeapType::Exn | WHeapType::NoExn)
    )
}

#[inline]
fn resolve_resume_sig(
    store: &mut StoreInner,
    ctx_ptr: *mut u8,
    local_cont_ty: u32,
) -> Option<(u32, usize, usize)> {
    let inst_id =
        unsafe { *(ctx_ptr.offset(OFF_STORE_INSTANCE_ID as isize).cast::<u64>()) } as usize;
    let (cached_inst, cached_local, cached_fcid, cached_args, cached_rets) =
        store.conts.last_resume_sig;
    if cached_inst == inst_id && cached_local == local_cont_ty {
        return Some((cached_fcid, cached_args, cached_rets));
    }
    let inst = store.instances.get(inst_id)?;
    let cont_cid = inst
        .module
        .inner
        .local_type_to_global_canon
        .get(local_cont_ty as usize)
        .copied()?;
    let func_cid = cont_func_cid(&store.types_snapshot, cont_cid)?;
    let (cont_params, cont_results) = func_params_results(&store.types_snapshot, func_cid)?;
    let arg_words = val_types_words(cont_params);
    let ret_words = val_types_words(cont_results);
    store.conts.last_resume_sig = (inst_id, local_cont_ty, func_cid, arg_words, ret_words);
    Some((func_cid, arg_words, ret_words))
}

#[inline]
fn resolve_suspend_tag_words(
    store: &mut StoreInner,
    global_tag_id: u32,
) -> Option<(u32, usize, usize)> {
    let (cached_tag, cached_fcid, cached_params, cached_results) = store.conts.last_suspend_tag;
    if cached_tag == global_tag_id {
        return Some((cached_fcid, cached_params, cached_results));
    }
    let tag_info = find_tag_info(store, global_tag_id)?;
    let tag_fcid = tag_info.ty.ty().canon_id;
    let (tag_params, tag_results) = func_params_results(&store.types_snapshot, tag_fcid)?;
    let param_words = val_types_words(tag_params);
    let result_words = val_types_words(tag_results);
    store.conts.last_suspend_tag = (global_tag_id, tag_fcid, param_words, result_words);
    Some((tag_fcid, param_words, result_words))
}

#[inline]
fn resolve_suspended_cont_cid(
    store: &mut StoreInner,
    global_tag_id: u32,
    resume_func_cid: u32,
) -> u32 {
    let tag_fcid = if store.conts.last_suspend_tag.0 == global_tag_id {
        store.conts.last_suspend_tag.1
    } else {
        let Some(fcid) = find_tag_info(store, global_tag_id).map(|ti| ti.ty.ty().canon_id) else {
            return u32::MAX;
        };
        fcid
    };
    let (last_tag, last_func, last_cid) = store.conts.last_suspend_cid;
    if last_tag == tag_fcid && last_func == resume_func_cid {
        return last_cid;
    }
    if let Some(&cid) = store
        .conts
        .suspend_cid_cache
        .get(&(tag_fcid, resume_func_cid))
    {
        store.conts.last_suspend_cid = (tag_fcid, resume_func_cid, cid);
        return cid;
    }
    let cid = func_params_results(&store.types_snapshot, tag_fcid)
        .zip(func_params_results(&store.types_snapshot, resume_func_cid))
        .and_then(|((_, tag_results), (_, resume_results))| {
            store
                .engine
                .inner
                .intern_final_cont_cid(tag_results, resume_results)
        })
        .unwrap_or(u32::MAX);
    if cid != u32::MAX {
        store.sync_type_descs();
        store
            .conts
            .suspend_cid_cache
            .insert((tag_fcid, resume_func_cid), cid);
        store.conts.last_suspend_cid = (tag_fcid, resume_func_cid, cid);
    }
    cid
}

#[inline]
fn resolve_local_type_to_global(
    store: &StoreInner,
    ctx_ptr: *mut u8,
    local_ty: u32,
) -> Option<u32> {
    let inst_id =
        unsafe { *(ctx_ptr.offset(OFF_STORE_INSTANCE_ID as isize).cast::<u64>()) } as usize;
    let inst = store.instances.get(inst_id)?;
    inst.module
        .inner
        .local_type_to_global_canon
        .get(local_ty as usize)
        .copied()
}

#[inline]
pub(crate) fn cont_func_cid(types: &[CanonTypeInfo], cont_cid: u32) -> Option<u32> {
    match &types.get(cont_cid as usize)?.composite {
        CanonComposite::Cont { func_cid } => Some(*func_cid),
        _ => None,
    }
}

#[inline]
pub(crate) fn func_params_results(
    types: &[CanonTypeInfo],
    func_cid: u32,
) -> Option<(&[WValType], &[WValType])> {
    match &types.get(func_cid as usize)?.composite {
        CanonComposite::Func { params, results } => Some((params.as_slice(), results.as_slice())),
        _ => None,
    }
}

fn find_tag_info(store: &StoreInner, global_tag_id: u32) -> Option<&crate::store::TagInfo> {
    if let Some(idx) = (global_tag_id as usize).checked_sub(1)
        && let Some(t) = store.tags.get(idx)
        && t.global_tag_id == global_tag_id
    {
        return Some(t);
    }
    store.tags.iter().find(|t| t.global_tag_id == global_tag_id)
}

#[inline]
fn trap_with_error(store: &mut StoreInner, err: Error, caller_ret_rsp: u64) -> u64 {
    let err = if err.wasm_backtrace().is_none() {
        let bt = store.capture_live_stack_backtrace(
            caller_ret_rsp,
            store.state.gc_walk_stop_rsp,
            store.state.gc_stack_chain,
            None,
        );
        err.with_wasm_backtrace(bt)
    } else {
        err
    };
    store.pending_host_error = Some(err);
    store.state.last_trap_code = TRAP_HOST_STORED_ERROR;
    u64::from(TRAP_HOST_STORED_ERROR)
}

#[inline]
fn trap_with_trap(store: &mut StoreInner, trap: Trap, caller_ret_rsp: u64) -> u64 {
    trap_with_error(store, Error::from(trap), caller_ret_rsp)
}

// =========================================================================
// C-ABI Entry Point (`StoreState::cont_op_fn`) & Operation Handlers
// =========================================================================

#[cfg(target_arch = "x86_64")]
pub(crate) extern "sysv64" fn store_cont_op_cb(
    store_ptr: *mut StoreState,
    ctx_ptr: *mut u8,
    op_kind: u32,
    type_or_tag: u64,
    payload_buf: *mut u64,
    payload_len: u64,
) -> u64 {
    store_cont_op_impl(
        store_ptr,
        ctx_ptr,
        op_kind,
        type_or_tag,
        payload_buf,
        payload_len,
    )
}

#[cfg(not(target_arch = "x86_64"))]
pub(crate) extern "C" fn store_cont_op_cb(
    store_ptr: *mut StoreState,
    ctx_ptr: *mut u8,
    op_kind: u32,
    type_or_tag: u64,
    payload_buf: *mut u64,
    payload_len: u64,
) -> u64 {
    store_cont_op_impl(
        store_ptr,
        ctx_ptr,
        op_kind,
        type_or_tag,
        payload_buf,
        payload_len,
    )
}

#[inline(always)]
fn store_cont_op_impl(
    store_ptr: *mut StoreState,
    ctx_ptr: *mut u8,
    op_kind: u32,
    type_or_tag: u64,
    payload_buf: *mut u64,
    payload_len: u64,
) -> u64 {
    if store_ptr.is_null() || payload_buf.is_null() || payload_len == 0 {
        return u64::from(TRAP_UNREACHABLE);
    }
    let store_ptr = store_ptr as *mut StoreInner;
    unsafe { (*store_ptr).sync_type_descs() };
    let payload = unsafe { std::slice::from_raw_parts_mut(payload_buf, payload_len as usize) };
    let caller_ret_rsp = payload[0];

    match op_kind {
        STORE_CONT_OP_NEW => {
            let store = unsafe { &mut *store_ptr };
            handle_cont_new(store, ctx_ptr, type_or_tag as u32, payload, caller_ret_rsp)
        }
        STORE_CONT_OP_BIND => {
            let store = unsafe { &mut *store_ptr };
            handle_cont_bind(store, ctx_ptr, type_or_tag, payload, caller_ret_rsp)
        }
        STORE_CONT_OP_RESUME => handle_cont_resume(
            store_ptr,
            ctx_ptr,
            ResumeOpKind::Resume,
            type_or_tag,
            payload,
            caller_ret_rsp,
        ),
        STORE_CONT_OP_RESUME_THROW => handle_cont_resume(
            store_ptr,
            ctx_ptr,
            ResumeOpKind::ResumeThrow,
            type_or_tag,
            payload,
            caller_ret_rsp,
        ),
        STORE_CONT_OP_RESUME_THROW_REF => handle_cont_resume(
            store_ptr,
            ctx_ptr,
            ResumeOpKind::ResumeThrowRef,
            type_or_tag,
            payload,
            caller_ret_rsp,
        ),
        STORE_CONT_OP_SUSPEND => {
            handle_cont_suspend(store_ptr, type_or_tag as u32, payload, caller_ret_rsp)
        }
        STORE_CONT_OP_SWITCH => {
            handle_cont_switch(store_ptr, ctx_ptr, type_or_tag, payload, caller_ret_rsp)
        }
        _ => u64::from(TRAP_UNREACHABLE),
    }
}

fn handle_cont_new(
    store: &mut StoreInner,
    ctx_ptr: *mut u8,
    local_cont_ty: u32,
    payload: &mut [u64],
    caller_ret_rsp: u64,
) -> u64 {
    if payload.len() < 2 {
        return u64::from(TRAP_UNREACHABLE);
    }
    let func_ref_raw = payload[1];
    if func_ref_raw == 0 {
        return trap_with_trap(store, Trap::NullReference, caller_ret_rsp);
    }
    let Some(cont_cid) = resolve_local_type_to_global(store, ctx_ptr, local_cont_ty) else {
        return u64::from(TRAP_UNREACHABLE);
    };
    let Some(func_cid) = cont_func_cid(&store.types_snapshot, cont_cid) else {
        return u64::from(TRAP_UNREACHABLE);
    };
    let fr = unsafe { *(func_ref_raw as *const StoreFuncRef) };
    let Some((_, results)) = func_params_results(&store.types_snapshot, fr.canon_type_id)
        .or_else(|| func_params_results(&store.types_snapshot, func_cid))
    else {
        return u64::from(TRAP_UNREACHABLE);
    };
    let rets_words = val_types_words(results);
    let handle = store.conts.insert(ContSlot {
        cont_cid,
        bound_words: Vec::new(),
        bound_traced_indices: Vec::new(),
        bound_cont_indices: Vec::new(),
        bound_func_indices: Vec::new(),
        bound_exn_indices: Vec::new(),
        body: ContBody::Start {
            func_ref: fr,
            rets_words,
        },
    });
    payload[1] = handle;
    0
}

fn handle_cont_bind(
    store: &mut StoreInner,
    ctx_ptr: *mut u8,
    type_or_tag: u64,
    payload: &mut [u64],
    caller_ret_rsp: u64,
) -> u64 {
    if payload.len() < 2 {
        return u64::from(TRAP_UNREACHABLE);
    }
    let src_local = type_or_tag as u32;
    let dst_local = (type_or_tag >> 32) as u32;
    let src_handle = payload[1];
    if src_handle == 0 {
        return trap_with_trap(store, Trap::NullReference, caller_ret_rsp);
    }
    if !store.conts.is_live(src_handle) {
        return trap_with_trap(store, Trap::ContinuationAlreadyConsumed, caller_ret_rsp);
    }

    let Some(src_cid) = resolve_local_type_to_global(store, ctx_ptr, src_local) else {
        return u64::from(TRAP_UNREACHABLE);
    };
    let Some(dst_cid) = resolve_local_type_to_global(store, ctx_ptr, dst_local) else {
        return u64::from(TRAP_UNREACHABLE);
    };
    let (Some(src_fcid), Some(dst_fcid)) = (
        cont_func_cid(&store.types_snapshot, src_cid),
        cont_func_cid(&store.types_snapshot, dst_cid),
    ) else {
        return u64::from(TRAP_UNREACHABLE);
    };
    let (Some((src_params, _)), Some((dst_params, _))) = (
        func_params_results(&store.types_snapshot, src_fcid),
        func_params_results(&store.types_snapshot, dst_fcid),
    ) else {
        return u64::from(TRAP_UNREACHABLE);
    };
    let Some(prefix_len) = src_params.len().checked_sub(dst_params.len()) else {
        return u64::from(TRAP_UNREACHABLE);
    };
    let prefix_params = &src_params[..prefix_len];
    let prefix_words = val_types_words(prefix_params);
    if payload.len() < 2 + prefix_words {
        return u64::from(TRAP_UNREACHABLE);
    }

    // Consume source continuation (one-shot) and append bound prefix words + GC root indices.
    let mut slot = store.conts.take(src_handle).expect("checked live");
    let base_word = slot.bound_words.len();
    slot.bound_words
        .extend_from_slice(&payload[2..2 + prefix_words]);
    let mut rel_word = 0usize;
    for &vt in prefix_params {
        if is_traced_val_type(&store.types_snapshot, vt) {
            slot.bound_traced_indices.push(base_word + rel_word);
        } else if is_cont_val_type(&store.types_snapshot, vt) {
            slot.bound_cont_indices.push(base_word + rel_word);
        } else if is_func_val_type(&store.types_snapshot, vt) {
            slot.bound_func_indices.push(base_word + rel_word);
        } else if is_exn_val_type(vt) {
            slot.bound_exn_indices.push(base_word + rel_word);
        }
        rel_word += val_type_words(vt);
    }
    slot.cont_cid = dst_cid;
    let new_handle = store.conts.insert(slot);
    payload[1] = new_handle;
    0
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResumeOpKind {
    Resume,
    ResumeThrow,
    ResumeThrowRef,
}

fn handle_cont_resume(
    store_ptr: *mut StoreInner,
    ctx_ptr: *mut u8,
    kind: ResumeOpKind,
    type_or_tag: u64,
    payload: &mut [u64],
    caller_ret_rsp: u64,
) -> u64 {
    if payload.len() < 3 {
        return u64::from(TRAP_UNREACHABLE);
    }
    let cont_handle = payload[1];
    let n_handlers = payload[2] as usize;
    let args_off = 3usize.saturating_add(n_handlers.saturating_mul(2));
    if payload.len() < args_off {
        return u64::from(TRAP_UNREACHABLE);
    }

    let (resume_ret_words, resume_func_cid, prev_exn_active, mut active_child, mut next_tag) = {
        let store = unsafe { &mut *store_ptr };
        if cont_handle == 0 {
            return trap_with_trap(store, Trap::NullReference, caller_ret_rsp);
        }

        let local_cont_ty = type_or_tag as u32;
        let Some((func_cid, resume_arg_words, resume_ret_words)) =
            resolve_resume_sig(store, ctx_ptr, local_cont_ty)
        else {
            return u64::from(TRAP_UNREACHABLE);
        };

        if kind == ResumeOpKind::Resume {
            if payload.len() < args_off + resume_arg_words {
                return u64::from(TRAP_UNREACHABLE);
            }
            let (mut active_child, bound_words) = match store.conts.take_if_suspended(cont_handle) {
                TakeResumeSlot::Suspended(fiber, bound) => (fiber, bound),
                TakeResumeSlot::Start {
                    func_ref,
                    rets_words,
                } => {
                    // Acquire fiber stack BEFORE consuming `cont_handle` when starting a fresh
                    // continuation so `total_stacks` limit failures leave the Store consistent.
                    let fresh_fiber = match acquire_cont_fiber(store, func_ref, rets_words) {
                        Ok(f) => f,
                        Err(err) => return trap_with_error(store, err, caller_ret_rsp),
                    };
                    let slot = store.conts.take(cont_handle).expect("checked live");
                    (fresh_fiber, slot.bound_words)
                }
                TakeResumeSlot::Consumed => {
                    return trap_with_trap(
                        store,
                        Trap::ContinuationAlreadyConsumed,
                        caller_ret_rsp,
                    );
                }
            };
            let arg_slice = &payload[args_off..args_off + resume_arg_words];
            if bound_words.is_empty() {
                active_child.write_xfer_slice(arg_slice);
            } else {
                active_child.write_xfer_two_slices(&bound_words, arg_slice);
            }
            (
                resume_ret_words,
                func_cid,
                store.state.exn_active_ptr,
                active_child,
                ResumeTag::Values,
            )
        } else {
            if !store.conts.is_live(cont_handle) {
                return trap_with_trap(store, Trap::ContinuationAlreadyConsumed, caller_ret_rsp);
            }
            let exn_ptr = match kind {
                ResumeOpKind::ResumeThrow => {
                    let global_exn_tag = (type_or_tag >> 32) as u32;
                    let Some(tag_info) = find_tag_info(store, global_exn_tag).cloned() else {
                        return u64::from(TRAP_UNREACHABLE);
                    };
                    let exn_ptr = store_exn_alloc_impl(
                        std::ptr::addr_of_mut!(store.state),
                        global_exn_tag,
                        tag_info.rec_size,
                    );
                    if exn_ptr.is_null() {
                        return u64::from(TRAP_ALLOC_FAILED);
                    }
                    let mut w = args_off;
                    for &(ty_code, foff, _rk) in &tag_info.fields {
                        let needed = if ty_code == TY_V128 { 2 } else { 1 };
                        if w + needed > payload.len() {
                            return u64::from(TRAP_UNREACHABLE);
                        }
                        unsafe {
                            let dst = exn_ptr.offset(foff as isize);
                            match ty_code {
                                TY_I32 | TY_F32 => dst.cast::<u32>().write(payload[w] as u32),
                                TY_I64 | TY_F64 => dst.cast::<u64>().write(payload[w]),
                                TY_V128 => {
                                    let val =
                                        u128::from(payload[w]) | (u128::from(payload[w + 1]) << 64);
                                    dst.cast::<u128>().write_unaligned(val);
                                }
                                _ => return u64::from(TRAP_UNREACHABLE),
                            }
                        }
                        w += needed;
                    }
                    exn_ptr as u64
                }
                ResumeOpKind::ResumeThrowRef => {
                    if payload.len() < args_off + 1 {
                        return u64::from(TRAP_UNREACHABLE);
                    }
                    let exn_ptr = payload[args_off];
                    if exn_ptr == 0 {
                        return trap_with_trap(store, Trap::NullReference, caller_ret_rsp);
                    }
                    exn_ptr
                }
                ResumeOpKind::Resume => unreachable!(),
            };

            // Per Wasm stack-switching spec, throwing into a freshly created (not yet started)
            // continuation consumes it and immediately throws the exception back out without
            // entering the continuation body.
            let active_child = match store.conts.take_if_suspended(cont_handle) {
                TakeResumeSlot::Suspended(f, _) => f,
                TakeResumeSlot::Start { .. } => {
                    let _ = store.conts.take(cont_handle);
                    store.state.exn_active_ptr = exn_ptr;
                    return u64::from(INTERNAL_EXN_SIGNAL);
                }
                TakeResumeSlot::Consumed => {
                    return trap_with_trap(
                        store,
                        Trap::ContinuationAlreadyConsumed,
                        caller_ret_rsp,
                    );
                }
            };

            (
                resume_ret_words,
                func_cid,
                store.state.exn_active_ptr,
                active_child,
                ResumeTag::Throw(exn_ptr),
            )
        }
    };

    let mut prompt = ActivePrompt {
        parent: current_cont_fiber_for_store(store_ptr)
            .map(|f| unsafe { (*f).parent_prompt })
            .unwrap_or(std::ptr::null()),
        handlers_ptr: unsafe { payload.as_ptr().add(3) },
        handlers_len: n_handlers,
        catch_all_suspend: false,
    };

    loop {
        let prompt_ptr = std::ptr::addr_of!(prompt);
        let exit = match switch_into_child(
            store_ptr,
            active_child.as_mut(),
            next_tag,
            prompt_ptr,
            caller_ret_rsp,
        ) {
            Ok(e) => e,
            Err(err) => {
                abort_cont_fiber(store_ptr, active_child.as_mut());
                drop(active_child);
                let store = unsafe { &mut *store_ptr };
                return trap_with_error(store, err, caller_ret_rsp);
            }
        };

        match exit {
            FiberExitTag::Returned => {
                let rets = active_child.xfer_slice();
                let copy_len = resume_ret_words.min(rets.len());
                if payload.len() < 1 + copy_len {
                    drop(active_child);
                    return u64::from(TRAP_UNREACHABLE);
                }
                if copy_len > 0 {
                    payload[1..1 + copy_len].copy_from_slice(&rets[..copy_len]);
                }
                drop(active_child);
                let store = unsafe { &mut *store_ptr };
                store.state.exn_active_ptr = prev_exn_active;
                return 0;
            }
            FiberExitTag::Exception(exn_ptr) => {
                drop(active_child);
                let store = unsafe { &mut *store_ptr };
                store.state.exn_active_ptr = exn_ptr;
                return u64::from(INTERNAL_EXN_SIGNAL);
            }
            FiberExitTag::Trap { code, backtrace } => {
                drop(active_child);
                let store = unsafe { &mut *store_ptr };
                if let Some(bt) = backtrace
                    && store.pending_trap_backtrace.is_none()
                {
                    store.pending_trap_backtrace = Some(bt);
                }
                return u64::from(code);
            }
            FiberExitTag::Suspend { global_tag_id } => {
                if let Some(hi) = prompt.find_suspend_handler(global_tag_id) {
                    let n = active_child.xfer_len;
                    if payload.len() < 1 + n + 1 {
                        abort_cont_fiber(store_ptr, active_child.as_mut());
                        drop(active_child);
                        return u64::from(TRAP_UNREACHABLE);
                    }
                    if n > 0 {
                        payload[1..1 + n].copy_from_slice(active_child.xfer_slice());
                    }
                    let store = unsafe { &mut *store_ptr };
                    let suspended_cont_cid =
                        resolve_suspended_cont_cid(store, global_tag_id, resume_func_cid);
                    let new_cont_handle = store.conts.insert(ContSlot {
                        cont_cid: suspended_cont_cid,
                        bound_words: Vec::new(),
                        bound_traced_indices: Vec::new(),
                        bound_cont_indices: Vec::new(),
                        bound_func_indices: Vec::new(),
                        bound_exn_indices: Vec::new(),
                        body: ContBody::Suspended(active_child),
                    });
                    payload[1 + n] = new_cont_handle;
                    store.state.exn_active_ptr = prev_exn_active;
                    return ((hi as u64) + 1) << 32;
                }

                // Not handled here: bubble up to enclosing prompt (or trap if outermost).
                let Some(cur_f) = current_cont_fiber_for_store(store_ptr) else {
                    abort_cont_fiber(store_ptr, active_child.as_mut());
                    drop(active_child);
                    let store = unsafe { &mut *store_ptr };
                    return trap_with_trap(store, Trap::UnhandledTag, caller_ret_rsp);
                };
                unsafe { (*cur_f).write_xfer_slice(active_child.xfer_slice()) };
                let child_raw = active_child.as_mut() as *mut ContFiber;
                let msg = suspend_current_cont_fiber(
                    store_ptr,
                    cur_f,
                    caller_ret_rsp,
                    child_raw,
                    FiberExitTag::Suspend { global_tag_id },
                );
                prompt.parent = unsafe { (*cur_f).parent_prompt };
                match msg {
                    ResumeTag::Abort | ResumeTag::None => {
                        abort_cont_fiber(store_ptr, active_child.as_mut());
                        drop(active_child);
                        return u64::from(TRAP_CONT_ABORT);
                    }
                    ResumeTag::Values => {
                        active_child.write_xfer_slice(unsafe { (*cur_f).xfer_slice() });
                        next_tag = ResumeTag::Values;
                    }
                    ResumeTag::Throw(exn_ptr) => {
                        next_tag = ResumeTag::Throw(exn_ptr);
                    }
                }
            }
            FiberExitTag::Switch {
                global_tag_id,
                target_handle,
                out_cont_cid,
            } => {
                if prompt.has_switch_handler(global_tag_id) {
                    let target_fresh = {
                        let store = unsafe { &mut *store_ptr };
                        match store.conts.get(target_handle).map(|s| &s.body) {
                            Some(ContBody::Start {
                                func_ref,
                                rets_words,
                            }) => match acquire_cont_fiber(store, *func_ref, *rets_words) {
                                Ok(f) => Some(f),
                                Err(err) => {
                                    abort_cont_fiber(store_ptr, active_child.as_mut());
                                    drop(active_child);
                                    let store = unsafe { &mut *store_ptr };
                                    return trap_with_error(store, err, caller_ret_rsp);
                                }
                            },
                            Some(ContBody::Suspended(_)) => None,
                            None => {
                                abort_cont_fiber(store_ptr, active_child.as_mut());
                                drop(active_child);
                                let store = unsafe { &mut *store_ptr };
                                return trap_with_trap(
                                    store,
                                    Trap::ContinuationAlreadyConsumed,
                                    caller_ret_rsp,
                                );
                            }
                        }
                    };

                    let target_fiber = {
                        let store = unsafe { &mut *store_ptr };
                        let target_slot = store.conts.take(target_handle).expect("checked live");
                        let mut target_fiber = match (target_slot.body, target_fresh) {
                            (ContBody::Start { .. }, Some(f)) => f,
                            (ContBody::Suspended(f), None) => f,
                            _ => unreachable!("target cont body changed between check and take"),
                        };
                        target_fiber.write_xfer_two_slices(
                            &target_slot.bound_words,
                            active_child.xfer_slice(),
                        );
                        let k_self = store.conts.insert(ContSlot {
                            cont_cid: out_cont_cid,
                            bound_words: Vec::new(),
                            bound_traced_indices: Vec::new(),
                            bound_cont_indices: Vec::new(),
                            bound_func_indices: Vec::new(),
                            bound_exn_indices: Vec::new(),
                            body: ContBody::Suspended(active_child),
                        });
                        target_fiber.push_xfer(k_self);
                        target_fiber
                    };

                    active_child = target_fiber;
                    next_tag = ResumeTag::Values;
                    continue;
                }

                // Not handled here: bubble `switch` up to enclosing prompt!
                let Some(cur_f) = current_cont_fiber_for_store(store_ptr) else {
                    abort_cont_fiber(store_ptr, active_child.as_mut());
                    drop(active_child);
                    let store = unsafe { &mut *store_ptr };
                    return trap_with_trap(store, Trap::UnhandledTag, caller_ret_rsp);
                };
                unsafe { (*cur_f).write_xfer_slice(active_child.xfer_slice()) };
                let child_raw = active_child.as_mut() as *mut ContFiber;
                let msg = suspend_current_cont_fiber(
                    store_ptr,
                    cur_f,
                    caller_ret_rsp,
                    child_raw,
                    FiberExitTag::Switch {
                        global_tag_id,
                        target_handle,
                        out_cont_cid,
                    },
                );
                prompt.parent = unsafe { (*cur_f).parent_prompt };
                match msg {
                    ResumeTag::Abort | ResumeTag::None => {
                        abort_cont_fiber(store_ptr, active_child.as_mut());
                        drop(active_child);
                        return u64::from(TRAP_CONT_ABORT);
                    }
                    ResumeTag::Values => {
                        active_child.write_xfer_slice(unsafe { (*cur_f).xfer_slice() });
                        next_tag = ResumeTag::Values;
                    }
                    ResumeTag::Throw(exn_ptr) => {
                        next_tag = ResumeTag::Throw(exn_ptr);
                    }
                }
            }
            FiberExitTag::None => unreachable!("continuation fiber must set exit_tag"),
        }
    }
}

fn handle_cont_suspend(
    store_ptr: *mut StoreInner,
    global_tag_id: u32,
    payload: &mut [u64],
    caller_ret_rsp: u64,
) -> u64 {
    let (cur_fiber, result_words) = {
        let store = unsafe { &mut *store_ptr };
        let Some(cur_fiber) = current_cont_fiber_for_store(store_ptr) else {
            return trap_with_trap(store, Trap::UnhandledTag, caller_ret_rsp);
        };
        let parent_prompt = unsafe { (*cur_fiber).parent_prompt };
        if !any_prompt_handles_suspend(parent_prompt, global_tag_id) {
            return trap_with_trap(store, Trap::UnhandledTag, caller_ret_rsp);
        }

        let Some((_, param_words, result_words)) = resolve_suspend_tag_words(store, global_tag_id)
        else {
            return u64::from(TRAP_UNREACHABLE);
        };
        if payload.len() < 1 + param_words || payload.len() < 1 + result_words {
            return u64::from(TRAP_UNREACHABLE);
        }

        unsafe { (*cur_fiber).write_xfer_slice(&payload[1..1 + param_words]) };
        (cur_fiber, result_words)
    };

    let msg = suspend_current_cont_fiber(
        store_ptr,
        cur_fiber,
        caller_ret_rsp,
        std::ptr::null_mut(),
        FiberExitTag::Suspend { global_tag_id },
    );
    match msg {
        ResumeTag::Values => {
            let words = unsafe { (*cur_fiber).xfer_slice() };
            let copy_len = result_words.min(words.len());
            if copy_len > 0 {
                payload[1..1 + copy_len].copy_from_slice(&words[..copy_len]);
            }
            0
        }
        ResumeTag::Throw(exn_ptr) => {
            let store = unsafe { &mut *store_ptr };
            store.state.exn_active_ptr = exn_ptr;
            u64::from(INTERNAL_EXN_SIGNAL)
        }
        ResumeTag::Abort | ResumeTag::None => u64::from(TRAP_CONT_ABORT),
    }
}

fn handle_cont_switch(
    store_ptr: *mut StoreInner,
    ctx_ptr: *mut u8,
    type_or_tag: u64,
    payload: &mut [u64],
    caller_ret_rsp: u64,
) -> u64 {
    if payload.len() < 2 {
        return u64::from(TRAP_UNREACHABLE);
    }
    let local_cont_ty = type_or_tag as u32;
    let global_tag_id = (type_or_tag >> 32) as u32;
    let target_handle = payload[1];

    let (cur_fiber, out_cont_cid, out_words) = {
        let store = unsafe { &mut *store_ptr };
        if target_handle == 0 {
            return trap_with_trap(store, Trap::NullReference, caller_ret_rsp);
        }
        if !store.conts.is_live(target_handle) {
            return trap_with_trap(store, Trap::ContinuationAlreadyConsumed, caller_ret_rsp);
        }
        let Some(cur_fiber) = current_cont_fiber_for_store(store_ptr) else {
            return trap_with_trap(store, Trap::UnhandledTag, caller_ret_rsp);
        };
        let parent_prompt = unsafe { (*cur_fiber).parent_prompt };
        if !any_prompt_handles_switch(parent_prompt, global_tag_id) {
            return trap_with_trap(store, Trap::UnhandledTag, caller_ret_rsp);
        }

        let Some(cont_cid) = resolve_local_type_to_global(store, ctx_ptr, local_cont_ty) else {
            return u64::from(TRAP_UNREACHABLE);
        };
        let Some(func_cid) = cont_func_cid(&store.types_snapshot, cont_cid) else {
            return u64::from(TRAP_UNREACHABLE);
        };
        let Some((ft_params, _)) = func_params_results(&store.types_snapshot, func_cid) else {
            return u64::from(TRAP_UNREACHABLE);
        };
        let Some((last_param, prefix_params)) = ft_params.split_last() else {
            return u64::from(TRAP_UNREACHABLE);
        };
        let out_cont_cid = match last_param {
            WValType::Ref(rt) => match rt.heap {
                WHeapType::Defined(t) | WHeapType::ExactDefined(t) => t.0,
                _ => return u64::from(TRAP_UNREACHABLE),
            },
            _ => return u64::from(TRAP_UNREACHABLE),
        };
        let Some(peer_fcid) = cont_func_cid(&store.types_snapshot, out_cont_cid) else {
            return u64::from(TRAP_UNREACHABLE);
        };
        let Some((peer_params, _)) = func_params_results(&store.types_snapshot, peer_fcid) else {
            return u64::from(TRAP_UNREACHABLE);
        };
        let arg_words = val_types_words(prefix_params);
        let out_words = val_types_words(peer_params);
        if payload.len() < 2 + arg_words || payload.len() < 1 + out_words {
            return u64::from(TRAP_UNREACHABLE);
        }

        unsafe { (*cur_fiber).write_xfer_slice(&payload[2..2 + arg_words]) };
        (cur_fiber, out_cont_cid, out_words)
    };

    let msg = suspend_current_cont_fiber(
        store_ptr,
        cur_fiber,
        caller_ret_rsp,
        std::ptr::null_mut(),
        FiberExitTag::Switch {
            global_tag_id,
            target_handle,
            out_cont_cid,
        },
    );
    match msg {
        ResumeTag::Values => {
            let words = unsafe { (*cur_fiber).xfer_slice() };
            let copy_len = out_words.min(words.len());
            if copy_len > 0 {
                payload[1..1 + copy_len].copy_from_slice(&words[..copy_len]);
            }
            0
        }
        ResumeTag::Throw(exn_ptr) => {
            let store = unsafe { &mut *store_ptr };
            store.state.exn_active_ptr = exn_ptr;
            u64::from(INTERNAL_EXN_SIGNAL)
        }
        ResumeTag::Abort | ResumeTag::None => u64::from(TRAP_CONT_ABORT),
    }
}

// =========================================================================
// Host-Captured `suspend` / `resume` API (`RunOutcome` & `HostSuspension`)
// =========================================================================

/// Outcome of invoking a WebAssembly function with host-captured `stack-switching` support
/// ([`crate::TypedFunc::call_resumable`], [`crate::TypedFunc::call_resumable_tags`],
/// [`crate::Func::call_resumable`], [`crate::Func::call_resumable_tags`]).
pub enum RunOutcome<R> {
    /// Guest execution completed normally and returned `R`.
    Returned(R),
    /// Guest execution suspended via `suspend` on a host-handled tag, returning a one-shot
    /// [`HostSuspension`] that can be inspected, resumed, aborted, or converted into a Wasm
    /// [`crate::ContRef`].
    Suspended(HostSuspension<R>),
}

impl<R> RunOutcome<R> {
    /// Returns `true` if execution returned normally.
    #[inline]
    pub fn is_returned(&self) -> bool {
        matches!(self, Self::Returned(_))
    }

    /// Returns `true` if execution suspended to the host.
    #[inline]
    pub fn is_suspended(&self) -> bool {
        matches!(self, Self::Suspended(_))
    }

    /// Consumes the outcome and returns `Some(R)` if it completed normally.
    #[inline]
    pub fn into_returned(self) -> Option<R> {
        match self {
            Self::Returned(v) => Some(v),
            Self::Suspended(_) => None,
        }
    }

    /// Consumes the outcome and returns `Some(HostSuspension<R>)` if it suspended.
    #[inline]
    pub fn into_suspended(self) -> Option<HostSuspension<R>> {
        match self {
            Self::Suspended(s) => Some(s),
            Self::Returned(_) => None,
        }
    }
}

impl<R: std::fmt::Debug> std::fmt::Debug for RunOutcome<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Returned(r) => f.debug_tuple("Returned").field(r).finish(),
            Self::Suspended(s) => f.debug_tuple("Suspended").field(s).finish(),
        }
    }
}

/// One-shot host handle to a WebAssembly `stack-switching` fiber suspended via `suspend` onto a
/// host root prompt.
///
/// Does not borrow `&mut Store`, allowing the host to run GC, mutate Store state, or park multiple
/// concurrent suspensions on the same `Store` (cooperative host scheduling). While alive, the
/// underlying continuation fiber is pinned against `Store::gc()` reclamation and all WasmGC roots
/// on its suspended stack are traced and relocated automatically. Dropping a `HostSuspension`
/// without resuming releases its GC pin so the fiber is reclaimed on the next `Store::gc()`,
/// snapshot attempt, or `Store::drop` (or call [`HostSuspension::abort`] for immediate stack
/// release).
pub struct HostSuspension<R> {
    store_id: u64,
    cont_handle: u64,
    cont_cid: u32,
    root_func_cid: u32,
    tag: crate::instance::Tag,
    global_tag_id: u32,
    payload: Vec<crate::gc::Val>,
    prompt_tags: Option<Vec<u32>>,
    decode_results: fn(&mut StoreInner, &[WValType], &[u64]) -> Result<R>,
    result_types: Arc<[WValType]>,
    main_pin: HostContPinGuard,
    _payload_cont_pins: Vec<HostContPinGuard>,
}

impl<R> std::fmt::Debug for HostSuspension<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostSuspension")
            .field("store_id", &self.store_id)
            .field("tag", &self.tag)
            .field("payload_len", &self.payload.len())
            .finish()
    }
}

impl<R> HostSuspension<R> {
    /// Returns the WebAssembly [`crate::Tag`] on which guest execution suspended.
    #[inline]
    pub fn tag(&self) -> crate::instance::Tag {
        self.tag
    }

    /// Returns the decoded payload values passed to `suspend`.
    #[inline]
    pub fn payload(&self) -> &[crate::gc::Val] {
        &self.payload
    }

    /// Transfers one-shot ownership of the suspended fiber into a Wasm [`crate::ContRef`] handle
    /// that can be passed back into guest code (e.g. to `resume` from Wasm).
    pub fn into_cont_ref(
        mut self,
        mut store: impl crate::store::AsContextMut,
    ) -> Result<crate::gc::ContRef> {
        let inner = store.as_store_inner_mut();
        if inner.id != self.store_id {
            return Err(Error::msg(
                "HostSuspension::into_cont_ref called on wrong Store",
            ));
        }
        self.main_pin.disarm();
        inner.conts.unpin_host_cont_now(self.cont_handle);
        Ok(crate::gc::ContRef {
            store_id: self.store_id,
            handle: self.cont_handle,
            cont_cid: self.cont_cid,
        })
    }

    /// Immediately aborts and cooperatively unwinds the suspended continuation fiber, returning
    /// its guarded stack to `EnginePool` right away.
    pub fn abort(mut self, mut store: impl crate::store::AsContextMut) -> Result<()> {
        let inner = store.as_store_inner_mut();
        if inner.id != self.store_id {
            return Err(Error::msg("HostSuspension::abort called on wrong Store"));
        }
        self.main_pin.disarm();
        inner.conts.unpin_host_cont_now(self.cont_handle);
        let store_ptr = inner as *mut StoreInner;
        if let Some(slot) = inner.conts.take(self.cont_handle)
            && let ContBody::Suspended(mut fiber) = slot.body
        {
            abort_cont_fiber(store_ptr, fiber.as_mut());
            drop(fiber);
        }
        Ok(())
    }

    /// Resumes the suspended continuation with `values` matching the suspended tag's result types.
    pub fn resume(
        mut self,
        mut store: impl crate::store::AsContextMut,
        values: &[crate::gc::Val],
    ) -> Result<RunOutcome<R>> {
        let inner = store.as_store_inner_mut();
        if inner.id != self.store_id {
            return Err(Error::msg("HostSuspension::resume called on wrong Store"));
        }
        let encoded = match encode_tag_resume_values(inner, self.global_tag_id, values) {
            Ok(words) => words,
            Err(err) => {
                // Consume and unwind the fiber deterministically since `self` was moved in.
                self.disarm_and_abort_on_store(inner);
                return Err(err);
            }
        };
        let Some(mut fiber) = self.take_fiber_on_store(inner) else {
            return Err(Error::from(Trap::ContinuationAlreadyConsumed));
        };
        fiber.write_xfer_slice(&encoded);
        drive_host_resumable_fiber(
            inner,
            fiber,
            ResumeTag::Values,
            self.root_func_cid,
            self.prompt_tags,
            self.decode_results,
            self.result_types,
        )
    }

    /// Resumes the suspended continuation by throwing a newly allocated Wasm exception of `tag`
    /// carrying `fields`.
    pub fn resume_throw(
        mut self,
        mut store: impl crate::store::AsContextMut,
        tag: &crate::instance::Tag,
        fields: &[crate::gc::Val],
    ) -> Result<RunOutcome<R>> {
        let inner_id = store.as_store_inner().id;
        if inner_id != self.store_id {
            return Err(Error::msg(
                "HostSuspension::resume_throw called on wrong Store",
            ));
        }
        if tag.store_id != self.store_id {
            self.disarm_and_abort_on_store(store.as_store_inner_mut());
            return Err(Error::msg(
                "HostSuspension::resume_throw tag belongs to another Store",
            ));
        }
        let tag_ty = tag.ty(&store);
        let exn_ty = match crate::types::ExnType::from_tag_type(&tag_ty) {
            Ok(t) => t,
            Err(err) => {
                self.disarm_and_abort_on_store(store.as_store_inner_mut());
                return Err(err);
            }
        };
        let pre = crate::gc::ExnRefPre::new(&store, exn_ty);
        let exn = match crate::gc::ExnRef::new(&mut store, &pre, tag, fields) {
            Ok(e) => e,
            Err(err) => {
                self.disarm_and_abort_on_store(store.as_store_inner_mut());
                return Err(err);
            }
        };
        let inner = store.as_store_inner_mut();
        let exn_ptr = match exn.read_abi_word(inner) {
            Ok(p) if p != 0 => p,
            Ok(_) => {
                self.disarm_and_abort_on_store(inner);
                return Err(Error::from(Trap::NullReference));
            }
            Err(err) => {
                self.disarm_and_abort_on_store(inner);
                return Err(err);
            }
        };
        let Some(fiber) = self.take_fiber_on_store(inner) else {
            return Err(Error::from(Trap::ContinuationAlreadyConsumed));
        };
        drive_host_resumable_fiber(
            inner,
            fiber,
            ResumeTag::Throw(exn_ptr),
            self.root_func_cid,
            self.prompt_tags,
            self.decode_results,
            self.result_types,
        )
    }

    /// Resumes the suspended continuation by throwing an existing Wasm exception reference.
    pub fn resume_throw_ref<E: crate::gc::RootedRef<crate::gc::ExnRef>>(
        mut self,
        mut store: impl crate::store::AsContextMut,
        exn: &E,
    ) -> Result<RunOutcome<R>> {
        let inner = store.as_store_inner_mut();
        if inner.id != self.store_id {
            return Err(Error::msg(
                "HostSuspension::resume_throw_ref called on wrong Store",
            ));
        }
        let (exn_store_id, slot, gen_id) = exn.root_handle();
        if exn_store_id != inner.id {
            self.disarm_and_abort_on_store(inner);
            return Err(Error::msg(
                "HostSuspension::resume_throw_ref exception belongs to another Store",
            ));
        }
        let exn_ptr = match inner.gc.read_host_root(slot, gen_id) {
            Ok(p) if p != 0 => p,
            Ok(_) => {
                self.disarm_and_abort_on_store(inner);
                return Err(Error::from(Trap::NullReference));
            }
            Err(err) => {
                self.disarm_and_abort_on_store(inner);
                return Err(err);
            }
        };
        let Some(fiber) = self.take_fiber_on_store(inner) else {
            return Err(Error::from(Trap::ContinuationAlreadyConsumed));
        };
        drive_host_resumable_fiber(
            inner,
            fiber,
            ResumeTag::Throw(exn_ptr),
            self.root_func_cid,
            self.prompt_tags,
            self.decode_results,
            self.result_types,
        )
    }

    fn take_fiber_on_store(&mut self, inner: &mut StoreInner) -> Option<Box<ContFiber>> {
        self.main_pin.disarm();
        inner.conts.unpin_host_cont_now(self.cont_handle);
        match inner.conts.take_if_suspended(self.cont_handle) {
            TakeResumeSlot::Suspended(fiber, _bound) => Some(fiber),
            TakeResumeSlot::Start { .. } | TakeResumeSlot::Consumed => None,
        }
    }

    fn disarm_and_abort_on_store(&mut self, inner: &mut StoreInner) {
        if let Some(mut fiber) = self.take_fiber_on_store(inner) {
            let store_ptr = inner as *mut StoreInner;
            abort_cont_fiber(store_ptr, fiber.as_mut());
            drop(fiber);
        }
    }
}

fn encode_tag_resume_values(
    store: &StoreInner,
    global_tag_id: u32,
    values: &[crate::gc::Val],
) -> Result<WordBuf> {
    let tag_info = find_tag_info(store, global_tag_id)
        .ok_or_else(|| Error::msg("suspended tag no longer registered in Store"))?;
    let tag_fcid = tag_info.ty.ty().canon_id;
    let (_, tag_results) = func_params_results(&store.types_snapshot, tag_fcid)
        .ok_or_else(|| Error::msg("suspended tag missing canonical function type"))?;
    if values.len() != tag_results.len() {
        return Err(Error::msg(format!(
            "HostSuspension::resume arity mismatch: expected {} value(s), got {}",
            tag_results.len(),
            values.len()
        )));
    }
    let mut words = WordBuf::zeroed(val_types_words(tag_results));
    let mut cursor = 0usize;
    for (val, &vt) in values.iter().zip(tag_results) {
        let [lo, hi] = (*val).encode(store, vt)?;
        words[cursor] = lo;
        cursor += 1;
        if vt == WValType::V128 {
            words[cursor] = hi;
            cursor += 1;
        }
    }
    Ok(words)
}

/// Resolves an optional slice of host-caught [`crate::Tag`] handles into their `global_tag_id`s.
pub(crate) fn resolve_host_prompt_tags(
    store: &StoreInner,
    tags: Option<&[crate::instance::Tag]>,
) -> Result<Option<Vec<u32>>> {
    let Some(tags) = tags else {
        return Ok(None);
    };
    let mut out = Vec::with_capacity(tags.len());
    for tag in tags {
        if tag.store_id != store.id {
            return Err(Error::msg(
                "call_resumable_tags: Tag belongs to another Store",
            ));
        }
        let info = store
            .tags
            .get(tag.index)
            .ok_or_else(|| Error::msg("call_resumable_tags: invalid Tag handle"))?;
        out.push(info.global_tag_id);
    }
    Ok(Some(out))
}

/// Entry point driving a Wasm function on a managed root `ContFiber` under a host `ActivePrompt`,
/// returning either [`RunOutcome::Returned`] or [`RunOutcome::Suspended`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_resumable_host_call<R>(
    inner: &mut StoreInner,
    fr: StoreFuncRef,
    args: &[u64],
    rets_words: usize,
    prompt_tags: Option<Vec<u32>>,
    decode_results: fn(&mut StoreInner, &[WValType], &[u64]) -> Result<R>,
    result_types: Arc<[WValType]>,
) -> Result<RunOutcome<R>> {
    // Direct Rust host functions cannot Wasm-suspend across `ContBoundaryGuard`; fast-path sync.
    if fr.host_func_id != u32::MAX {
        let mut rets = vec![0u64; rets_words];
        crate::instance::invoke_store_func_sync(inner, fr, None, args, &mut rets)?;
        let out = decode_results(inner, &result_types, &rets)?;
        return Ok(RunOutcome::Returned(out));
    }

    let mut fiber = acquire_cont_fiber(inner, fr, rets_words)?;
    fiber.write_xfer_slice(args);
    drive_host_resumable_fiber(
        inner,
        fiber,
        ResumeTag::Values,
        fr.canon_type_id,
        prompt_tags,
        decode_results,
        result_types,
    )
}

#[allow(clippy::too_many_arguments)]
fn drive_host_resumable_fiber<R>(
    inner: &mut StoreInner,
    mut active_child: Box<ContFiber>,
    msg_tag: ResumeTag,
    root_func_cid: u32,
    prompt_tags: Option<Vec<u32>>,
    decode_results: fn(&mut StoreInner, &[WValType], &[u64]) -> Result<R>,
    result_types: Arc<[WValType]>,
) -> Result<RunOutcome<R>> {
    inner.check_entry_epoch()?;
    inner.sync_type_descs();
    inner.sync_pinned_code_ranges();
    inner.state.last_trap_code = 0;
    inner.pending_trap_backtrace = None;

    let prev_fuel = inner.enter_guest_fuel();
    let prev_exn = inner.state.exn_active_ptr;
    inner.state.exn_active_ptr = 0;

    // Preserve host PKRU across the fiber switch, and re-enter guest PKRU when resuming a
    // previously suspended fiber whose `PkeyGuestGuard` is already live on its stack.
    let saved_host_pkru = if crate::mpk::any_pool_created() {
        let host_pkru = unsafe { crate::mpk::read_pkru() };
        active_child.ctrl.host_pkru = host_pkru;
        if active_child.is_suspended
            && let Some(pkey) = inner.mpk_pkey()
        {
            unsafe { crate::mpk::write_pkru(crate::mpk::guest_pkru_for_pkey(pkey)) };
        }
        Some(host_pkru)
    } else {
        None
    };

    // Build `[global_tag_id, 0]` handler pairs when filtering to specific host-handled tags.
    let handler_pairs: Vec<u64> = match &prompt_tags {
        Some(tags) => {
            let mut pairs = Vec::with_capacity(tags.len() * 2);
            for &gid in tags {
                pairs.push(u64::from(gid));
                pairs.push(0);
            }
            pairs
        }
        None => Vec::new(),
    };
    let prompt = ActivePrompt {
        parent: std::ptr::null(),
        handlers_ptr: if handler_pairs.is_empty() {
            std::ptr::null()
        } else {
            handler_pairs.as_ptr()
        },
        handlers_len: handler_pairs.len() / 2,
        catch_all_suspend: prompt_tags.is_none(),
    };

    let store_ptr = inner as *mut StoreInner;
    let prompt_ptr = std::ptr::addr_of!(prompt);
    let switch_res = switch_into_child(store_ptr, active_child.as_mut(), msg_tag, prompt_ptr, 0);

    if let Some(host_pkru) = saved_host_pkru {
        unsafe { crate::mpk::write_pkru(host_pkru) };
    }

    let inner = unsafe { &mut *store_ptr };
    inner.state.exn_active_ptr = prev_exn;
    if inner.fast_entry_flags != 0 {
        inner.exit_guest_fuel(prev_fuel);
    }

    let exit = match switch_res {
        Ok(e) => e,
        Err(err) => {
            abort_cont_fiber(store_ptr, active_child.as_mut());
            drop(active_child);
            return Err(err);
        }
    };

    match exit {
        FiberExitTag::Returned => {
            let rets_slice = active_child.xfer_slice();
            let decoded = decode_results(inner, &result_types, rets_slice);
            drop(active_child);
            Ok(RunOutcome::Returned(decoded?))
        }
        FiberExitTag::Suspend { global_tag_id, .. } => {
            let Some((tag_idx, tag_fcid)) = inner
                .tags
                .iter()
                .enumerate()
                .find(|(_, ti)| ti.global_tag_id == global_tag_id)
                .map(|(i, ti)| (i, ti.ty.ty().canon_id))
            else {
                abort_cont_fiber(store_ptr, active_child.as_mut());
                drop(active_child);
                return Err(Error::from(Trap::UnhandledTag));
            };
            let param_types: Vec<WValType> = func_params_results(&inner.types_snapshot, tag_fcid)
                .map(|(p, _)| p.to_vec())
                .unwrap_or_default();
            let raw_words: WordBuf = WordBuf::from_slice(active_child.xfer_slice());
            let mut payload = Vec::with_capacity(param_types.len());
            let mut cursor = 0usize;
            for &vt in &param_types {
                let n = val_type_words(vt);
                match crate::gc::Val::from_abi_words(inner, vt, &raw_words[cursor..cursor + n]) {
                    Ok(v) => payload.push(v),
                    Err(err) => {
                        abort_cont_fiber(store_ptr, active_child.as_mut());
                        drop(active_child);
                        return Err(err);
                    }
                }
                cursor += n;
            }
            let cont_cid = resolve_suspended_cont_cid(inner, global_tag_id, root_func_cid);
            let cont_handle = inner.conts.insert(ContSlot {
                cont_cid,
                body: ContBody::Suspended(active_child),
                bound_words: Vec::new(),
                bound_traced_indices: Vec::new(),
                bound_cont_indices: Vec::new(),
                bound_exn_indices: Vec::new(),
                bound_func_indices: Vec::new(),
            });
            let main_pin = inner.conts.pin_host_cont(cont_handle);
            let mut payload_cont_pins = Vec::new();
            for val in &payload {
                if let crate::gc::Val::ContRef(Some(cr)) = val {
                    payload_cont_pins.push(inner.conts.pin_host_cont(cr.handle));
                }
            }
            let tag = crate::instance::Tag {
                store_id: inner.id,
                index: tag_idx,
            };
            Ok(RunOutcome::Suspended(HostSuspension {
                store_id: inner.id,
                cont_handle,
                cont_cid,
                root_func_cid,
                tag,
                global_tag_id,
                payload,
                prompt_tags,
                decode_results,
                result_types,
                main_pin,
                _payload_cont_pins: payload_cont_pins,
            }))
        }
        FiberExitTag::Switch { target_handle, .. } => {
            abort_cont_fiber(store_ptr, active_child.as_mut());
            drop(active_child);
            if let Some(slot) = inner.conts.take(target_handle)
                && let ContBody::Suspended(mut target_fiber) = slot.body
            {
                abort_cont_fiber(store_ptr, target_fiber.as_mut());
                drop(target_fiber);
            }
            Err(Error::from(Trap::UnhandledTag))
        }
        FiberExitTag::Exception(exn_ptr) => {
            drop(active_child);
            inner.pending_exn_ptr = Some(exn_ptr);
            Err(Error::new(ThrownExnSignal { exn_ptr }))
        }
        FiberExitTag::Trap { code, backtrace } => {
            drop(active_child);
            if code == TRAP_HOST_PANIC {
                if let Some(payload) = inner.pending_host_panic.take() {
                    std::panic::resume_unwind(payload);
                }
                panic!("host callback panicked across Wasm boundary");
            }
            if code == TRAP_HOST_STORED_ERROR {
                return Err(inner
                    .pending_host_error
                    .take()
                    .unwrap_or_else(|| Error::msg("host callback failed")));
            }
            let trap_err = Error::from(Trap::from_x64_code(code));
            if let Some(bt) = backtrace {
                Err(trap_err.with_wasm_backtrace(bt))
            } else {
                Err(trap_err)
            }
        }
        FiberExitTag::None => {
            drop(active_child);
            Err(Error::msg("continuation fiber exited without outcome"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_slot(cid: u32) -> ContSlot {
        ContSlot {
            cont_cid: cid,
            bound_words: Vec::new(),
            bound_traced_indices: Vec::new(),
            bound_cont_indices: Vec::new(),
            bound_func_indices: Vec::new(),
            bound_exn_indices: Vec::new(),
            body: ContBody::Start {
                func_ref: StoreFuncRef {
                    code_ptr: std::ptr::null(),
                    ctx_ptr: std::ptr::null_mut(),
                    canon_type_id: 0,
                    host_func_id: u32::MAX,
                },
                rets_words: 0,
            },
        }
    }

    #[test]
    fn inline_buf_stays_inline_up_to_cap_and_spills_to_heap_cleanly() {
        let mut buf: InlineBuf<u64, 4> = InlineBuf::new();
        for i in 0..4u64 {
            buf.push(i + 10);
        }
        assert!(matches!(buf, InlineBuf::Inline { len: 4, .. }));
        assert_eq!(&*buf, &[10, 11, 12, 13]);

        // Pushing a 5th element spills seamlessly to Heap without losing earlier items.
        buf.push(14);
        assert!(matches!(buf, InlineBuf::Heap(_)));
        assert_eq!(&*buf, &[10, 11, 12, 13, 14]);

        let inline_pair: InlineBuf<u64, 4> = InlineBuf::from_two_slices(&[1, 2], &[3, 4]);
        assert!(matches!(inline_pair, InlineBuf::Inline { len: 4, .. }));
        assert_eq!(&*inline_pair, &[1, 2, 3, 4]);

        let heap_pair: InlineBuf<u64, 4> = InlineBuf::from_two_slices(&[1, 2, 3], &[4, 5]);
        assert!(matches!(heap_pair, InlineBuf::Heap(_)));
        assert_eq!(&*heap_pair, &[1, 2, 3, 4, 5]);

        let mut ext: InlineBuf<u64, 4> = InlineBuf::from_slice(&[7, 8]);
        assert!(matches!(ext, InlineBuf::Inline { len: 2, .. }));
        ext.extend_from_slice(&[9, 10, 11]);
        assert!(matches!(ext, InlineBuf::Heap(_)));
        assert_eq!(&*ext, &[7, 8, 9, 10, 11]);
    }

    #[test]
    fn cont_arena_retires_slot_at_u32_max_generation_instead_of_wrapping() {
        let mut arena = ContArena::new();
        let h1 = arena.insert(dummy_slot(7));
        assert_eq!(h1, ContArena::encode_handle(0, 1));
        assert!(arena.is_live(h1));

        // Simulate a heavily recycled slot reaching generation `u32::MAX`.
        arena.slots[0].generation = u32::MAX;
        let max_handle = ContArena::encode_handle(0, u32::MAX);
        assert!(arena.is_live(max_handle));
        assert!(!arena.is_live(h1));

        // Consuming the `u32::MAX` slot must retire it (never pushing back to `free_indices`).
        let taken = arena.take(max_handle);
        assert!(taken.is_some());
        assert!(!arena.is_live(max_handle));
        assert!(arena.free_indices.is_empty());
        assert_eq!(arena.cont_type_of_including_consumed(max_handle), Some(7));

        // Next allocation MUST open a fresh slot (index 1), never resurrecting generation 1 on slot 0.
        let h_next = arena.insert(dummy_slot(9));
        assert_eq!(h_next, ContArena::encode_handle(1, 1));
        assert!(arena.is_live(h_next));
        assert!(!arena.is_live(h1));
        assert!(!arena.is_live(max_handle));
    }
}
