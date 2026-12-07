//! `Store<T>`, `StoreContext`, `StoreContextMut`, `AsContext`, `AsContextMut`,
//! `StoreLimits`, `StoreLimitsBuilder`, and C-ABI runtime callbacks invoked by `StoreCdylib`.

use std::fmt;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use wtime_aot::x64::module::GcRefFamily;
use wtime_aot::x64::{INTERNAL_EXN_SIGNAL, TRAP_ALLOC_FAILED};

use crate::abi::{
    HostFuncCtx, StoreFuncRef, StoreMemDesc, StoreState, StoreTableDesc, TRAP_HOST_PANIC,
    TRAP_HOST_STORED_ERROR,
};
use crate::config::{
    Engine, PoolInstanceGuard, PoolStoreGuard, PoolTableGuard, RegisteredCodeRange,
};
use crate::error::{Error, FrameInfo, Result, WasmBacktrace};
use crate::gc::{ExnRef, GcHeap, Rooted, StoreExnBox, collect_store_gc, incremental_mark_step};
use crate::memory::{PrivateMemoryData, SharedMemory, SharedMemoryInner};
use crate::module::Module;
use crate::signal::InterruptHandle;
use crate::types::{CanonTypeInfo, FuncType, GlobalType, TableType, TagType, ValType};

static NEXT_STORE_ID: AtomicU64 = AtomicU64::new(1);

/// Resource limits for a `Store` (`StoreLimits` / `StoreLimitsBuilder`).
#[derive(Clone, Debug)]
pub struct StoreLimits {
    pub(crate) linear_memory_budget: Option<crate::LinearMemoryBudget>,
    pub(crate) memory_size: usize,
    pub(crate) table_elements: usize,
    pub(crate) instances: usize,
    pub(crate) tables: usize,
    pub(crate) memories: usize,
}

impl Default for StoreLimits {
    fn default() -> Self {
        Self {
            linear_memory_budget: None,
            memory_size: usize::MAX,
            table_elements: 10_000_000,
            instances: 10_000,
            tables: 10_000,
            memories: 10_000,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct StoreLimitsBuilder {
    limits: StoreLimits,
}

impl StoreLimitsBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn memory_size(mut self, bytes: usize) -> Self {
        self.limits.memory_size = bytes;
        self
    }

    /// Charge new private and shared memory backings to this aggregate byte budget.
    /// Set it before creating memories. Existing imports retain their owner's budget.
    pub fn linear_memory_budget(mut self, budget: crate::LinearMemoryBudget) -> Self {
        self.limits.linear_memory_budget = Some(budget);
        self
    }

    pub fn table_elements(mut self, count: usize) -> Self {
        self.limits.table_elements = count;
        self
    }

    pub fn instances(mut self, count: usize) -> Self {
        self.limits.instances = count;
        self
    }

    pub fn tables(mut self, count: usize) -> Self {
        self.limits.tables = count;
        self
    }

    pub fn memories(mut self, count: usize) -> Self {
        self.limits.memories = count;
        self
    }

    pub fn trap_on_grow_failure(self, _trap: bool) -> Self {
        self
    }

    pub fn build(self) -> StoreLimits {
        self.limits
    }
}

/// Internal sentinel error carrying a host-thrown Wasm exception (`store.throw(exn)`).
#[derive(Debug)]
pub(crate) struct ThrownExnSignal {
    pub(crate) exn_ptr: u64,
}

impl fmt::Display for ThrownExnSignal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "uncaught wasm exception (0x{:x})", self.exn_ptr)
    }
}

impl std::error::Error for ThrownExnSignal {}

/// Type-erased host callback stored inside `StoreInner::host_funcs`.
#[doc(hidden)]
pub type ErasedHostCallback =
    Arc<dyn Fn(*mut StoreInner, *mut (), *const u64, *mut u64) -> Result<()> + Send + Sync>;

const NO_INSTANCE: u32 = u32::MAX;

#[derive(Clone, Copy)]
pub(crate) enum ActiveCaller {
    None,
    Resolved(u32),
    Unresolved { gc_stack_chain: usize, entry: u32 },
}

pub(crate) struct HostFuncEntry {
    pub(crate) ty: FuncType,
    pub(crate) cb: ErasedHostCallback,
    pub(crate) _host_ctx: Box<HostFuncCtx>,
    pub(crate) func_ref: Box<StoreFuncRef>,
}

pub(crate) struct StandaloneGlobalData {
    pub(crate) _ty: GlobalType,
    pub(crate) cell: Box<[u64; 2]>,
    pub(crate) is_traced: bool,
}

pub(crate) struct DynamicTableData {
    pub(crate) ty: TableType,
    pub(crate) desc: Box<StoreTableDesc>,
    pub(crate) storage: Vec<u64>,
    pub(crate) is_traced: bool,
    /// True once any Wasm instance owns or imports this table (Wasm `table.set`/`fill`/`copy`
    /// writes directly to `desc.ptr` without a host write barrier).
    pub(crate) wasm_accessible: bool,
    /// Conservative Minor-GC dirty flag for host-only traced tables.
    pub(crate) may_have_young: bool,
    pub(crate) _ref_family: GcRefFamily,
    pub(crate) _pool_guard: Option<PoolTableGuard>,
}

impl DynamicTableData {
    pub(crate) fn new(
        ty: TableType,
        init_word: u64,
        ref_family: GcRefFamily,
        max_elements: usize,
        pool_guard: Option<PoolTableGuard>,
    ) -> Result<Self> {
        let min =
            u32::try_from(ty.minimum()).map_err(|_| Error::msg("table minimum exceeds u32"))?;
        if min as usize > max_elements {
            return Err(Error::msg("table minimum exceeds StoreLimits"));
        }
        let max = ty
            .maximum()
            .map(|m| u32::try_from(m).unwrap_or(u32::MAX))
            .unwrap_or(u32::MAX);
        let mut storage = Vec::new();
        storage
            .try_reserve_exact(min as usize)
            .map_err(|_| Error::msg("cannot allocate table storage"))?;
        storage.resize(min as usize, init_word);
        let ptr = if storage.is_empty() {
            std::ptr::null_mut()
        } else {
            storage.as_mut_ptr()
        };
        let cap = storage.capacity() as u64;
        let desc = Box::new(StoreTableDesc {
            ptr,
            cur_len: min,
            max_len: max,
            cap_slots: cap,
        });
        Ok(Self {
            ty,
            desc,
            storage,
            is_traced: ref_family.is_traced(),
            wasm_accessible: false,
            may_have_young: false,
            _ref_family: ref_family,
            _pool_guard: pool_guard,
        })
    }

    pub(crate) fn reserve_slots(&mut self, slots: usize) -> Result<()> {
        self.storage
            .try_reserve(slots.saturating_sub(self.storage.len()))
            .map_err(|_| Error::msg("cannot allocate table storage"))?;
        self.update_storage_desc();
        Ok(())
    }

    pub(crate) fn update_storage_desc(&mut self) {
        self.desc.ptr = if self.storage.is_empty() {
            std::ptr::null_mut()
        } else {
            self.storage.as_mut_ptr()
        };
        self.desc.cap_slots = self.storage.capacity() as u64;
    }

    pub(crate) fn grow(&mut self, init_val: u64, delta: u64, max_elements: usize) -> Option<u64> {
        let cur = u64::from(self.desc.cur_len);
        if delta == 0 {
            return Some(cur);
        }
        let new_len = cur.checked_add(delta)?;
        if new_len > u64::from(self.desc.max_len) || (new_len as usize) > max_elements {
            return None;
        }
        self.reserve_slots(new_len as usize).ok()?;
        self.storage.resize(new_len as usize, init_val);
        self.desc.cur_len = new_len as u32;
        self.update_storage_desc();
        Some(cur)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct TagInfo {
    pub(crate) global_tag_id: u32,
    pub(crate) ty: TagType,
    pub(crate) rec_size: u32,
    /// `(ty_code, field_offset, ref_kind_u8)` matching `StoreModuleMeta::all_tag_layouts`.
    pub(crate) fields: Vec<(u8, i32, u8)>,
    pub(crate) param_types: Vec<ValType>,
}

/// Live instantiated module state owned by `StoreInner::instances`.
pub(crate) struct InstanceData {
    pub(crate) module: Module,
    /// Pinned 16-byte-aligned instance `Ctx` buffer (`R15` points here).
    pub(crate) ctx_buf: Box<[u8]>,
    /// Optional page-aligned passive GC element buffer (`OFF_STORE_ELEM_BUF_PTR`).
    pub(crate) elem_buf: *mut u8,
    pub(crate) elem_buf_bytes: usize,
    /// Owned `StoreFuncRef` structs for this instance's defined functions (`0..n_defs`).
    pub(crate) _def_func_refs: Box<[StoreFuncRef]>,
    /// Pointer table `[0..n_imports + n_defs]` of `*const StoreFuncRef` (`OFF_STORE_FUNC_REFS`).
    pub(crate) func_ref_ptrs: Box<[*const StoreFuncRef]>,
    /// Pointer table `[0..total_mems]` of `*mut StoreMemDesc` (`OFF_STORE_MEM_DESCS`).
    pub(crate) _mem_desc_ptrs: Box<[*mut StoreMemDesc]>,
    /// Pointer table `[0..total_tables]` of `*mut StoreTableDesc` (`OFF_STORE_TABLE_DESCS`).
    pub(crate) _table_desc_ptrs: Box<[*mut StoreTableDesc]>,
    /// Table `[0..total_tags]` of global tag IDs (`OFF_STORE_TAG_IDS`).
    pub(crate) _tag_ids: Box<[u32]>,
    /// Store-local indices for every memory `0..total_mems` (for export extraction).
    pub(crate) mem_handles: Vec<MemRef>,
    /// Store-local indices for every table `0..total_tables` (for export extraction).
    pub(crate) table_indices: Vec<usize>,
    /// Store-local indices for every tag `0..total_tags` (for export extraction).
    pub(crate) tag_indices: Vec<usize>,
    /// `Ctx` byte offsets of this instance's mutable defined traced globals (always scanned in GC).
    pub(crate) traced_mut_defined_global_offs: Vec<i32>,
    /// `Ctx` byte offsets of this instance's immutable defined traced globals (scanned only on
    /// Major GC or while `const_roots_may_have_young` is set before first promotion).
    pub(crate) traced_const_defined_global_offs: Vec<i32>,
    /// True until the first GC or snapshot restore guarantees this instance's immutable traced
    /// globals and passive GC elem segments hold only Old-space / immediate references.
    pub(crate) const_roots_may_have_young: bool,
    /// Global handles for every global `0..total_globals` (imported pointer OR own `ctx_buf + off`).
    pub(crate) global_ptrs: Vec<(*mut u8, GlobalType)>,
    pub(crate) _pool_guard: Option<PoolInstanceGuard>,
}

impl Drop for InstanceData {
    fn drop(&mut self) {
        if !self.elem_buf.is_null() && self.elem_buf_bytes > 0 {
            #[cfg(unix)]
            unsafe {
                let _ = libc::munmap(self.elem_buf.cast(), self.elem_buf_bytes);
            }
            #[cfg(windows)]
            unsafe {
                let _ = crate::os_windows::release_region(self.elem_buf.cast());
            }
        }
    }
}

#[derive(Clone)]
pub(crate) enum MemRef {
    Private(usize),
    Shared(SharedMemory),
}

/// Core non-generic Store runtime state.
///
/// `#[repr(C)]` with `state: StoreState` at offset `0` so C callbacks receiving `*mut StoreState`
/// cast directly to `*mut StoreInner` with zero pointer chasing!
#[doc(hidden)]
#[repr(C)]
pub struct StoreInner {
    pub(crate) state: StoreState,
    pub(crate) tail_arg_buf: Vec<u128>,
    pub(crate) id: u64,
    pub(crate) engine: Engine,
    pub(crate) user_data_ptr: *mut (),
    pub(crate) interrupt: InterruptHandle,
    pub(crate) gc: GcHeap,
    pub(crate) memory_limit_bytes: usize,
    pub(crate) memory_count_limit: usize,
    pub(crate) linear_memory_budget: Option<crate::LinearMemoryBudget>,
    pub(crate) table_elements_limit: usize,
    pub(crate) instance_count_limit: usize,
    pub(crate) table_count_limit: usize,
    pub(crate) instances: Vec<InstanceData>,
    pub(crate) memories: Vec<PrivateMemoryData>,
    pub(crate) shared_memories: Vec<Arc<SharedMemoryInner>>,
    pub(crate) tables: Vec<DynamicTableData>,
    pub(crate) tags: Vec<TagInfo>,
    pub(crate) next_global_tag_id: u32,
    pub(crate) standalone_globals: Vec<StandaloneGlobalData>,
    /// Store-wide table of `(cell_ptr, GlobalType)` backing `Copy` [`crate::instance::Global`] handles.
    pub(crate) global_handles: Vec<(*mut u8, GlobalType)>,
    pub(crate) host_funcs: Vec<HostFuncEntry>,
    pub(crate) conts: crate::cont::ContArena,
    pub(crate) dropped_owned_roots: Arc<Mutex<Vec<(u32, u32)>>>,
    pub(crate) pending_host_error: Option<Error>,
    pub(crate) pending_host_panic: Option<Box<dyn std::any::Any + Send>>,
    pub(crate) pending_exn_ptr: Option<u64>,
    pub(crate) pending_trap_backtrace: Option<WasmBacktrace>,
    pub(crate) fuel: Option<u64>,
    pub(crate) fuel_active_loaded: Option<i64>,
    pub(crate) fuel_async_yield_interval: Option<u64>,
    pub(crate) epoch_deadline: Option<u64>,
    pub(crate) active_entry_instance: Option<usize>,
    pub(crate) active_caller: ActiveCaller,
    pub(crate) last_caller_code_range: (usize, usize, usize, usize),
    pub(crate) stamped_stack_floor: u64,
    pub(crate) stamped_instances_len: usize,
    pub(crate) stamped_stack_lo: usize,
    pub(crate) stamped_stack_hi: usize,
    pub(crate) stamped_entry_sp: usize,
    pub(crate) stamped_floor_is_os_bound: bool,
    /// Bitmask of features that require per-entry work (`bit 0 = epoch_interruption`,
    /// `bit 1 = consume_fuel`, `bit 2 = mpk`). When `0`, steady-state calls skip all feature hooks.
    pub(crate) fast_entry_flags: u8,
    /// Cached `current_thread_altstack_token()` for which stack floors, pinned code ranges,
    /// and altstack installation are known-good for `fast_ready_instances_len`.
    pub(crate) fast_ready_token: u64,
    pub(crate) fast_ready_instances_len: usize,
    pub(crate) types_snapshot: Arc<[CanonTypeInfo]>,
    pub(crate) synced_types_version: u64,
    /// Sorted, deduplicated code ranges for all modules instantiated in this `Store`.
    /// Every entry's backing `LoadedSo` is retained by `self.instances[..].module`
    /// (`Arc<ModuleInner>`) for the entire lifetime of this `Store`.
    pub(crate) pinned_code_ranges: Box<[RegisteredCodeRange]>,
    pub(crate) pinned_code_ranges_instances_len: usize,
    pub(crate) _pool_guard: Option<PoolStoreGuard>,
    pub(crate) _epoch_guard: Option<crate::config::EpochStoreGuard>,
    /// Per-Store hardware protection key lease (declared AFTER `memories` so all private memory
    /// mappings reset/unmap before the exclusive key slot returns to `EngineInner::mpk_pool`).
    pub(crate) mpk_lease: Option<crate::mpk::MpkLease>,
}

// SAFETY: `StoreInner` is owned exclusively by `Store<T>` (moved across threads only when `T: Send`).
unsafe impl Send for StoreInner {}

impl Drop for StoreInner {
    fn drop(&mut self) {
        if !self.conts.is_empty() {
            let store_ptr = self as *mut StoreInner;
            let mut conts = std::mem::take(&mut self.conts);
            conts.abort_all(store_ptr);
        }
    }
}

impl StoreInner {
    pub(crate) fn new(engine: &Engine, user_data_ptr: *mut ()) -> Result<Box<Self>> {
        let cfg = engine.config();
        let interrupt = InterruptHandle::new();
        let heap_cap =
            cfg.gc_heap_reservation
                .min((crate::gc::SEMI_SPACE_RESERVE_BYTES - 4096) as u64) as usize;
        let init_gc = cfg.gc_heap_initial_size.min(heap_cap as u64) as usize;
        let gc = GcHeap::new_lazy(
            init_gc,
            heap_cap,
            cfg.incremental_gc_marking,
            interrupt.clone(),
        );

        let (descs_ptr, descs_len, types_snapshot, synced_types_version) = {
            let reg = engine.inner.types.read().unwrap_or_else(|e| e.into_inner());
            let snap = Arc::clone(
                &*engine
                    .inner
                    .types_snapshot
                    .read()
                    .unwrap_or_else(|e| e.into_inner()),
            );
            let ver = engine.inner.types_version.load(Ordering::Acquire);
            (reg.descs_ptr(), reg.len() as u64, snap, ver)
        };

        let state = StoreState {
            gc_alloc_ptr: 0,
            gc_alloc_limit: 0,
            gc_from_base: 0,
            gc_from_cap: 0,
            gc_to_base: 0,
            gc_to_cap: 0,
            gc_heap_cap: gc.heap_cap as u64,
            gc_count: 0,
            gc_walk_stop_rsp: 0,
            gc_stack_chain: 0,
            gc_init_roots_ptr: 0,
            gc_init_roots_len: 0,
            gc_elem_buf_ptr: 0,
            gc_elem_buf_bytes: 0,
            type_descs_ptr: descs_ptr,
            type_descs_len: descs_len,
            exn_active_ptr: 0,
            gc_collect_fn: store_gc_collect_cb,
            mem_grow_fn: store_mem_grow_cb,
            atomic_wait_fn: store_atomic_wait_cb,
            atomic_notify_fn: store_atomic_notify_cb,
            exn_alloc_fn: store_exn_alloc_cb,
            table_grow_fn: store_table_grow_cb,
            host_call_fn: store_host_call_cb,
            ret_spill_ptr: std::ptr::null_mut(),
            last_trap_code: 0,
            arg_spill_ptr: std::ptr::null(),
            tail_arg_buf: std::ptr::null_mut(),
            fuel_yield_fn: None,
            fuel: 0,
            cont_op_fn: if cfg.wasm_stack_switching {
                Some(crate::cont::store_cont_op_cb)
            } else {
                None
            },
            _pad: 0,
        };

        let id = NEXT_STORE_ID.fetch_add(1, Ordering::Relaxed);
        let epoch_guard = cfg
            .epoch_interruption
            .then(|| engine.register_epoch_store(id, interrupt.clone()));

        let mpk_lease = match engine.inner.mpk_pool.as_ref() {
            Some(pool) => pool.try_lease()?,
            None => None,
        };
        let fast_entry_flags = u8::from(cfg.epoch_interruption)
            | (u8::from(cfg.consume_fuel) << 1)
            | (u8::from(mpk_lease.is_some()) << 2);
        Ok(Box::new(Self {
            state,
            tail_arg_buf: Vec::new(),
            id,
            engine: engine.clone(),
            user_data_ptr,
            interrupt,
            gc,
            memory_limit_bytes: usize::MAX,
            memory_count_limit: usize::MAX,
            linear_memory_budget: None,
            table_elements_limit: StoreLimits::default().table_elements,
            instance_count_limit: StoreLimits::default().instances,
            table_count_limit: StoreLimits::default().tables,
            instances: Vec::new(),
            memories: Vec::new(),
            shared_memories: Vec::new(),
            tables: Vec::new(),
            tags: Vec::new(),
            next_global_tag_id: 1,
            standalone_globals: Vec::new(),
            global_handles: Vec::new(),
            host_funcs: Vec::new(),
            conts: crate::cont::ContArena::new(),
            dropped_owned_roots: Arc::new(Mutex::new(Vec::new())),
            pending_host_error: None,
            pending_host_panic: None,
            pending_exn_ptr: None,
            pending_trap_backtrace: None,
            fuel: if cfg.consume_fuel { Some(0) } else { None },
            fuel_active_loaded: None,
            fuel_async_yield_interval: None,
            epoch_deadline: None,
            active_entry_instance: None,
            active_caller: ActiveCaller::None,
            last_caller_code_range: (0, 0, 0, 0),
            stamped_stack_floor: 0,
            stamped_instances_len: 0,
            stamped_stack_lo: 0,
            stamped_stack_hi: 0,
            stamped_entry_sp: 0,
            stamped_floor_is_os_bound: false,
            fast_entry_flags,
            fast_ready_token: 0,
            fast_ready_instances_len: usize::MAX,
            types_snapshot,
            synced_types_version,
            pinned_code_ranges: Box::new([]),
            pinned_code_ranges_instances_len: 0,
            _pool_guard: None,
            _epoch_guard: epoch_guard,
            mpk_lease,
        }))
    }

    #[inline]
    pub(crate) fn mpk_pkey(&self) -> Option<u8> {
        self.mpk_lease.as_ref().map(crate::mpk::MpkLease::pkey)
    }

    pub(crate) fn check_entry_epoch(&self) -> Result<()> {
        if !self.engine.config().epoch_interruption {
            return Ok(());
        }
        if let Some(deadline) = self.epoch_deadline
            && self.engine.current_epoch() >= deadline
        {
            return Err(crate::error::Trap::Interrupt.into());
        }
        Ok(())
    }

    pub(crate) fn set_epoch_deadline(&mut self, ticks_beyond_current: u64) {
        if !self.engine.config().epoch_interruption {
            return;
        }
        let deadline =
            self.engine
                .update_epoch_deadline(self.id, &self.interrupt, ticks_beyond_current);
        self.epoch_deadline = Some(deadline);
    }

    pub(crate) fn consume_entry_fuel(&mut self) -> Result<()> {
        if !self.engine.config().consume_fuel {
            return Ok(());
        }
        let fuel = self.fuel.get_or_insert(0);
        if *fuel == 0 {
            return Err(crate::error::Trap::OutOfFuel.into());
        }
        *fuel -= 1;
        Ok(())
    }

    /// Loads this Store's remaining fuel budget (capped to `i64::MAX`, or to the active async
    /// yield quantum when executing on a fiber with `fuel_async_yield_interval`) into the single
    /// shared Store-wide `StoreState::fuel` (`[store_ptr + STORE_OFF_FUEL]`) slot.
    pub(crate) fn sync_fuel_to_guest(&mut self) -> i64 {
        let avail = self.fuel.unwrap_or(0);
        let slice = if self.state.fuel_yield_fn.is_some()
            && let Some(interval) = self.fuel_async_yield_interval
        {
            avail.min(interval)
        } else {
            avail
        };
        let budget = slice.min(i64::MAX as u64) as i64;
        self.state.fuel = budget;
        budget
    }

    /// Reconciles fuel consumed from the shared Store-wide `StoreState::fuel` slot back into
    /// `self.fuel`.
    pub(crate) fn sync_fuel_from_guest(&mut self, loaded_budget: i64) {
        let rem = self.state.fuel;
        if rem < loaded_budget {
            let consumed = loaded_budget.saturating_sub(rem) as u64;
            if let Some(ref mut total) = self.fuel {
                *total = total.saturating_sub(consumed);
            }
        }
    }

    #[inline(always)]
    pub(crate) fn prepare_guest_entry(&mut self, sp_approx: usize) -> Result<bool> {
        let tok = crate::signal::current_thread_altstack_token();
        let inst_len = self.instances.len();
        if self.fast_entry_flags == 0
            && self.fast_ready_token == tok
            && self.fast_ready_instances_len == inst_len
            && self.stamped_floor_is_os_bound
            && sp_approx >= self.stamped_stack_lo
            && sp_approx <= self.stamped_stack_hi
            && self.engine.inner.types_version.load(Ordering::Acquire) == self.synced_types_version
        {
            return Ok(false);
        }
        self.prepare_guest_entry_slow(tok)
    }

    #[cold]
    #[inline(never)]
    fn prepare_guest_entry_slow(&mut self, tok: u64) -> Result<bool> {
        self.check_entry_epoch()?;
        self.sync_type_descs();
        self.sync_pinned_code_ranges();
        self.stamp_stack_floors();
        crate::signal::ensure_thread_altstack();
        if self.stamped_floor_is_os_bound {
            self.fast_ready_token = tok;
            self.fast_ready_instances_len = self.instances.len();
        } else {
            self.fast_ready_token = 0;
            self.fast_ready_instances_len = usize::MAX;
        }
        Ok(self.enter_guest_fuel())
    }

    #[inline]
    pub(crate) fn enter_guest_fuel(&mut self) -> bool {
        if !self.engine.config().consume_fuel {
            return false;
        }
        let had_outer = if let Some(outer_loaded) = self.fuel_active_loaded.take() {
            self.sync_fuel_from_guest(outer_loaded);
            true
        } else {
            false
        };
        let loaded = self.sync_fuel_to_guest();
        self.fuel_active_loaded = Some(loaded);
        had_outer
    }

    #[inline]
    pub(crate) fn exit_guest_fuel(&mut self, had_outer: bool) {
        if let Some(loaded) = self.fuel_active_loaded.take() {
            self.sync_fuel_from_guest(loaded);
        }
        if had_outer {
            let reloaded = self.sync_fuel_to_guest();
            self.fuel_active_loaded = Some(reloaded);
        }
    }

    #[inline]
    pub(crate) fn sync_type_descs(&mut self) {
        let cur_ver = self.engine.inner.types_version.load(Ordering::Acquire);
        if cur_ver == self.synced_types_version {
            return;
        }
        self.sync_type_descs_slow();
    }

    #[cold]
    #[inline(never)]
    fn sync_type_descs_slow(&mut self) {
        let reg = self
            .engine
            .inner
            .types
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let snap = Arc::clone(
            &*self
                .engine
                .inner
                .types_snapshot
                .read()
                .unwrap_or_else(|e| e.into_inner()),
        );
        let final_ver = self.engine.inner.types_version.load(Ordering::Acquire);
        self.state.type_descs_ptr = reg.descs_ptr();
        self.state.type_descs_len = reg.len() as u64;
        self.types_snapshot = snap;
        self.synced_types_version = final_ver;
    }

    #[inline]
    pub(crate) fn ensure_type_info(&mut self, cid: u32) -> &CanonTypeInfo {
        if (cid as usize) >= self.types_snapshot.len() {
            self.sync_type_descs();
        }
        &self.types_snapshot[cid as usize]
    }

    /// Synchronizes `self.pinned_code_ranges` with `self.instances`, updating any active
    /// `ActiveWasmFrame` on the current thread before replacing the previous slice allocation.
    #[inline]
    pub(crate) fn sync_pinned_code_ranges(&mut self) {
        if self.pinned_code_ranges_instances_len == self.instances.len() {
            return;
        }
        self.sync_pinned_code_ranges_slow();
    }

    #[cold]
    #[inline(never)]
    fn sync_pinned_code_ranges_slow(&mut self) {
        let start_idx = self
            .pinned_code_ranges_instances_len
            .min(self.instances.len());
        let mut merged: Option<Vec<RegisteredCodeRange>> = None;
        for inst in &self.instances[start_idx..] {
            let d = &inst.module.inner.so.desc;
            if d.code_start == 0 || d.code_end <= d.code_start {
                continue;
            }
            let range = RegisteredCodeRange {
                code_start: d.code_start,
                code_end: d.code_end,
                safepoint_header: d.safepoint_header,
            };
            let existing = merged.as_deref().unwrap_or(&self.pinned_code_ranges);
            let pos = existing.partition_point(|r| r.code_start < range.code_start);
            if existing
                .get(pos)
                .is_some_and(|r| r.code_start == range.code_start && r.code_end == range.code_end)
            {
                continue;
            }
            let vec = merged.get_or_insert_with(|| {
                let mut v = Vec::with_capacity(self.pinned_code_ranges.len() + 1);
                v.extend_from_slice(&self.pinned_code_ranges);
                v
            });
            let ins_pos = vec.partition_point(|r| r.code_start < range.code_start);
            vec.insert(ins_pos, range);
        }
        if let Some(vec) = merged {
            let new_ranges = vec.into_boxed_slice();
            let store_state_ptr = std::ptr::addr_of_mut!(self.state);
            // Update every active frame on the current thread for this Store BEFORE dropping
            // the previous `self.pinned_code_ranges` buffer.
            unsafe {
                crate::signal::update_active_frames_code_ranges(
                    store_state_ptr,
                    new_ranges.as_ptr(),
                    new_ranges.len(),
                );
            }
            self.pinned_code_ranges = new_ranges;
        }
        self.pinned_code_ranges_instances_len = self.instances.len();
    }

    #[inline]
    pub(crate) fn pinned_code_ranges_raw(&self) -> (*const RegisteredCodeRange, usize) {
        (
            self.pinned_code_ranges.as_ptr(),
            self.pinned_code_ranges.len(),
        )
    }

    pub(crate) fn drain_dropped_owned_roots(&mut self) {
        let mut q = self
            .dropped_owned_roots
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (idx, gen_id) in q.drain(..) {
            self.gc.free_host_root(idx, gen_id);
        }
    }

    /// Stamps `OFF_STACK_FLOOR` on every instantiated module `Ctx` for the current OS thread/fiber.
    #[inline]
    pub(crate) fn stamp_stack_floors(&mut self) {
        let sp_approx = std::ptr::addr_of!(self) as usize;
        let inst_len = self.instances.len();
        if self.stamped_instances_len == inst_len {
            if self.stamped_floor_is_os_bound
                && sp_approx >= self.stamped_stack_lo
                && sp_approx <= self.stamped_stack_hi
            {
                return;
            }
            if self.active_entry_instance.is_some()
                && self.stamped_stack_floor != 0
                && sp_approx > self.stamped_stack_floor as usize
                && sp_approx <= self.stamped_entry_sp
            {
                return;
            }
        }
        self.stamp_stack_floors_slow(sp_approx);
    }

    /// Stamps explicit `(lo, hi, floor)` stack bounds (used by managed guest fibers) onto every
    /// instantiated module `Ctx` and invalidates OS-stack fast-entry caching.
    #[inline]
    pub(crate) fn stamp_exact_stack_bounds(&mut self, lo: usize, hi: usize, floor: u64) {
        if self.instances.len() == 1 {
            let ptr = unsafe {
                self.instances[0]
                    .ctx_buf
                    .as_mut_ptr()
                    .offset(wtime_aot::x64::OFF_STACK_FLOOR as isize)
                    .cast::<u64>()
            };
            unsafe { *ptr = floor };
        } else {
            for inst in &mut self.instances {
                let ptr = unsafe {
                    inst.ctx_buf
                        .as_mut_ptr()
                        .offset(wtime_aot::x64::OFF_STACK_FLOOR as isize)
                        .cast::<u64>()
                };
                unsafe { *ptr = floor };
            }
        }
        self.stamped_stack_lo = lo;
        self.stamped_stack_hi = hi;
        self.stamped_stack_floor = floor;
        self.stamped_entry_sp = hi;
        self.stamped_floor_is_os_bound = false;
        self.stamped_instances_len = self.instances.len();
        self.fast_ready_token = 0;
        self.fast_ready_instances_len = usize::MAX;
    }

    #[cold]
    #[inline(never)]
    fn stamp_stack_floors_slow(&mut self, sp_approx: usize) {
        if let Some((flo, fhi, ffloor)) = crate::fiber::current_fiber_bounds()
            && sp_approx >= flo
            && sp_approx <= fhi
        {
            self.stamp_exact_stack_bounds(flo, fhi, ffloor);
            return;
        }
        let (mut floor, os_bounds, is_os_bound) =
            current_thread_stack_floor_info(self.engine.config().max_wasm_stack, sp_approx);
        // Never weaken the active outer call's stack floor during nested reentrancy on the same stack.
        if self.active_entry_instance.is_some()
            && self.stamped_stack_floor != 0
            && os_bounds
                .is_some_and(|(lo, hi)| lo == self.stamped_stack_lo && hi == self.stamped_stack_hi)
        {
            floor = floor.max(self.stamped_stack_floor);
        }
        let start_idx = if self.stamped_stack_floor == floor
            && self.stamped_instances_len <= self.instances.len()
        {
            self.stamped_instances_len
        } else {
            0
        };
        for inst in &mut self.instances[start_idx..] {
            let ptr = unsafe {
                inst.ctx_buf
                    .as_mut_ptr()
                    .offset(wtime_aot::x64::OFF_STACK_FLOOR as isize)
                    .cast::<u64>()
            };
            unsafe { *ptr = floor };
        }
        self.stamped_stack_floor = floor;
        self.stamped_instances_len = self.instances.len();
        self.stamped_entry_sp = sp_approx;
        if let Some((lo, hi)) = os_bounds {
            self.stamped_stack_lo = lo;
            self.stamped_stack_hi = hi;
            self.stamped_floor_is_os_bound = is_os_bound;
        } else {
            self.stamped_stack_lo = 0;
            self.stamped_stack_hi = 0;
            self.stamped_floor_is_os_bound = false;
        }
    }

    #[inline]
    pub(crate) fn resolve_active_caller(&mut self) -> Option<usize> {
        match self.active_caller {
            ActiveCaller::None => None,
            ActiveCaller::Resolved(idx) => Some(idx as usize),
            ActiveCaller::Unresolved {
                gc_stack_chain,
                entry,
            } => {
                let entry_opt = (entry != NO_INSTANCE).then_some(entry as usize);
                let resolved = self.resolve_caller_instance_inner(gc_stack_chain, entry_opt);
                self.active_caller = match resolved {
                    Some(idx) if idx < NO_INSTANCE as usize => ActiveCaller::Resolved(idx as u32),
                    _ => ActiveCaller::None,
                };
                resolved
            }
        }
    }

    fn resolve_caller_instance_inner(
        &mut self,
        chain_ptr: usize,
        entry: Option<usize>,
    ) -> Option<usize> {
        if chain_ptr != 0 {
            let node = unsafe { *(chain_ptr as *const crate::abi::GcStackChainNode) };
            if node.outer_paused_ret_rsp != 0 {
                let ret_pc = unsafe { *(node.outer_paused_ret_rsp as *const usize) };
                if let Some(entry_idx) = entry
                    && let Some(inst) = self.instances.get(entry_idx)
                {
                    let d = &inst.module.inner.so.desc;
                    if ret_pc >= d.code_start && ret_pc < d.code_end {
                        return Some(entry_idx);
                    }
                }
                let instances_len = self.instances.len();
                let (cached_start, cached_end, cached_idx, cached_len) =
                    self.last_caller_code_range;
                if cached_len == instances_len && ret_pc >= cached_start && ret_pc < cached_end {
                    return Some(cached_idx);
                }
                for (idx, inst) in self.instances.iter().enumerate().rev() {
                    let d = &inst.module.inner.so.desc;
                    if ret_pc >= d.code_start && ret_pc < d.code_end {
                        self.last_caller_code_range =
                            (d.code_start, d.code_end, idx, instances_len);
                        return Some(idx);
                    }
                }
            }
        }
        entry
    }

    /// Applies `StoreLimits` (clamping private memory cap, table element cap, and GC heap cap).
    pub(crate) fn apply_limits(&mut self, limits: &StoreLimits) {
        self.memory_limit_bytes = limits.memory_size;
        self.memory_count_limit = limits.memories;
        self.linear_memory_budget
            .clone_from(&limits.linear_memory_budget);
        self.table_elements_limit = limits.table_elements;
        self.instance_count_limit = limits.instances;
        self.table_count_limit = limits.tables;
        let cap = limits
            .memory_size
            .clamp(64 * 1024, crate::gc::SEMI_SPACE_RESERVE_BYTES - 4096);
        let cap_aligned = ((cap + 4095) & !4095).min(crate::gc::SEMI_SPACE_RESERVE_BYTES - 4096);
        self.gc.heap_cap = cap_aligned;
        self.gc.init_cap = self.gc.init_cap.min(cap_aligned);
        self.gc.nursery_init_cap = self.gc.nursery_init_cap.min(cap_aligned);
        self.state.gc_heap_cap = cap_aligned as u64;
        if self.gc.arena_base != 0 {
            if self.gc.old_cap > cap_aligned {
                let old_used = (self.gc.old_alloc_ptr - self.gc.active_old_base()) as usize;
                if old_used <= cap_aligned {
                    self.gc.old_cap = cap_aligned;
                }
            }
            if self.gc.nursery_cap > cap_aligned {
                let nursery_base = self.gc.nursery_base();
                let nursery_used = (self.state.gc_alloc_ptr - nursery_base) as usize;
                if nursery_used <= cap_aligned {
                    self.gc.nursery_cap = cap_aligned;
                }
            }
            self.state.gc_alloc_limit = self.gc.nursery_limit();
        } else {
            self.gc.old_cap = self.gc.old_cap.min(cap_aligned);
            self.gc.nursery_cap = self.gc.nursery_cap.min(cap_aligned);
        }
    }

    /// Materializes the Store's 16 GiB GC virtual arena on first GC use.
    #[inline]
    pub(crate) fn ensure_gc_initialized(&mut self) -> Result<()> {
        if self.gc.arena_base != 0 {
            return Ok(());
        }
        self.ensure_gc_initialized_cold()
    }

    #[cold]
    fn ensure_gc_initialized_cold(&mut self) -> Result<()> {
        self.gc.initialize_arena()?;
        let nursery_base = self.gc.nursery_base();
        self.state.gc_alloc_ptr = nursery_base;
        self.state.gc_alloc_limit = self.gc.nursery_limit();
        self.state.gc_from_base = self.gc.arena_base as u64;
        self.state.gc_from_cap = crate::gc::GC_ADDR_RANGE_BYTES as u64;
        self.state.gc_to_base = self.gc.card_table_base();
        self.state.gc_to_cap = nursery_base;
        Ok(())
    }

    pub(crate) fn check_table_count(&self, additional: usize) -> Result<()> {
        if additional != 0 && self.tables.len().saturating_add(additional) > self.table_count_limit
        {
            return Err(Error::msg("table count exceeds StoreLimits"));
        }
        Ok(())
    }

    /// Allocates a new unique `Tag` in this Store.
    pub(crate) fn alloc_tag(&mut self, ty: TagType) -> TagInfo {
        let gid = self.next_global_tag_id;
        self.next_global_tag_id += 1;
        let (wparams, _) = ty.ty().wasm_params_results();
        let param_types: Vec<ValType> = ty.params().collect();
        let mut off = 8i32; // +0: u32 global_tag_id, +4: pad
        let mut fields = Vec::with_capacity(wparams.len());
        let reg = self
            .engine
            .inner
            .types
            .read()
            .unwrap_or_else(|e| e.into_inner());
        for &vt in &wparams {
            let mty = wtime_aot::x64::store_rt::val_type_to_machine_ty(vt);
            let ty_code = wtime_aot::x64::store_rt::ty_to_code(mty);
            let (sz, al) = match mty {
                wtime_aot::x64::ir::Ty::I32 | wtime_aot::x64::ir::Ty::F32 => (4i32, 4i32),
                wtime_aot::x64::ir::Ty::I64 | wtime_aot::x64::ir::Ty::F64 => (8i32, 8i32),
                wtime_aot::x64::ir::Ty::V128 => (16i32, 16i32),
            };
            off = (off + al - 1) & !(al - 1);
            let ref_kind = match vt {
                wtime_types::ValType::Ref(rt) => match rt.heap {
                    wtime_types::HeapType::Any
                    | wtime_types::HeapType::Eq
                    | wtime_types::HeapType::I31
                    | wtime_types::HeapType::Struct
                    | wtime_types::HeapType::Array
                    | wtime_types::HeapType::None => 1u8,
                    wtime_types::HeapType::Extern | wtime_types::HeapType::NoExtern => 2u8,
                    wtime_types::HeapType::Defined(idx)
                    | wtime_types::HeapType::ExactDefined(idx) => {
                        if matches!(
                            reg.infos[idx.0 as usize].composite,
                            crate::types::CanonComposite::Func { .. }
                                | crate::types::CanonComposite::Cont { .. }
                        ) {
                            0u8
                        } else {
                            1u8
                        }
                    }
                    _ => 0u8,
                },
                _ => 0u8,
            };
            fields.push((ty_code, off, ref_kind));
            off += sz;
        }
        drop(reg);
        let rec_size = ((off + 15) & !15).max(16) as u32;
        let info = TagInfo {
            global_tag_id: gid,
            ty,
            rec_size,
            fields,
            param_types,
        };
        self.tags.push(info.clone());
        info
    }

    pub(crate) fn find_shared_memory_by_host_ptr(
        &self,
        host_ptr: *const u8,
    ) -> Option<Arc<SharedMemoryInner>> {
        let addr = host_ptr as usize;
        for sm in &self.shared_memories {
            let base = sm.desc.base as usize;
            let len = sm.desc.len_bytes.load(Ordering::Acquire) as usize;
            if addr >= base && addr < base.saturating_add(len) {
                return Some(Arc::clone(sm));
            }
        }
        None
    }

    pub(crate) fn find_host_tramp_for_func_type(&self, ft: &FuncType) -> Option<*const u8> {
        for inst in &self.instances {
            if let Some(p) = inst.module.host_tramp_for_func_type(ft) {
                return Some(p);
            }
        }
        None
    }

    pub(crate) fn find_export_tramp_for_func_type(
        &self,
        ft: &FuncType,
    ) -> Option<crate::abi::WtStoreExportTrampFn> {
        for inst in &self.instances {
            if let Some(p) = inst.module.export_tramp_for_func_type(ft) {
                return Some(p);
            }
        }
        None
    }

    /// Resolves raw Wasm PCs into structured [`WasmBacktrace`] frames using instantiated modules.
    pub(crate) fn resolve_backtrace_pcs(&self, pcs: &[usize]) -> WasmBacktrace {
        let mut frames = Vec::with_capacity(pcs.len());
        for &pc in pcs {
            if pc == 0 {
                continue;
            }
            for inst in &self.instances {
                let d = &inst.module.inner.so.desc;
                if pc >= d.code_start && pc < d.code_end {
                    let module_offset = pc - d.code_start;
                    if let Some(sym) = inst.module.inner.lookup_pc(pc) {
                        frames.push(FrameInfo::new(
                            inst.module.inner.id,
                            Some(sym.func_index),
                            sym.name.clone(),
                            module_offset,
                            pc.saturating_sub(sym.start_addr),
                        ));
                    } else {
                        frames.push(FrameInfo::new(
                            inst.module.inner.id,
                            None,
                            None,
                            module_offset,
                            module_offset,
                        ));
                    }
                    break;
                }
            }
        }
        WasmBacktrace::new(frames)
    }

    /// Walks live Wasm stack segments via `SafepointsV3` / legacy safepoints to capture a backtrace.
    pub(crate) fn capture_live_stack_backtrace(
        &mut self,
        start_ret_rsp: u64,
        stop_rsp: u64,
        chain_ptr: u64,
        extra_leading_pc: Option<usize>,
    ) -> WasmBacktrace {
        self.sync_pinned_code_ranges();
        let code_ranges = &self.pinned_code_ranges;
        let mut pcs: Vec<usize> = Vec::new();
        if let Some(pc) = extra_leading_pc
            && pc != 0
        {
            pcs.push(pc);
        }
        let walk_seg = |pcs: &mut Vec<usize>, mut cur_ret_rsp: u64, stop: u64| {
            while cur_ret_rsp != 0
                && cur_ret_rsp < stop
                && pcs.len() < crate::signal::MAX_BACKTRACE_FRAMES
            {
                let ret_pc = unsafe { *(cur_ret_rsp as *const usize) };
                let idx = code_ranges.partition_point(|r| r.code_end <= ret_pc);
                let Some(range) = code_ranges.get(idx) else {
                    break;
                };
                if ret_pc < range.code_start || ret_pc >= range.code_end {
                    break;
                }
                if let Some(frame_off) = unsafe {
                    crate::gc::safepoints::lookup_safepoint_frame_off_raw(
                        range.code_start,
                        range.code_end,
                        range.safepoint_header,
                        ret_pc,
                    )
                } {
                    pcs.push(ret_pc);
                    let next = cur_ret_rsp
                        .saturating_add(8)
                        .saturating_add(u64::from(frame_off));
                    if next <= cur_ret_rsp {
                        break;
                    }
                    cur_ret_rsp = next;
                } else {
                    // Non-GC module without safepoint table: record this return PC and scan upward.
                    pcs.push(ret_pc);
                    let scan_end = stop.min(cur_ret_rsp.saturating_add(4096));
                    let mut probe = cur_ret_rsp.saturating_add(8);
                    let mut next_found = 0u64;
                    while probe < scan_end && pcs.len() < crate::signal::MAX_BACKTRACE_FRAMES {
                        let cand = unsafe { *(probe as *const usize) };
                        let ci = code_ranges.partition_point(|r| r.code_end <= cand);
                        if let Some(cr) = code_ranges.get(ci)
                            && cand >= cr.code_start
                            && cand < cr.code_end
                        {
                            if unsafe {
                                crate::gc::safepoints::lookup_safepoint_frame_off_raw(
                                    cr.code_start,
                                    cr.code_end,
                                    cr.safepoint_header,
                                    cand,
                                )
                            }
                            .is_some()
                            {
                                next_found = probe;
                                break;
                            }
                            if cr.safepoint_header.is_null()
                                && unsafe {
                                    crate::signal::is_call_return_pc(
                                        cr.code_start,
                                        cr.code_end,
                                        cand,
                                    )
                                }
                            {
                                pcs.push(cand);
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
        };
        if start_ret_rsp != 0 && stop_rsp != 0 {
            walk_seg(&mut pcs, start_ret_rsp, stop_rsp);
        }
        let mut cur_chain = chain_ptr;
        while cur_chain != 0 && pcs.len() < crate::signal::MAX_BACKTRACE_FRAMES {
            let node = unsafe { *(cur_chain as *const crate::abi::GcStackChainNode) };
            if node.outer_paused_ret_rsp != 0 && node.outer_stop_rsp != 0 {
                walk_seg(&mut pcs, node.outer_paused_ret_rsp, node.outer_stop_rsp);
            }
            cur_chain = node.prev_chain;
        }
        self.resolve_backtrace_pcs(&pcs)
    }

    /// Patches any pending `HostFuncEntry` whose `code_ptr` was null when created before `module` loaded.
    pub(crate) fn patch_pending_host_tramps_from(&mut self, module: &Module) {
        for hf in &mut self.host_funcs {
            if hf.func_ref.code_ptr.is_null()
                && let Some(p) = module.host_tramp_for_func_type(&hf.ty)
            {
                hf.func_ref.code_ptr = p;
            }
        }
    }
}

/// Returns cached `(stack_lo, stack_hi)` for the current OS thread, if queryable.
pub(crate) fn current_os_thread_stack_bounds() -> Option<(usize, usize)> {
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    {
        #[cfg(target_os = "windows")]
        if crate::fiber::current_fiber_control().is_some() {
            // Do not cache swapped guest-fiber TEB stack limits into the OS-thread slot.
            return None;
        }
        thread_local! {
            static OS_STACK_BOUNDS: std::cell::Cell<Option<(usize, usize)>> = const { std::cell::Cell::new(None) };
        }
        OS_STACK_BOUNDS.with(|cell| {
            if let Some(b) = cell.get() {
                return Some(b);
            }
            #[cfg(target_os = "macos")]
            let queried = unsafe {
                let thread = libc::pthread_self();
                let hi = libc::pthread_get_stackaddr_np(thread) as usize;
                let size = libc::pthread_get_stacksize_np(thread);
                hi.checked_sub(size).map(|lo| (lo, hi))
            };
            #[cfg(target_os = "linux")]
            let queried = unsafe {
                let mut attr: libc::pthread_attr_t = std::mem::zeroed();
                if libc::pthread_getattr_np(libc::pthread_self(), &mut attr) == 0 {
                    let mut stack_addr: *mut libc::c_void = std::ptr::null_mut();
                    let mut stack_size: usize = 0;
                    let rc = libc::pthread_attr_getstack(&attr, &mut stack_addr, &mut stack_size);
                    libc::pthread_attr_destroy(&mut attr);
                    if rc == 0 && !stack_addr.is_null() && stack_size > 0 {
                        let lo = stack_addr as usize;
                        Some((lo, lo.saturating_add(stack_size)))
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            #[cfg(target_os = "windows")]
            let queried = crate::os_windows::current_thread_stack_limits();
            cell.set(queried);
            queried
        })
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        None
    }
}

/// Computes a safe stack-overflow floor for the current thread (handles both pthreads and custom fibers).
/// Returns `(floor, active_os_bounds, floor_is_constant_os_bound)`.
fn current_thread_stack_floor_info(
    max_wasm_stack: usize,
    sp_approx: usize,
) -> (u64, Option<(usize, usize)>, bool) {
    let max_span = max_wasm_stack.clamp(64 * 1024, 32 << 20);
    if let Some((lo, hi)) = current_os_thread_stack_bounds()
        && sp_approx >= lo
        && sp_approx <= hi
    {
        let stack_size = hi.saturating_sub(lo);
        if stack_size > 256 * 1024 {
            // Running on the OS thread stack: keep 128 KiB headroom above the guard page.
            let os_floor = lo.saturating_add(128 * 1024);
            let cfg_floor = sp_approx.saturating_sub(max_span);
            let is_os_bound = stack_size <= max_span.saturating_add(128 * 1024);
            return (os_floor.max(cfg_floor) as u64, Some((lo, hi)), is_os_bound);
        }
        // Small OS thread stack (<= 256 KiB): preserve OS bounds on `ActiveWasmFrame` so
        // guard-page classification and stack-scan lower bounds stay exact.
        return (
            sp_approx.saturating_sub(max_span) as u64,
            Some((lo, hi)),
            false,
        );
    }
    // Running on a custom fiber stack (e.g. Scriptw's 64 MiB fiber): bound below current RSP.
    (sp_approx.saturating_sub(max_span) as u64, None, false)
}

// =========================================================================
// C-ABI Callbacks Invoked Directly by Compiled `StoreCdylib` Machine Code
// =========================================================================

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn store_gc_collect_cb(
    store_ptr: *mut StoreState,
    req_bytes: u64,
    gc_call_ret_rsp: u64,
) -> u32 {
    store_gc_collect_impl(store_ptr, req_bytes, gc_call_ret_rsp)
}

#[cfg(not(target_arch = "x86_64"))]
extern "C" fn store_gc_collect_cb(
    store_ptr: *mut StoreState,
    req_bytes: u64,
    gc_call_ret_rsp: u64,
) -> u32 {
    store_gc_collect_impl(store_ptr, req_bytes, gc_call_ret_rsp)
}

#[inline(always)]
fn store_gc_collect_impl(store_ptr: *mut StoreState, req_bytes: u64, gc_call_ret_rsp: u64) -> u32 {
    let store = unsafe { &mut *(store_ptr as *mut StoreInner) };
    // Keep room for one small object after a guest trap. A retry can use it
    // to replace roots that kept the previous execution's heap live.
    let reserve = if req_bytes <= 64 { req_bytes } else { 0 };
    match unsafe { collect_store_gc(store, req_bytes + reserve, gc_call_ret_rsp, false) } {
        Ok(()) => {
            if store.gc.arena_base != 0 {
                store.state.gc_alloc_limit = store.gc.nursery_limit_with_reserve(reserve as usize);
            }
            0
        }
        Err(_) => {
            if store.gc.arena_base != 0 {
                store.state.gc_alloc_limit = store.gc.nursery_limit();
            }
            let bt = store.capture_live_stack_backtrace(
                gc_call_ret_rsp,
                store.state.gc_walk_stop_rsp,
                store.state.gc_stack_chain,
                None,
            );
            if !bt.frames().is_empty() {
                store.pending_trap_backtrace = Some(bt);
            }
            u32::from(TRAP_ALLOC_FAILED)
        }
    }
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn store_mem_grow_cb(
    store_ptr: *mut StoreState,
    mem_desc: *mut StoreMemDesc,
    delta_pages: u64,
) -> u64 {
    store_mem_grow_impl(store_ptr, mem_desc, delta_pages)
}

#[cfg(not(target_arch = "x86_64"))]
extern "C" fn store_mem_grow_cb(
    store_ptr: *mut StoreState,
    mem_desc: *mut StoreMemDesc,
    delta_pages: u64,
) -> u64 {
    store_mem_grow_impl(store_ptr, mem_desc, delta_pages)
}

#[inline(always)]
fn store_mem_grow_impl(
    store_ptr: *mut StoreState,
    mem_desc: *mut StoreMemDesc,
    delta_pages: u64,
) -> u64 {
    let store = unsafe { &mut *(store_ptr as *mut StoreInner) };
    let flags = unsafe { (*mem_desc).flags };
    if (flags & 1) != 0 {
        // Shared memory: locate matching `Arc<SharedMemoryInner>`.
        let target = mem_desc as usize;
        for sm in &store.shared_memories {
            if (sm.desc.as_ref() as *const StoreMemDesc as usize) == target {
                return sm
                    .grow_with_limit(delta_pages, store.memory_limit_bytes)
                    .unwrap_or(u64::MAX);
            }
        }
        return u64::MAX;
    }
    // Private linear memory: grow with `memory_limit_bytes`.
    let limit = store.memory_limit_bytes;
    let target = mem_desc as usize;
    for mem in &mut store.memories {
        if (mem.desc.as_ref() as *const StoreMemDesc as usize) == target {
            return mem.grow(delta_pages, limit).unwrap_or(u64::MAX);
        }
    }
    u64::MAX
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn store_atomic_wait_cb(
    store_ptr: *mut StoreState,
    host_ptr: *const u8,
    expected: u64,
    timeout_ns: i64,
    is_64: u32,
) -> i32 {
    store_atomic_wait_impl(store_ptr, host_ptr, expected, timeout_ns, is_64)
}

#[cfg(not(target_arch = "x86_64"))]
extern "C" fn store_atomic_wait_cb(
    store_ptr: *mut StoreState,
    host_ptr: *const u8,
    expected: u64,
    timeout_ns: i64,
    is_64: u32,
) -> i32 {
    store_atomic_wait_impl(store_ptr, host_ptr, expected, timeout_ns, is_64)
}

#[inline(always)]
fn store_atomic_wait_impl(
    store_ptr: *mut StoreState,
    host_ptr: *const u8,
    expected: u64,
    timeout_ns: i64,
    is_64: u32,
) -> i32 {
    let store = unsafe { &mut *(store_ptr as *mut StoreInner) };
    let Some(sm) = store.find_shared_memory_by_host_ptr(host_ptr) else {
        return -1;
    };
    let poll_word = store.interrupt.poll_word();
    sm.atomic_wait_interruptible(host_ptr, expected, timeout_ns, is_64 != 0, Some(poll_word))
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn store_atomic_notify_cb(
    store_ptr: *mut StoreState,
    host_ptr: *const u8,
    count: u32,
) -> u32 {
    store_atomic_notify_impl(store_ptr, host_ptr, count)
}

#[cfg(not(target_arch = "x86_64"))]
extern "C" fn store_atomic_notify_cb(
    store_ptr: *mut StoreState,
    host_ptr: *const u8,
    count: u32,
) -> u32 {
    store_atomic_notify_impl(store_ptr, host_ptr, count)
}

#[inline(always)]
fn store_atomic_notify_impl(store_ptr: *mut StoreState, host_ptr: *const u8, count: u32) -> u32 {
    let store = unsafe { &mut *(store_ptr as *mut StoreInner) };
    let Some(sm) = store.find_shared_memory_by_host_ptr(host_ptr) else {
        return 0;
    };
    sm.atomic_notify(host_ptr, count)
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn store_exn_alloc_cb(
    store_ptr: *mut StoreState,
    global_tag_id: u32,
    size_bytes: u32,
) -> *mut u8 {
    store_exn_alloc_impl(store_ptr, global_tag_id, size_bytes)
}

#[cfg(not(target_arch = "x86_64"))]
extern "C" fn store_exn_alloc_cb(
    store_ptr: *mut StoreState,
    global_tag_id: u32,
    size_bytes: u32,
) -> *mut u8 {
    store_exn_alloc_impl(store_ptr, global_tag_id, size_bytes)
}

#[inline(always)]
pub(crate) fn store_exn_alloc_impl(
    store_ptr: *mut StoreState,
    global_tag_id: u32,
    size_bytes: u32,
) -> *mut u8 {
    let store = unsafe { &mut *(store_ptr as *mut StoreInner) };
    let sz = (size_bytes as usize).max(16);
    let Ok(layout) = std::alloc::Layout::from_size_align(sz, 16) else {
        return std::ptr::null_mut();
    };
    let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
    if ptr.is_null() {
        return std::ptr::null_mut();
    }
    // A guest catch compares the Store tag ID in the native exception header.
    unsafe { ptr.cast::<u32>().write(global_tag_id) };
    let traced_fields: Vec<(i32, bool)> = store
        .tags
        .iter()
        .find(|t| t.global_tag_id == global_tag_id)
        .map(|t| {
            t.fields
                .iter()
                .filter(|&&(_, _, rk)| rk == 1 || rk == 2)
                .map(|&(_, foff, rk)| (foff, rk == 2))
                .collect()
        })
        .unwrap_or_default();
    let has_traced = !traced_fields.is_empty();
    let idx = store.gc.exn_objects.len();
    store.gc.exn_by_ptr.insert(ptr as usize, idx);
    store.gc.exn_objects.push(StoreExnBox {
        ptr,
        layout,
        global_tag_id,
        traced_fields,
    });
    if has_traced {
        store.gc.exn_objects_may_have_young = true;
    }
    ptr
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn store_table_grow_cb(
    store_ptr: *mut StoreState,
    table_desc: *mut StoreTableDesc,
    init_val: u64,
    delta: u64,
) -> u64 {
    store_table_grow_impl(store_ptr, table_desc, init_val, delta)
}

#[cfg(not(target_arch = "x86_64"))]
extern "C" fn store_table_grow_cb(
    store_ptr: *mut StoreState,
    table_desc: *mut StoreTableDesc,
    init_val: u64,
    delta: u64,
) -> u64 {
    store_table_grow_impl(store_ptr, table_desc, init_val, delta)
}

#[inline(always)]
fn store_table_grow_impl(
    store_ptr: *mut StoreState,
    table_desc: *mut StoreTableDesc,
    init_val: u64,
    delta: u64,
) -> u64 {
    let store = unsafe { &mut *(store_ptr as *mut StoreInner) };
    let limit = store.table_elements_limit;
    let target = table_desc as usize;
    for tbl in &mut store.tables {
        if (tbl.desc.as_ref() as *const StoreTableDesc as usize) == target {
            return tbl.grow(init_val, delta, limit).unwrap_or(u64::MAX);
        }
    }
    u64::MAX
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn store_host_call_cb(
    store_ptr: *mut StoreState,
    host_func_id: u32,
    args_ptr: *const u64,
    rets_ptr: *mut u64,
) -> u32 {
    store_host_call_impl(store_ptr, host_func_id, args_ptr, rets_ptr)
}

#[cfg(not(target_arch = "x86_64"))]
extern "C" fn store_host_call_cb(
    store_ptr: *mut StoreState,
    host_func_id: u32,
    args_ptr: *const u64,
    rets_ptr: *mut u64,
) -> u32 {
    store_host_call_impl(store_ptr, host_func_id, args_ptr, rets_ptr)
}

#[inline(always)]
fn store_host_call_impl(
    store_ptr: *mut StoreState,
    host_func_id: u32,
    args_ptr: *const u64,
    rets_ptr: *mut u64,
) -> u32 {
    let store = unsafe { &mut *(store_ptr as *mut StoreInner) };
    let Some(entry) = store.host_funcs.get(host_func_id as usize) else {
        store.pending_host_error = Some(Error::msg(format!(
            "invalid host function id {host_func_id}"
        )));
        store.state.last_trap_code = TRAP_HOST_STORED_ERROR;
        return TRAP_HOST_STORED_ERROR;
    };
    // SAFETY: `store.host_funcs` is append-only for the lifetime of `StoreInner`,
    // so the `Arc`-owned callback at `cb_ptr` remains alive at a stable address
    // even if the callback re-entrantly registers new host functions.
    let cb_ptr = Arc::as_ptr(&entry.cb);
    let user_data = store.user_data_ptr;

    let prev_caller = store.active_caller;
    store.active_caller = ActiveCaller::Unresolved {
        gc_stack_chain: store.state.gc_stack_chain as usize,
        entry: store
            .active_entry_instance
            .and_then(|idx| u32::try_from(idx).ok())
            .filter(|&idx| idx != NO_INSTANCE)
            .unwrap_or(NO_INSTANCE),
    };

    let fuel_was_active = if let Some(loaded) = store.fuel_active_loaded.take() {
        store.sync_fuel_from_guest(loaded);
        true
    } else {
        false
    };

    let _mpk_escape = crate::mpk::PkeyHostEscapeGuard::enter(store.mpk_pkey());
    let _cont_boundary = crate::cont::ContBoundaryGuard::enter();
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        (&*cb_ptr)(store as *mut StoreInner, user_data, args_ptr, rets_ptr)
    }));
    drop(_cont_boundary);
    drop(_mpk_escape);

    let store = unsafe { &mut *(store_ptr as *mut StoreInner) };
    store.active_caller = prev_caller;
    if fuel_was_active {
        let reloaded = store.sync_fuel_to_guest();
        store.fuel_active_loaded = Some(reloaded);
    }

    match res {
        Ok(Ok(())) => 0,
        Ok(Err(err)) => {
            if let Some(sig) = err.downcast_ref::<ThrownExnSignal>() {
                store.state.exn_active_ptr = sig.exn_ptr;
                u32::from(INTERNAL_EXN_SIGNAL)
            } else {
                let err = if err.wasm_backtrace().is_none() && store.state.gc_stack_chain != 0 {
                    let bt =
                        store.capture_live_stack_backtrace(0, 0, store.state.gc_stack_chain, None);
                    err.with_wasm_backtrace(bt)
                } else {
                    err
                };
                store.pending_host_error = Some(err);
                store.state.last_trap_code = TRAP_HOST_STORED_ERROR;
                TRAP_HOST_STORED_ERROR
            }
        }
        Err(payload) => {
            store.pending_host_panic = Some(payload);
            store.state.last_trap_code = TRAP_HOST_PANIC;
            TRAP_HOST_PANIC
        }
    }
}

// =========================================================================
// Public `Store<T>`, `StoreContext`, `StoreContextMut`, `AsContext`, `AsContextMut`
// =========================================================================

pub struct Store<T> {
    pub(crate) data: Box<T>,
    pub(crate) inner: Box<StoreInner>,
}

impl<T> Store<T> {
    pub fn new(engine: &Engine, data: T) -> Self {
        let mut boxed_data = Box::new(data);
        let data_ptr = (boxed_data.as_mut() as *mut T).cast::<()>();
        let inner = StoreInner::new(engine, data_ptr).expect("Store::new allocation failed");
        Self {
            data: boxed_data,
            inner,
        }
    }

    pub fn try_new(engine: &Engine, data: T) -> Result<Self> {
        let mut boxed_data = Box::new(data);
        let data_ptr = (boxed_data.as_mut() as *mut T).cast::<()>();
        let inner = StoreInner::new(engine, data_ptr)?;
        Ok(Self {
            data: boxed_data,
            inner,
        })
    }

    pub fn engine(&self) -> &Engine {
        &self.inner.engine
    }

    pub fn data(&self) -> &T {
        &self.data
    }

    pub fn data_mut(&mut self) -> &mut T {
        &mut self.data
    }

    pub fn into_data(self) -> T {
        *self.data
    }

    pub fn gc_count(&self) -> u64 {
        self.inner.state.gc_count
    }

    pub fn gc_minor_count(&self) -> u64 {
        self.inner.gc.minor_gc_count
    }

    pub fn gc_major_count(&self) -> u64 {
        self.inner.gc.major_gc_count
    }

    pub fn gc_weak_retire_count(&self) -> u64 {
        self.inner.gc.weak_retire_count
    }

    pub fn limiter(&mut self, mut limiter: impl FnMut(&mut T) -> &mut StoreLimits) {
        let limits = limiter(&mut self.data).clone();
        self.inner.apply_limits(&limits);
    }

    pub fn interrupt_handle(&self) -> InterruptHandle {
        self.inner.interrupt.clone()
    }

    /// Returns clones of all [`SharedMemory`] handles currently referenced by instances in this
    /// `Store`.
    pub fn shared_memories(&self) -> Vec<SharedMemory> {
        self.inner
            .shared_memories
            .iter()
            .map(|inner| SharedMemory {
                inner: Arc::clone(inner),
            })
            .collect()
    }

    #[doc(hidden)]
    pub fn store_id(&self) -> u64 {
        self.inner.id
    }

    /// Registers a private linear memory with this Store's fault-based `InterruptHandle`.
    pub fn interrupt_on_memory(&mut self, memory: &crate::instance::Memory) -> Result<()> {
        if memory.store_id != self.inner.id {
            return Err(Error::msg("Memory belongs to another Store"));
        }
        let mem = &self.inner.memories[memory.index];
        let base = mem.desc.base as usize;
        let len = mem.desc.len_bytes.load(Ordering::Acquire) as usize;
        self.inner.interrupt.set_region(base, len);
        Ok(())
    }

    pub fn gc(&mut self, _why: Option<&str>) -> Result<()> {
        crate::gc::reclaim_unreachable_continuations(&mut self.inner);
        unsafe { collect_store_gc(&mut self.inner, 0, 0, true).map_err(Error::from) }
    }

    /// Advances an incremental tri-color SATB Major GC marking cycle by at most `max_objects`
    /// Old-gen objects.
    ///
    /// Returns `Ok(true)` when marking finishes and the final STW remark + in-place sweep runs,
    /// or `Ok(false)` when additional slices remain before sweep.
    pub fn gc_incremental_step(&mut self, max_objects: usize) -> Result<bool> {
        if self.inner.gc.arena_base == 0 {
            return Ok(true);
        }
        unsafe { incremental_mark_step(&mut self.inner, max_objects, 0, 0).map_err(Error::from) }
    }

    /// Returns physical pages of the warm inactive GC semi-space to the OS without running a collection.
    /// Useful when an isolate transitions to idle so active throughput keeps zero-syscall warm flips
    /// while idle isolates shed inactive semi-space RSS.
    pub fn reclaim_inactive_gc_space(&mut self) {
        if self.inner.gc.arena_base == 0 {
            return;
        }
        let nursery_empty = self.inner.state.gc_alloc_ptr == self.inner.gc.nursery_base();
        self.inner.gc.reclaim_inactive_space(nursery_empty);
        if nursery_empty {
            self.inner.state.gc_alloc_limit = self.inner.gc.nursery_limit();
        }
    }

    pub fn gc_heap_capacity(&self) -> usize {
        self.inner.gc.heap_capacity()
    }

    /// Returns the total number of incremental tri-color GC marking/sweeping slices completed on this Store.
    pub fn gc_incremental_slices(&self) -> u64 {
        self.inner.gc.inc_slices_completed
    }

    /// Returns the total number of incremental Old-gen sweep slices completed on this Store.
    pub fn gc_incremental_sweep_slices(&self) -> u64 {
        self.inner.gc.inc_sweep_slices_completed
    }

    /// Returns the exact number of live bytes currently held in Old Space.
    pub fn gc_old_live_bytes(&self) -> usize {
        self.inner.gc.old_live_bytes
    }

    /// Returns total bytes currently tracked in Old Space's coalesced free-list.
    pub fn gc_old_free_bytes(&self) -> usize {
        self.inner.gc.old_free_lists.total_free_bytes
    }

    /// Returns total committed virtual-memory bytes across both Old semi-spaces (`OLD_A + OLD_B`).
    pub fn gc_old_committed_bytes(&self) -> usize {
        self.inner.gc.old_a_commit + self.inner.gc.old_b_commit
    }

    /// Returns the current Young Nursery capacity in bytes.
    pub fn gc_nursery_capacity(&self) -> usize {
        self.inner.gc.nursery_cap
    }

    /// Returns the x86-64 Linux hardware Memory Protection Key (`1..=15`) assigned to this Store's
    /// private linear memories, or `None` when MPK isolation is disabled/unavailable.
    pub fn mpk_pkey(&self) -> Option<u8> {
        self.inner.mpk_pkey()
    }

    /// Captures a shareable binary snapshot of this Store's compacted GC heap, globals,
    /// linear memories, tables, and weak/ephemeron entries, plus `extra_roots`.
    pub fn capture_snapshot<R: crate::gc::RootedRef<crate::gc::EqRef>>(
        &mut self,
        extra_roots: &[R],
    ) -> Result<crate::snapshot::StoreSnapshot> {
        crate::snapshot::capture_store_snapshot(&mut self.inner, extra_roots)
    }

    /// Captures a shareable binary snapshot like [`Self::capture_snapshot`], invoking
    /// `encode_extern` to serialize each live host `ExternRef` payload into portable bytes.
    pub fn capture_snapshot_with_externs<R, F>(
        &mut self,
        extra_roots: &[R],
        encode_extern: F,
    ) -> Result<crate::snapshot::StoreSnapshot>
    where
        R: crate::gc::RootedRef<crate::gc::EqRef>,
        F: FnMut(&dyn std::any::Any) -> Result<Vec<u8>>,
    {
        crate::snapshot::capture_store_snapshot_with_externs(
            &mut self.inner,
            extra_roots,
            encode_extern,
        )
    }

    /// Restores a previously captured [`StoreSnapshot`](crate::snapshot::StoreSnapshot) into
    /// this freshly instantiated Store, rebasing all GC heap pointers and `StoreFuncRef`s.
    pub fn restore_snapshot(
        &mut self,
        snapshot: &crate::snapshot::StoreSnapshot,
    ) -> Result<Vec<crate::gc::OwnedRooted<crate::gc::EqRef>>> {
        crate::snapshot::restore_store_snapshot(&mut self.inner, snapshot)
    }

    /// Restores a previously captured [`StoreSnapshot`](crate::snapshot::StoreSnapshot),
    /// invoking `decode_extern` to reconstruct each serialized host `ExternRef` payload.
    pub fn restore_snapshot_with_externs<F>(
        &mut self,
        snapshot: &crate::snapshot::StoreSnapshot,
        decode_extern: F,
    ) -> Result<Vec<crate::gc::OwnedRooted<crate::gc::EqRef>>>
    where
        F: FnMut(
            &crate::snapshot::SnapshotRestoreContext,
            &[u8],
        ) -> Result<Box<dyn std::any::Any + Send + Sync>>,
    {
        crate::snapshot::restore_store_snapshot_with_externs(
            &mut self.inner,
            snapshot,
            decode_extern,
        )
    }

    /// Rebinds a [`GcEphemeron`](crate::gc::GcEphemeron) handle captured from a snapshot's
    /// source Store so it addresses the restored slot in this Store.
    pub fn rebind_ephemeron(&self, entry: crate::gc::GcEphemeron) -> crate::gc::GcEphemeron {
        crate::snapshot::rebind_ephemeron(&self.inner, entry)
    }

    /// Rebinds a [`WeakAnyRef`](crate::gc::WeakAnyRef) handle captured from a snapshot's
    /// source Store so it addresses the restored slot in this Store.
    pub fn rebind_weak_ref(&self, weak: crate::gc::WeakAnyRef) -> crate::gc::WeakAnyRef {
        crate::snapshot::rebind_weak_ref(&self.inner, weak)
    }

    /// Reconstructs a [`GcEphemeron`](crate::gc::GcEphemeron) bound to this Store from
    /// serialized `(slot_idx, generation)` parts after [`Self::restore_snapshot`].
    pub fn ephemeron_from_raw_parts(
        &self,
        slot_idx: u32,
        generation: u32,
    ) -> crate::gc::GcEphemeron {
        crate::gc::GcEphemeron {
            store_id: self.inner.id,
            slot_idx,
            generation: self
                .inner
                .gc
                .snapshot_ephemeron_generations
                .resolve(slot_idx, generation),
        }
    }

    /// Reconstructs a [`WeakAnyRef`](crate::gc::WeakAnyRef) bound to this Store from
    /// serialized `(slot_idx, generation)` parts after [`Self::restore_snapshot`].
    pub fn weak_ref_from_raw_parts(&self, slot_idx: u32, generation: u32) -> crate::gc::WeakAnyRef {
        crate::gc::WeakAnyRef {
            store_id: self.inner.id,
            slot_idx,
            generation: self
                .inner
                .gc
                .snapshot_weak_generations
                .resolve(slot_idx, generation),
        }
    }

    /// Returns the number of Wasm module instances instantiated in this Store.
    pub fn instance_count(&self) -> usize {
        self.inner.instances.len()
    }

    /// Returns a clone of the [`Module`] backing instance `index`, if any.
    pub fn instance_module(&self, index: usize) -> Option<crate::module::Module> {
        self.inner.instances.get(index).map(|i| i.module.clone())
    }

    pub fn throw<R>(&mut self, exn: Rooted<ExnRef>) -> Result<R> {
        let ptr = exn.read_abi_word(&self.inner)?;
        Err(Error::new(ThrownExnSignal { exn_ptr: ptr }))
    }

    pub fn take_pending_exception(&mut self) -> Option<Rooted<ExnRef>> {
        let ptr = self.inner.pending_exn_ptr.take()?;
        Some(Rooted::from_abi_word(&mut self.inner, ptr, false, true))
    }

    pub fn set_fuel(&mut self, fuel: u64) -> Result<()> {
        if !self.inner.engine.config().consume_fuel {
            return Err(Error::msg(
                "fuel consumption is not configured on this Store",
            ));
        }
        self.inner.fuel = Some(fuel);
        Ok(())
    }

    pub fn get_fuel(&self) -> Result<u64> {
        if !self.inner.engine.config().consume_fuel {
            return Err(Error::msg(
                "fuel consumption is not configured on this Store",
            ));
        }
        self.inner
            .fuel
            .ok_or_else(|| Error::msg("fuel consumption is not configured on this Store"))
    }

    /// Configures the cooperative async yield interval (in native fuel units) for
    /// [`crate::TypedFunc::call_async`].
    ///
    /// When `Some(interval)` is set (requiring `Config::consume_fuel(true)` and `interval > 0`),
    /// long or infinite native Wasm loops cooperatively yield `Poll::Pending` back to the host
    /// async executor every `interval` fuel units and resume transparently on the next poll
    /// without losing register or WasmGC state. Pass `None` to disable periodic fuel yielding.
    pub fn fuel_async_yield_interval(&mut self, interval: Option<u64>) -> Result<()> {
        if !self.inner.engine.config().consume_fuel {
            return Err(Error::msg(
                "fuel consumption is not configured on this Store",
            ));
        }
        if interval == Some(0) {
            return Err(Error::msg(
                "fuel_async_yield_interval must be greater than zero",
            ));
        }
        self.inner.fuel_async_yield_interval = interval;
        Ok(())
    }

    /// Sets this Store's epoch deadline to `ticks_beyond_current` ticks past the Engine's
    /// current epoch. When `Config::epoch_interruption(true)` is enabled and
    /// `Engine::increment_epoch()` reaches or passes this deadline, active native loops trap
    /// with `Trap::Interrupt` and subsequent guest entries are rejected until a higher deadline
    /// is configured.
    pub fn set_epoch_deadline(&mut self, ticks_beyond_current: u64) {
        self.inner.set_epoch_deadline(ticks_beyond_current);
    }
}

pub struct StoreContext<'a, T> {
    pub(crate) inner: &'a StoreInner,
    pub(crate) data: &'a T,
}

impl<T> Clone for StoreContext<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> Copy for StoreContext<'_, T> {}

impl<'a, T> StoreContext<'a, T> {
    pub fn engine(&self) -> &Engine {
        &self.inner.engine
    }

    pub fn data(&self) -> &'a T {
        self.data
    }

    pub fn interrupt_handle(&self) -> InterruptHandle {
        self.inner.interrupt.clone()
    }

    /// Returns clones of all [`SharedMemory`] handles currently referenced by instances in this
    /// `Store`.
    pub fn shared_memories(&self) -> Vec<SharedMemory> {
        self.inner
            .shared_memories
            .iter()
            .map(|inner| SharedMemory {
                inner: Arc::clone(inner),
            })
            .collect()
    }

    #[doc(hidden)]
    pub fn store_id(&self) -> u64 {
        self.inner.id
    }

    pub fn gc_heap_capacity(&self) -> usize {
        self.inner.gc.heap_capacity()
    }

    /// Returns the total number of incremental tri-color GC marking/sweeping slices completed on this Store.
    pub fn gc_incremental_slices(&self) -> u64 {
        self.inner.gc.inc_slices_completed
    }

    /// Returns the total number of incremental Old-gen sweep slices completed on this Store.
    pub fn gc_incremental_sweep_slices(&self) -> u64 {
        self.inner.gc.inc_sweep_slices_completed
    }

    /// Returns the exact number of live bytes currently held in Old Space.
    pub fn gc_old_live_bytes(&self) -> usize {
        self.inner.gc.old_live_bytes
    }

    /// Returns total bytes currently tracked in Old Space's coalesced free-list.
    pub fn gc_old_free_bytes(&self) -> usize {
        self.inner.gc.old_free_lists.total_free_bytes
    }

    /// Returns total committed virtual-memory bytes across both Old semi-spaces (`OLD_A + OLD_B`).
    pub fn gc_old_committed_bytes(&self) -> usize {
        self.inner.gc.old_a_commit + self.inner.gc.old_b_commit
    }

    /// Returns the current Young Nursery capacity in bytes.
    pub fn gc_nursery_capacity(&self) -> usize {
        self.inner.gc.nursery_cap
    }

    /// Returns the x86-64 Linux hardware Memory Protection Key (`1..=15`) assigned to this Store's
    /// private linear memories, or `None` when MPK isolation is disabled/unavailable.
    pub fn mpk_pkey(&self) -> Option<u8> {
        self.inner.mpk_pkey()
    }

    pub fn get_fuel(&self) -> Result<u64> {
        if !self.inner.engine.config().consume_fuel {
            return Err(Error::msg(
                "fuel consumption is not configured on this Store",
            ));
        }
        self.inner
            .fuel
            .ok_or_else(|| Error::msg("fuel consumption is not configured on this Store"))
    }
}

pub struct StoreContextMut<'a, T> {
    pub(crate) inner: &'a mut StoreInner,
    pub(crate) data: &'a mut T,
    pub(crate) _marker: PhantomData<&'a mut Store<T>>,
}

impl<'a, T> StoreContextMut<'a, T> {
    pub fn engine(&self) -> &Engine {
        &self.inner.engine
    }

    pub fn data(&self) -> &T {
        self.data
    }

    pub fn data_mut(&mut self) -> &mut T {
        self.data
    }

    pub fn interrupt_handle(&self) -> InterruptHandle {
        self.inner.interrupt.clone()
    }

    /// Returns clones of all [`SharedMemory`] handles currently referenced by instances in this
    /// `Store`.
    pub fn shared_memories(&self) -> Vec<SharedMemory> {
        self.inner
            .shared_memories
            .iter()
            .map(|inner| SharedMemory {
                inner: Arc::clone(inner),
            })
            .collect()
    }

    #[doc(hidden)]
    pub fn store_id(&self) -> u64 {
        self.inner.id
    }

    pub fn gc(&mut self, _why: Option<&str>) -> Result<()> {
        crate::gc::reclaim_unreachable_continuations(self.inner);
        unsafe { collect_store_gc(self.inner, 0, 0, true).map_err(Error::from) }
    }

    /// Advances an incremental tri-color SATB Major GC marking cycle by at most `max_objects`
    /// Old-gen objects.
    pub fn gc_incremental_step(&mut self, max_objects: usize) -> Result<bool> {
        unsafe { incremental_mark_step(self.inner, max_objects, 0, 0).map_err(Error::from) }
    }

    pub fn gc_heap_capacity(&self) -> usize {
        self.inner.gc.heap_capacity()
    }

    /// Returns the total number of incremental tri-color GC marking/sweeping slices completed on this Store.
    pub fn gc_incremental_slices(&self) -> u64 {
        self.inner.gc.inc_slices_completed
    }

    /// Returns the total number of incremental Old-gen sweep slices completed on this Store.
    pub fn gc_incremental_sweep_slices(&self) -> u64 {
        self.inner.gc.inc_sweep_slices_completed
    }

    /// Returns the exact number of live bytes currently held in Old Space.
    pub fn gc_old_live_bytes(&self) -> usize {
        self.inner.gc.old_live_bytes
    }

    /// Returns total bytes currently tracked in Old Space's coalesced free-list.
    pub fn gc_old_free_bytes(&self) -> usize {
        self.inner.gc.old_free_lists.total_free_bytes
    }

    /// Returns total committed virtual-memory bytes across both Old semi-spaces (`OLD_A + OLD_B`).
    pub fn gc_old_committed_bytes(&self) -> usize {
        self.inner.gc.old_a_commit + self.inner.gc.old_b_commit
    }

    /// Returns the current Young Nursery capacity in bytes.
    pub fn gc_nursery_capacity(&self) -> usize {
        self.inner.gc.nursery_cap
    }

    /// Returns the x86-64 Linux hardware Memory Protection Key (`1..=15`) assigned to this Store's
    /// private linear memories, or `None` when MPK isolation is disabled/unavailable.
    pub fn mpk_pkey(&self) -> Option<u8> {
        self.inner.mpk_pkey()
    }

    pub fn set_fuel(&mut self, fuel: u64) -> Result<()> {
        if !self.inner.engine.config().consume_fuel {
            return Err(Error::msg(
                "fuel consumption is not configured on this Store",
            ));
        }
        self.inner.fuel = Some(fuel);
        Ok(())
    }

    pub fn get_fuel(&self) -> Result<u64> {
        if !self.inner.engine.config().consume_fuel {
            return Err(Error::msg(
                "fuel consumption is not configured on this Store",
            ));
        }
        self.inner
            .fuel
            .ok_or_else(|| Error::msg("fuel consumption is not configured on this Store"))
    }

    pub fn throw<R>(&mut self, exn: Rooted<ExnRef>) -> Result<R> {
        let ptr = exn.read_abi_word(self.inner)?;
        Err(Error::new(ThrownExnSignal { exn_ptr: ptr }))
    }

    /// Sets this Store's epoch deadline to `ticks_beyond_current` ticks past the Engine's
    /// current epoch.
    pub fn set_epoch_deadline(&mut self, ticks_beyond_current: u64) {
        self.inner.set_epoch_deadline(ticks_beyond_current);
    }

    pub(crate) fn split_data_and_inner_mut(&mut self) -> (&mut T, &mut StoreInner) {
        (self.data, self.inner)
    }
}

pub trait AsContext {
    type Data;
    fn as_context(&self) -> StoreContext<'_, Self::Data>;
    #[doc(hidden)]
    fn as_store_inner(&self) -> &StoreInner;
}

pub trait AsContextMut: AsContext {
    fn as_context_mut(&mut self) -> StoreContextMut<'_, Self::Data>;
    #[doc(hidden)]
    fn as_store_inner_mut(&mut self) -> &mut StoreInner;
}

impl<T> AsContext for Store<T> {
    type Data = T;
    fn as_context(&self) -> StoreContext<'_, T> {
        StoreContext {
            inner: &self.inner,
            data: &self.data,
        }
    }
    fn as_store_inner(&self) -> &StoreInner {
        &self.inner
    }
}

impl<T> AsContextMut for Store<T> {
    fn as_context_mut(&mut self) -> StoreContextMut<'_, T> {
        StoreContextMut {
            inner: &mut self.inner,
            data: &mut self.data,
            _marker: PhantomData,
        }
    }
    fn as_store_inner_mut(&mut self) -> &mut StoreInner {
        &mut self.inner
    }
}

impl<T> AsContext for StoreContext<'_, T> {
    type Data = T;
    fn as_context(&self) -> StoreContext<'_, T> {
        *self
    }
    fn as_store_inner(&self) -> &StoreInner {
        self.inner
    }
}

impl<T> AsContext for StoreContextMut<'_, T> {
    type Data = T;
    fn as_context(&self) -> StoreContext<'_, T> {
        StoreContext {
            inner: self.inner,
            data: self.data,
        }
    }
    fn as_store_inner(&self) -> &StoreInner {
        self.inner
    }
}

impl<T> AsContextMut for StoreContextMut<'_, T> {
    fn as_context_mut(&mut self) -> StoreContextMut<'_, T> {
        StoreContextMut {
            inner: self.inner,
            data: self.data,
            _marker: PhantomData,
        }
    }
    fn as_store_inner_mut(&mut self) -> &mut StoreInner {
        self.inner
    }
}

impl<S: AsContext + ?Sized> AsContext for &S {
    type Data = S::Data;
    fn as_context(&self) -> StoreContext<'_, Self::Data> {
        (**self).as_context()
    }
    fn as_store_inner(&self) -> &StoreInner {
        (**self).as_store_inner()
    }
}

impl<S: AsContext + ?Sized> AsContext for &mut S {
    type Data = S::Data;
    fn as_context(&self) -> StoreContext<'_, Self::Data> {
        (**self).as_context()
    }
    fn as_store_inner(&self) -> &StoreInner {
        (**self).as_store_inner()
    }
}

impl<S: AsContextMut + ?Sized> AsContextMut for &mut S {
    fn as_context_mut(&mut self) -> StoreContextMut<'_, Self::Data> {
        (**self).as_context_mut()
    }
    fn as_store_inner_mut(&mut self) -> &mut StoreInner {
        (**self).as_store_inner_mut()
    }
}

impl<'a, T> From<&'a Store<T>> for StoreContext<'a, T> {
    fn from(s: &'a Store<T>) -> Self {
        StoreContext {
            inner: &s.inner,
            data: &s.data,
        }
    }
}

impl<'a, T> From<&'a mut Store<T>> for StoreContext<'a, T> {
    fn from(s: &'a mut Store<T>) -> Self {
        StoreContext {
            inner: &s.inner,
            data: &s.data,
        }
    }
}

impl<'a, T> From<&'a mut Store<T>> for StoreContextMut<'a, T> {
    fn from(s: &'a mut Store<T>) -> Self {
        StoreContextMut {
            inner: &mut s.inner,
            data: &mut s.data,
            _marker: PhantomData,
        }
    }
}

impl<'a, T> From<&'a StoreContext<'_, T>> for StoreContext<'a, T> {
    fn from(s: &'a StoreContext<'_, T>) -> Self {
        StoreContext {
            inner: s.inner,
            data: s.data,
        }
    }
}

impl<'a, T> From<&'a StoreContextMut<'_, T>> for StoreContext<'a, T> {
    fn from(s: &'a StoreContextMut<'_, T>) -> Self {
        StoreContext {
            inner: s.inner,
            data: s.data,
        }
    }
}

impl<'a, T> From<&'a mut StoreContextMut<'_, T>> for StoreContext<'a, T> {
    fn from(s: &'a mut StoreContextMut<'_, T>) -> Self {
        StoreContext {
            inner: s.inner,
            data: s.data,
        }
    }
}

impl<'a, S: AsContextMut> From<&'a crate::gc::RootScope<'_, S>> for StoreContext<'a, S::Data> {
    fn from(s: &'a crate::gc::RootScope<'_, S>) -> Self {
        s.store.as_context()
    }
}

impl<'a, S: AsContextMut> From<&'a mut crate::gc::RootScope<'_, S>> for StoreContext<'a, S::Data> {
    fn from(s: &'a mut crate::gc::RootScope<'_, S>) -> Self {
        s.store.as_context()
    }
}

impl<'a, S: AsContextMut> From<&'a mut crate::gc::RootScope<'_, S>>
    for StoreContextMut<'a, S::Data>
{
    fn from(s: &'a mut crate::gc::RootScope<'_, S>) -> Self {
        s.store.as_context_mut()
    }
}
