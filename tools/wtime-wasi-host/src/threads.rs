//! Multi-threaded `wasi:threads` (`wasi::thread-spawn`) host runtime for [`wtime_aot_host`].
//!
//! Implements the WebAssembly `wasi-threads` ABI:
//! - Guest import: `("wasi", "thread-spawn")` with core signature `(i32) -> i32`
//!   (`start_arg -> tid`, returning positive `tid >= 1` on success or `-1` on failure).
//! - Guest thread entry export: `"wasi_thread_start"` with core signature `(i32, i32) -> ()`
//!   (`(tid, start_arg)`).
//!
//! Each spawned guest thread runs on a dedicated OS thread with its own [`wtime_aot_host::Store`]
//! created on the same [`wtime_aot_host::Engine`], performs a synchronous startup handshake
//! (`Store` creation, optional fuel/store initialization, module instantiation, and
//! `wasi_thread_start` lookup) before returning a positive TID to the parent, shares the parent's
//! [`wtime_aot_host::SharedMemory`] (and optionally a synchronized [`crate::WasiHostCtx`]
//! descriptor table via [`crate::WasiHostCtx::clone_for_thread`]), enforces
//! [`WasiThreadsConfig::max_threads`], initiates process-wide termination when any child thread
//! traps or invokes `proc_exit` (interrupting the parent and all sibling stores and waking blocked
//! `memory.atomic.wait32`/`wait64` waiters), and joins deterministically via
//! [`WasiThreadsCtx::join_all_threads`] (and automatically on owner [`Drop`]).

use std::collections::{HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak, mpsc};
use std::thread::{self, JoinHandle, ThreadId};

use wtime_aot_host::{
    AsContext, Caller, Engine, Error, Extern, ExternType, InterruptHandle, Linker, Module,
    Result as HostResult, SharedMemory, Store, Trap, ValType,
};

use crate::{WasiExit, WasiHostCtx};

/// Standard `wasi-threads` import module name (`"wasi"`).
pub const WASI_THREADS_MODULE: &str = "wasi";

/// Standard `wasi-threads` spawn import function name (`"thread-spawn"`).
pub const WASI_THREAD_SPAWN: &str = "thread-spawn";

/// Standard `wasi-threads` child thread entry export name (`"wasi_thread_start"`).
pub const WASI_THREAD_START: &str = "wasi_thread_start";

/// Default maximum number of concurrently active child guest threads.
pub const DEFAULT_MAX_WASI_THREADS: usize = 16;

/// Maximum valid positive `wasi-threads` thread ID (`2^29 - 1 = 0x1fff_ffff`).
const MAX_VALID_TID_INCLUSIVE: i32 = 0x1fff_ffff;

/// Configuration for the `wasi:threads` host runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WasiThreadsConfig {
    /// Maximum number of concurrently running child threads allowed per [`WasiThreadsCtx`].
    ///
    /// When the active child count reaches `max_threads`, `wasi::thread-spawn` returns `-1`
    /// cleanly without panicking or spawning an OS thread.
    pub max_threads: usize,
    /// Optional OS thread stack size in bytes for spawned guest threads (`None` uses OS default).
    pub stack_size: Option<usize>,
    /// Optional initial fuel budget granted to each spawned child [`Store`] before instantiation
    /// when the [`Engine`] has `consume_fuel(true)` enabled.
    pub child_fuel: Option<u64>,
}

impl Default for WasiThreadsConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl WasiThreadsConfig {
    /// Creates a new configuration with `max_threads = 16`, default OS thread stack size, and
    /// `child_fuel = None`.
    pub fn new() -> Self {
        Self {
            max_threads: DEFAULT_MAX_WASI_THREADS,
            stack_size: None,
            child_fuel: None,
        }
    }

    /// Sets the maximum number of concurrently running child guest threads.
    pub fn with_max_threads(mut self, max_threads: usize) -> Self {
        self.max_threads = max_threads;
        self
    }

    /// Sets the OS thread stack size in bytes for spawned child guest threads.
    pub fn with_stack_size(mut self, bytes: usize) -> Self {
        self.stack_size = Some(bytes);
        self
    }

    /// Configures the initial fuel budget granted to each spawned child [`Store`] before
    /// instantiation when `Config::consume_fuel(true)` is active on the [`Engine`].
    pub fn with_child_fuel(mut self, fuel: Option<u64>) -> Self {
        self.child_fuel = fuel;
        self
    }
}

/// Captured trap or host failure from a spawned `wasi:threads` child guest thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WasiThreadError {
    /// Thread ID (`>= 1`) assigned to the child guest thread.
    pub tid: i32,
    /// Human-readable description of the guest trap or host error.
    pub message: String,
}

/// Process-wide termination reason initiated by a `wasi:threads` child thread.
///
/// Per the `wasi-threads` specification, either a trap/host panic or a `proc_exit` call in any
/// thread terminates the entire guest process: the parent and all sibling [`Store`]s are
/// interrupted, blocked `memory.atomic.wait32`/`wait64` waiters on tracked [`SharedMemory`]
/// handles are woken, and subsequent `wasi::thread-spawn` calls return `-1`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WasiThreadTermination {
    /// A child thread terminated the guest process via `wasi_snapshot_preview1::proc_exit`.
    Exit {
        /// Thread ID (`>= 1`) of the child thread that invoked `proc_exit`.
        tid: i32,
        /// Exit status code passed to `proc_exit`.
        code: i32,
    },
    /// A child thread terminated the guest process due to a Wasm trap, host error, or panic.
    Trap(WasiThreadError),
}

struct SpawnState {
    active_threads: usize,
    in_flight_spawns: usize,
    next_tid: i32,
    live_tids: HashSet<i32>,
    child_thread_ids: HashSet<ThreadId>,
    handles: Vec<JoinHandle<()>>,
    terminated: bool,
}

impl SpawnState {
    fn new() -> Self {
        Self {
            active_threads: 0,
            in_flight_spawns: 0,
            next_tid: 1,
            live_tids: HashSet::new(),
            child_thread_ids: HashSet::new(),
            handles: Vec::new(),
            terminated: false,
        }
    }

    /// Allocates a unique positive TID strictly within `1..=0x1fff_ffff`, wrapping cleanly and
    /// skipping any currently live TID. Returns `None` if all valid TIDs are currently in use.
    fn allocate_tid(&mut self) -> Option<i32> {
        self.allocate_tid_with_max(MAX_VALID_TID_INCLUSIVE)
    }

    fn allocate_tid_with_max(&mut self, max_tid: i32) -> Option<i32> {
        if max_tid < 1 || self.live_tids.len() >= max_tid as usize {
            return None;
        }
        let start = if (1..=max_tid).contains(&self.next_tid) {
            self.next_tid
        } else {
            1
        };
        let mut candidate = start;
        loop {
            if self.live_tids.insert(candidate) {
                self.next_tid = if candidate == max_tid {
                    1
                } else {
                    candidate + 1
                };
                return Some(candidate);
            }
            candidate = if candidate == max_tid {
                1
            } else {
                candidate + 1
            };
            if candidate == start {
                return None;
            }
        }
    }
}

struct WasiThreadsState {
    max_threads: usize,
    active_threads_atomic: AtomicUsize,
    spawned_total: AtomicUsize,
    terminated: AtomicBool,
    /// Serializes concurrent host joiners so a second `join_all_threads` call never returns
    /// early while child threads are still running.
    join_mu: Mutex<()>,
    spawn: Mutex<SpawnState>,
    spawn_cv: Condvar,
    termination: Mutex<Option<WasiThreadTermination>>,
    store_interrupts: Mutex<HashMap<u64, InterruptHandle>>,
    tracked_memories: Mutex<Vec<SharedMemory>>,
    shared_memory: Mutex<Option<SharedMemory>>,
    wasi_ctx: Mutex<Option<WasiHostCtx>>,
    errors: Mutex<Vec<WasiThreadError>>,
}

impl WasiThreadsState {
    fn new(max_threads: usize) -> Self {
        Self {
            max_threads,
            active_threads_atomic: AtomicUsize::new(0),
            spawned_total: AtomicUsize::new(0),
            terminated: AtomicBool::new(false),
            join_mu: Mutex::new(()),
            spawn: Mutex::new(SpawnState::new()),
            spawn_cv: Condvar::new(),
            termination: Mutex::new(None),
            store_interrupts: Mutex::new(HashMap::new()),
            tracked_memories: Mutex::new(Vec::new()),
            shared_memory: Mutex::new(None),
            wasi_ctx: Mutex::new(None),
            errors: Mutex::new(Vec::new()),
        }
    }

    #[inline]
    fn is_terminated(&self) -> bool {
        self.terminated.load(Ordering::Acquire)
    }

    fn is_child_thread(&self, tid: ThreadId) -> bool {
        self.spawn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .child_thread_ids
            .contains(&tid)
    }

    fn record_error(&self, tid: i32, message: String) {
        let mut errors = self.errors.lock().unwrap_or_else(|e| e.into_inner());
        errors.push(WasiThreadError { tid, message });
    }

    fn recorded_errors(&self) -> Vec<WasiThreadError> {
        self.errors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn track_shared_memories(&self, memories: impl IntoIterator<Item = SharedMemory>) {
        let mut tracked = self
            .tracked_memories
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for sm in memories {
            if !tracked.contains(&sm) {
                tracked.push(sm);
            }
        }
    }

    /// Registers a `Store`'s `InterruptHandle` so process-wide termination interrupts it.
    /// Returns `false` (and immediately interrupts `handle`) if termination has already begun.
    fn register_store_interrupt(&self, store_id: u64, handle: InterruptHandle) -> bool {
        let mut interrupts = self
            .store_interrupts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.terminated.load(Ordering::Acquire) {
            drop(interrupts);
            handle.interrupt();
            return false;
        }
        interrupts.insert(store_id, handle);
        true
    }

    fn unregister_store_interrupt(&self, store_id: u64) {
        self.store_interrupts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&store_id);
    }

    /// Initiates process-wide termination: records the first termination reason (if any), marks
    /// the process terminated so subsequent `thread-spawn` calls return `-1`, interrupts all
    /// registered parent and child Stores, and wakes all blocked `memory.atomic.wait` waiters.
    fn trigger_termination(&self, reason: Option<WasiThreadTermination>) {
        if let Some(reason) = reason {
            let mut slot = self.termination.lock().unwrap_or_else(|e| e.into_inner());
            if slot.is_none() {
                *slot = Some(reason);
            }
        }
        self.terminated.store(true, Ordering::Release);
        {
            let mut sp = self.spawn.lock().unwrap_or_else(|e| e.into_inner());
            sp.terminated = true;
            self.spawn_cv.notify_all();
        }
        let handles: Vec<InterruptHandle> = {
            let interrupts = self
                .store_interrupts
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            interrupts.values().cloned().collect()
        };
        for handle in handles {
            handle.interrupt();
        }
        let memories: Vec<SharedMemory> = {
            let tracked = self
                .tracked_memories
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            tracked.clone()
        };
        for sm in memories {
            let _ = sm.notify_all_waiters();
        }
    }

    fn reap_finished_handles(&self) {
        let cur_id = thread::current().id();
        let finished: Vec<JoinHandle<()>> = {
            let mut sp = self.spawn.lock().unwrap_or_else(|e| e.into_inner());
            let mut done = Vec::new();
            let mut i = 0;
            while i < sp.handles.len() {
                if sp.handles[i].is_finished() && sp.handles[i].thread().id() != cur_id {
                    done.push(sp.handles.swap_remove(i));
                } else {
                    i += 1;
                }
            }
            done
        };
        for handle in finished {
            let _ = handle.join();
        }
    }

    fn reserve_spawn_slot(&self, effective_max: usize) -> Option<i32> {
        let mut sp = self.spawn.lock().unwrap_or_else(|e| e.into_inner());
        if sp.terminated || self.terminated.load(Ordering::Acquire) {
            return None;
        }
        if sp.active_threads >= effective_max {
            return None;
        }
        let tid = sp.allocate_tid()?;
        sp.active_threads += 1;
        sp.in_flight_spawns += 1;
        self.active_threads_atomic
            .store(sp.active_threads, Ordering::Release);
        Some(tid)
    }

    fn abort_spawn_before_launch(&self, tid: i32) {
        let mut sp = self.spawn.lock().unwrap_or_else(|e| e.into_inner());
        sp.live_tids.remove(&tid);
        sp.active_threads = sp.active_threads.saturating_sub(1);
        sp.in_flight_spawns = sp.in_flight_spawns.saturating_sub(1);
        self.active_threads_atomic
            .store(sp.active_threads, Ordering::Release);
        self.spawn_cv.notify_all();
    }

    fn finish_spawn_success(&self, handle: JoinHandle<()>) {
        self.spawned_total.fetch_add(1, Ordering::Relaxed);
        let mut sp = self.spawn.lock().unwrap_or_else(|e| e.into_inner());
        sp.handles.push(handle);
        sp.in_flight_spawns = sp.in_flight_spawns.saturating_sub(1);
        self.spawn_cv.notify_all();
    }

    fn finish_spawn_after_reap(&self) {
        let mut sp = self.spawn.lock().unwrap_or_else(|e| e.into_inner());
        sp.in_flight_spawns = sp.in_flight_spawns.saturating_sub(1);
        self.spawn_cv.notify_all();
    }

    fn join_all(&self) -> Vec<WasiThreadError> {
        let cur_id = thread::current().id();
        if self.is_child_thread(cur_id) {
            return self.recorded_errors();
        }
        let _join_guard = self.join_mu.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let batch: Vec<JoinHandle<()>> = {
                let mut sp = self.spawn.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    let mut take = Vec::new();
                    let mut i = 0;
                    while i < sp.handles.len() {
                        if sp.handles[i].thread().id() != cur_id {
                            take.push(sp.handles.swap_remove(i));
                        } else {
                            i += 1;
                        }
                    }
                    if !take.is_empty() {
                        break take;
                    }
                    if sp.in_flight_spawns == 0 {
                        break Vec::new();
                    }
                    sp = self.spawn_cv.wait(sp).unwrap_or_else(|e| e.into_inner());
                }
            };
            if batch.is_empty() {
                break;
            }
            for handle in batch {
                let _ = handle.join();
            }
        }
        self.recorded_errors()
    }
}

/// Host state tracking spawned `wasi:threads` child OS threads, concurrency limits, process-wide
/// termination state, and captured child traps.
///
/// The owning [`WasiThreadsCtx`] automatically joins all spawned child threads when dropped so no
/// background guest thread can outlive the parent context. Child thread stores created via
/// [`WasiThreadsCtx::child_handle`] share the same active-thread budget, TID set, termination
/// coordinator, join registry, and trap log without triggering a self-join or AB-BA sibling join
/// deadlock.
pub struct WasiThreadsCtx {
    state: Arc<WasiThreadsState>,
    is_owner: bool,
}

impl Default for WasiThreadsCtx {
    fn default() -> Self {
        Self::new(WasiThreadsConfig::default())
    }
}

impl WasiThreadsCtx {
    /// Creates an owning [`WasiThreadsCtx`] enforcing `config.max_threads`.
    pub fn new(config: WasiThreadsConfig) -> Self {
        Self {
            state: Arc::new(WasiThreadsState::new(config.max_threads)),
            is_owner: true,
        }
    }

    /// Creates a non-owning child handle sharing the same thread budget, TID allocator,
    /// termination coordinator, join registry, and trap log as `self`.
    ///
    /// Dropping or calling [`Self::join_all_threads`] on a child handle does not block-join
    /// sibling threads (preventing self-join and AB-BA deadlocks).
    pub fn child_handle(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
            is_owner: false,
        }
    }

    /// Registers a [`Store`] (such as the parent thread's store) with this context so any child
    /// trap or `proc_exit` interrupts it and wakes waiters on its tracked [`SharedMemory`]s even
    /// before `wasi::thread-spawn` is invoked.
    pub fn attach_store(&self, store: impl AsContext) {
        let ctx = store.as_context();
        self.state.track_shared_memories(ctx.shared_memories());
        let _ = self
            .state
            .register_store_interrupt(ctx.store_id(), ctx.interrupt_handle());
    }

    /// Attaches a fallback [`SharedMemory`] to supply to child instances when the module declares
    /// a single shared-memory import that was not already defined on the linker.
    pub fn set_shared_memory(&self, memory: SharedMemory) {
        self.state.track_shared_memories([memory.clone()]);
        *self
            .state
            .shared_memory
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(memory);
    }

    /// Returns the fallback [`SharedMemory`] attached via [`Self::set_shared_memory`], if any.
    pub fn shared_memory(&self) -> Option<SharedMemory> {
        self.state
            .shared_memory
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Attaches a shared [`WasiHostCtx`] descriptor-table handle so child store factories can call
    /// [`Self::clone_wasi_ctx`] to inherit the parent's live Preview 1 FD table.
    pub fn set_wasi_ctx(&self, wasi: &WasiHostCtx) {
        *self
            .state
            .wasi_ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(wasi.clone_for_thread());
    }

    /// Returns a sibling [`WasiHostCtx`] sharing the FD table attached via [`Self::set_wasi_ctx`],
    /// if one was configured.
    pub fn clone_wasi_ctx(&self) -> Option<WasiHostCtx> {
        self.state
            .wasi_ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(WasiHostCtx::clone_for_thread)
    }

    /// Returns the configured maximum number of concurrent child threads.
    pub fn max_threads(&self) -> usize {
        self.state.max_threads
    }

    /// Returns the number of currently active (running) child guest threads.
    pub fn active_threads(&self) -> usize {
        self.state.active_threads_atomic.load(Ordering::Acquire)
    }

    /// Returns the cumulative number of child threads successfully spawned by this context.
    pub fn spawned_count(&self) -> usize {
        self.state.spawned_total.load(Ordering::Acquire)
    }

    /// Returns `true` once process-wide termination has been initiated (by a child trap, child
    /// `proc_exit`, or [`Self::terminate_all`]).
    pub fn is_terminated(&self) -> bool {
        self.state.is_terminated()
    }

    /// Returns a clone of the first process-wide termination reason recorded by a child thread
    /// (`proc_exit` or trap), if any.
    pub fn termination(&self) -> Option<WasiThreadTermination> {
        self.state
            .termination
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Takes the first process-wide termination reason recorded by a child thread, leaving the
    /// context marked terminated so subsequent `thread-spawn` calls continue returning `-1`.
    pub fn take_termination(&self) -> Option<WasiThreadTermination> {
        self.state
            .termination
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// Initiates process-wide termination across all registered stores and wakes all blocked
    /// `memory.atomic.wait32`/`wait64` waiters on tracked [`SharedMemory`] handles.
    pub fn terminate_all(&self) {
        self.state.trigger_termination(None);
    }

    /// Returns a snapshot of all child guest traps or errors captured so far.
    pub fn recorded_errors(&self) -> Vec<WasiThreadError> {
        self.state.recorded_errors()
    }

    /// Deterministically joins all spawned child OS threads (including any in-flight or nested
    /// child threads) and returns all captured child traps/errors.
    ///
    /// Concurrent host callers are serialized so no joiner returns early while children are still
    /// running. Invoking this method from a child handle or a spawned child thread does not block
    /// (preventing self-join and sibling AB-BA deadlocks) and returns [`Self::recorded_errors`].
    pub fn join_all_threads(&self) -> Vec<WasiThreadError> {
        if !self.is_owner {
            return self.state.recorded_errors();
        }
        self.state.join_all()
    }

    /// Convenience alias for [`Self::join_all_threads`].
    pub fn join_all(&self) -> Vec<WasiThreadError> {
        self.join_all_threads()
    }
}

impl Drop for WasiThreadsCtx {
    fn drop(&mut self) {
        if self.is_owner {
            let _ = self.state.join_all();
        }
    }
}

struct ActiveThreadGuard {
    state: Arc<WasiThreadsState>,
    tid: i32,
    os_tid: ThreadId,
}

impl ActiveThreadGuard {
    fn enter(state: Arc<WasiThreadsState>, tid: i32) -> Self {
        let os_tid = thread::current().id();
        {
            let mut sp = state.spawn.lock().unwrap_or_else(|e| e.into_inner());
            sp.child_thread_ids.insert(os_tid);
        }
        Self { state, tid, os_tid }
    }
}

impl Drop for ActiveThreadGuard {
    fn drop(&mut self) {
        let mut sp = self.state.spawn.lock().unwrap_or_else(|e| e.into_inner());
        sp.live_tids.remove(&self.tid);
        sp.child_thread_ids.remove(&self.os_tid);
        sp.active_threads = sp.active_threads.saturating_sub(1);
        self.state
            .active_threads_atomic
            .store(sp.active_threads, Ordering::Release);
        self.state.spawn_cv.notify_all();
    }
}

struct StoreInterruptGuard {
    state: Arc<WasiThreadsState>,
    store_id: u64,
}

impl Drop for StoreInterruptGuard {
    fn drop(&mut self) {
        self.state.unregister_store_interrupt(self.store_id);
    }
}

type GetThreadsCtxFn<T> = Arc<dyn Fn(&mut T) -> &mut WasiThreadsCtx + Send + Sync>;
type MakeChildDataFn<T> = Arc<dyn Fn(&WasiThreadsCtx) -> T + Send + Sync>;
type InitChildStoreFn<T> = Arc<dyn Fn(&mut Store<T>) -> HostResult<()> + Send + Sync>;

/// Cycle-free shared state captured by the `wasi::thread-spawn` host binding.
///
/// `base_linker` is snapshotted **before** `wasi::thread-spawn` is registered on the parent
/// linker, breaking any `Arc` reference cycle between `Linker` and the spawn closure. Child
/// linkers clone `base_linker` and install a [`Weak`]-backed `wasi::thread-spawn` binding so
/// nested thread spawns work without keeping `SpawnShared` alive after the parent `Linker` and
/// `Store` drop.
struct SpawnShared<T: 'static> {
    engine: Engine,
    module: Module,
    config: WasiThreadsConfig,
    shared_imports: Vec<(String, String)>,
    base_linker: Linker<T>,
    get_ctx: GetThreadsCtxFn<T>,
    make_child_data: MakeChildDataFn<T>,
    init_child_store: Option<InitChildStoreFn<T>>,
}

fn validate_thread_start_export(module: &Module) -> HostResult<()> {
    let Some(export) = module.exports().find(|e| e.name() == WASI_THREAD_START) else {
        return Err(Error::msg(format!(
            "wasi-threads module does not export function '{WASI_THREAD_START}'"
        )));
    };
    match export.ty() {
        ExternType::Func(ft) => {
            let params: Vec<ValType> = ft.params().collect();
            let results: Vec<ValType> = ft.results().collect();
            if params.as_slice() != [ValType::I32, ValType::I32] || !results.is_empty() {
                return Err(Error::msg(format!(
                    "export '{WASI_THREAD_START}' must have signature (i32, i32) -> ()"
                )));
            }
            Ok(())
        }
        _ => Err(Error::msg(format!(
            "export '{WASI_THREAD_START}' must be a function"
        ))),
    }
}

fn shared_memory_imports(module: &Module) -> Vec<(String, String)> {
    module
        .imports()
        .filter_map(|imp| match imp.ty() {
            ExternType::Memory(m) if m.is_shared() => {
                Some((imp.module().to_owned(), imp.name().to_owned()))
            }
            _ => None,
        })
        .collect()
}

fn install_weak_thread_spawn<T: 'static>(
    linker: &mut Linker<T>,
    weak_shared: Weak<SpawnShared<T>>,
) -> HostResult<()> {
    linker.func_wrap(
        WASI_THREADS_MODULE,
        WASI_THREAD_SPAWN,
        move |caller: Caller<'_, T>, start_arg: i32| -> i32 {
            let Some(shared) = weak_shared.upgrade() else {
                return -1;
            };
            spawn_child_thread(&shared, caller, start_arg)
        },
    )?;
    Ok(())
}

fn spawn_child_thread<T: 'static>(
    shared: &Arc<SpawnShared<T>>,
    mut caller: Caller<'_, T>,
    start_arg: i32,
) -> i32 {
    let caller_store_id = caller.as_context().store_id();
    let caller_interrupt = caller.as_context().interrupt_handle();
    let caller_shared_mems = caller.as_context().shared_memories();

    let (state, fallback_mem) = {
        let ctx = (shared.get_ctx)(caller.data_mut());
        (Arc::clone(&ctx.state), ctx.shared_memory())
    };

    if state.is_terminated() {
        return -1;
    }

    // Track caller's shared memories and interrupt handle so any child trap / `proc_exit`
    // interrupts the parent and wakes all blocked `memory.atomic.wait` waiters.
    state.track_shared_memories(caller_shared_mems);
    if !state.register_store_interrupt(caller_store_id, caller_interrupt) {
        return -1;
    }

    // Opportunistically reap finished child handles before enforcing concurrency cap.
    state.reap_finished_handles();

    let effective_max = state.max_threads.min(shared.config.max_threads);
    let Some(tid) = state.reserve_spawn_slot(effective_max) else {
        return -1;
    };

    // Clone the cycle-free base linker and attach a Weak-backed `wasi::thread-spawn` binding
    // so nested spawns work without creating an `Arc` cycle.
    let mut child_linker = shared.base_linker.clone();
    if install_weak_thread_spawn(&mut child_linker, Arc::downgrade(shared)).is_err() {
        state.abort_spawn_before_launch(tid);
        return -1;
    }

    // Resolve shared-memory imports cleanly: allow the single-handle fallback ONLY when the
    // module declares exactly one shared-memory import; never alias one fallback handle across
    // multiple distinct shared-memory imports.
    let missing: Vec<&(String, String)> = shared
        .shared_imports
        .iter()
        .filter(|(m, n)| !child_linker.has_definition(m, n))
        .collect();
    if !missing.is_empty() {
        if shared.shared_imports.len() != 1 {
            state.abort_spawn_before_launch(tid);
            return -1;
        }
        let shared_mem = fallback_mem.or_else(|| match caller.get_export("memory") {
            Some(Extern::SharedMemory(sm)) => Some(sm),
            _ => None,
        });
        let Some(sm) = shared_mem else {
            state.abort_spawn_before_launch(tid);
            return -1;
        };
        state.track_shared_memories([sm.clone()]);
        let (m, n) = missing[0];
        if child_linker.define_shared_memory(m, n, sm).is_err() {
            state.abort_spawn_before_launch(tid);
            return -1;
        }
    }

    let child_shared = Arc::clone(shared);
    let child_state = Arc::clone(&state);
    let (startup_tx, startup_rx) = mpsc::sync_channel::<Result<(), ()>>(1);

    let mut builder = thread::Builder::new().name(format!("wasi-thread-{tid}"));
    if let Some(stack_size) = shared.config.stack_size {
        builder = builder.stack_size(stack_size);
    }

    let spawn_res = builder.spawn(move || {
        // Retain `child_shared` on this thread's stack for the duration of child execution so
        // nested `Weak`-backed spawns succeed even if the parent drops its `Linker` early, while
        // still dropping cleanly to refcount 0 once all children finish and parent drops.
        let _keep_shared = Arc::clone(&child_shared);
        let _active_guard = ActiveThreadGuard::enter(Arc::clone(&child_state), tid);

        let setup_outcome = catch_unwind(AssertUnwindSafe(|| {
            if child_state.is_terminated() {
                return Err(Error::msg("process terminated during thread startup"));
            }
            let child_ctx = WasiThreadsCtx {
                state: Arc::clone(&child_state),
                is_owner: false,
            };
            let child_data = (child_shared.make_child_data)(&child_ctx);
            let mut child_store = Store::try_new(&child_shared.engine, child_data)?;
            if let Some(fuel) = child_shared.config.child_fuel
                && child_store.get_fuel().is_ok()
            {
                child_store.set_fuel(fuel)?;
            }
            if let Some(ref init_store) = child_shared.init_child_store {
                init_store(&mut child_store)?;
            }
            let child_store_id = child_store.store_id();
            let child_interrupt = child_store.interrupt_handle();
            if !child_state.register_store_interrupt(child_store_id, child_interrupt) {
                return Err(Error::msg("process terminated during thread startup"));
            }
            let interrupt_guard = StoreInterruptGuard {
                state: Arc::clone(&child_state),
                store_id: child_store_id,
            };
            let instance = child_linker.instantiate(&mut child_store, &child_shared.module)?;
            child_state.track_shared_memories(child_store.shared_memories());
            let start = instance
                .get_export(&mut child_store, WASI_THREAD_START)
                .and_then(Extern::into_func)
                .ok_or_else(|| {
                    Error::msg(format!(
                        "wasi-threads module does not export '{WASI_THREAD_START}'"
                    ))
                })?
                .typed::<(i32, i32), ()>(&child_store)?;
            if child_state.is_terminated() {
                return Err(Error::msg("process terminated during thread startup"));
            }
            Ok((child_store, start, interrupt_guard))
        }));

        let (mut child_store, start, _interrupt_guard) = match setup_outcome {
            Ok(Ok(ready)) => {
                let _ = startup_tx.send(Ok(()));
                ready
            }
            Ok(Err(_)) | Err(_) => {
                let _ = startup_tx.send(Err(()));
                return;
            }
        };

        let run_outcome = catch_unwind(AssertUnwindSafe(|| {
            start.call(&mut child_store, (tid, start_arg))
        }));
        match run_outcome {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                if let Some(WasiExit { code }) = WasiExit::from_error(&err) {
                    if code != 0 {
                        child_state.record_error(tid, err.to_string());
                    }
                    child_state
                        .trigger_termination(Some(WasiThreadTermination::Exit { tid, code }));
                } else if err.downcast_ref::<Trap>() == Some(&Trap::Interrupt)
                    && child_state.is_terminated()
                {
                    // Cancelled by another thread's process-wide termination; do not overwrite the
                    // primary termination reason or record a secondary interrupt error.
                } else {
                    let message = err.to_string();
                    child_state.record_error(tid, message.clone());
                    child_state.trigger_termination(Some(WasiThreadTermination::Trap(
                        WasiThreadError { tid, message },
                    )));
                }
            }
            Err(panic_payload) => {
                let message = if let Some(s) = panic_payload.downcast_ref::<&str>() {
                    format!("child thread panicked: {s}")
                } else if let Some(s) = panic_payload.downcast_ref::<String>() {
                    format!("child thread panicked: {s}")
                } else {
                    "child thread panicked".to_string()
                };
                child_state.record_error(tid, message.clone());
                child_state.trigger_termination(Some(WasiThreadTermination::Trap(
                    WasiThreadError { tid, message },
                )));
            }
        }
    });

    match spawn_res {
        Ok(handle) => match startup_rx.recv() {
            Ok(Ok(())) => {
                state.finish_spawn_success(handle);
                tid
            }
            Ok(Err(())) | Err(_) => {
                // Startup failed or panicked before `wasi_thread_start` ran: reap the failed OS
                // thread synchronously (releasing its active slot and live TID) and return `-1`.
                let _ = handle.join();
                state.finish_spawn_after_reap();
                -1
            }
        },
        Err(_) => {
            state.abort_spawn_before_launch(tid);
            -1
        }
    }
}

fn register_wasi_threads<T: 'static>(
    linker: &mut Linker<T>,
    module: &Module,
    config: WasiThreadsConfig,
    get_ctx: GetThreadsCtxFn<T>,
    make_child_data: MakeChildDataFn<T>,
    init_child_store: Option<InitChildStoreFn<T>>,
) -> HostResult<()> {
    validate_thread_start_export(module)?;

    // Snapshot `base_linker` BEFORE binding `wasi::thread-spawn` so the captured base linker
    // never holds a strong reference to the spawn closure (eliminating any `Arc` cycle).
    let base_linker = linker.clone();
    let shared = Arc::new(SpawnShared {
        engine: linker.engine().clone(),
        module: module.clone(),
        config,
        shared_imports: shared_memory_imports(module),
        base_linker,
        get_ctx,
        make_child_data,
        init_child_store,
    });

    linker.func_wrap(
        WASI_THREADS_MODULE,
        WASI_THREAD_SPAWN,
        move |caller: Caller<'_, T>, start_arg: i32| -> i32 {
            spawn_child_thread(&shared, caller, start_arg)
        },
    )?;
    Ok(())
}

/// Registers the standard `wasi::thread-spawn` (`(i32) -> i32`) host import onto `linker` for
/// `module`, using `T::default()` to initialize each spawned child thread's [`Store`] data and
/// attaching a linked child [`WasiThreadsCtx`] via `get_ctx`.
///
/// Call this **after** defining other host imports (such as `wasi_snapshot_preview1` via
/// [`crate::add_to_linker`] and any [`SharedMemory`] imports via
/// [`Linker::define_shared_memory`]) so child threads inherit the full linker bindings.
///
/// When combining `wasi:threads` with WASI Preview 1 (`WasiHostCtx`), prefer
/// [`add_wasi_threads_to_linker_with_store_factory`] or
/// [`add_wasi_threads_to_linker_with_store_init`] using [`WasiHostCtx::clone_for_thread`] (or
/// [`WasiThreadsCtx::set_wasi_ctx`] + [`WasiThreadsCtx::clone_wasi_ctx`]) so all threads share a
/// single synchronized Preview 1 file descriptor table.
pub fn add_wasi_threads_to_linker<T: Default + 'static>(
    linker: &mut Linker<T>,
    module: &Module,
    config: WasiThreadsConfig,
    get_ctx: impl Fn(&mut T) -> &mut WasiThreadsCtx + Send + Sync + 'static,
) -> HostResult<()> {
    let get_ctx: GetThreadsCtxFn<T> = Arc::new(get_ctx);
    let get_ctx_factory = Arc::clone(&get_ctx);
    register_wasi_threads(
        linker,
        module,
        config,
        get_ctx,
        Arc::new(move |child_threads| {
            let mut data = T::default();
            *get_ctx_factory(&mut data) = child_threads.child_handle();
            data
        }),
        None,
    )
}

/// Registers the standard `wasi::thread-spawn` (`(i32) -> i32`) host import onto `linker` using a
/// custom `make_child_data` factory to construct each spawned child OS thread's [`Store`] state.
///
/// Use this variant when child threads need custom per-thread host state (for example,
/// [`WasiHostCtx::clone_for_thread`] sharing the parent's Preview 1 FD table and preopened
/// directories) or when `T` does not implement [`Default`].
pub fn add_wasi_threads_to_linker_with_store_factory<T: 'static>(
    linker: &mut Linker<T>,
    module: &Module,
    config: WasiThreadsConfig,
    get_ctx: impl Fn(&mut T) -> &mut WasiThreadsCtx + Send + Sync + 'static,
    make_child_data: impl Fn(&WasiThreadsCtx) -> T + Send + Sync + 'static,
) -> HostResult<()> {
    register_wasi_threads(
        linker,
        module,
        config,
        Arc::new(get_ctx),
        Arc::new(make_child_data),
        None,
    )
}

/// Registers the standard `wasi::thread-spawn` (`(i32) -> i32`) host import onto `linker` with
/// both a custom `make_child_data` factory and a child [`Store`] initializer hook invoked prior to
/// module instantiation.
///
/// `init_child_store` runs on the spawned child thread immediately after `Store::try_new` and
/// optional [`WasiThreadsConfig::child_fuel`] seeding, allowing embedders to configure per-child
/// fuel budgets, epoch deadlines, or `StoreLimits` before instantiation and `wasi_thread_start`.
pub fn add_wasi_threads_to_linker_with_store_init<T: 'static>(
    linker: &mut Linker<T>,
    module: &Module,
    config: WasiThreadsConfig,
    get_ctx: impl Fn(&mut T) -> &mut WasiThreadsCtx + Send + Sync + 'static,
    make_child_data: impl Fn(&WasiThreadsCtx) -> T + Send + Sync + 'static,
    init_child_store: impl Fn(&mut Store<T>) -> HostResult<()> + Send + Sync + 'static,
) -> HostResult<()> {
    register_wasi_threads(
        linker,
        module,
        config,
        Arc::new(get_ctx),
        Arc::new(make_child_data),
        Some(Arc::new(init_child_store)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tid_allocator_wraps_skips_live_ids_and_detects_exhaustion() {
        let mut st = SpawnState::new();
        // Verify wrap at MAX_VALID_TID_INCLUSIVE and skipping live TID 1.
        st.live_tids.insert(1);
        st.next_tid = MAX_VALID_TID_INCLUSIVE;
        assert_eq!(st.allocate_tid(), Some(MAX_VALID_TID_INCLUSIVE));
        // Wrapped to 1, but 1 is live -> must skip to 2!
        assert_eq!(st.allocate_tid(), Some(2));
        assert!(st.live_tids.contains(&MAX_VALID_TID_INCLUSIVE));
        assert!(st.live_tids.contains(&2));
        assert_eq!(st.next_tid, 3);

        // Verify exhaustion returns None cleanly on a bounded range.
        let mut small = SpawnState::new();
        assert_eq!(small.allocate_tid_with_max(3), Some(1));
        assert_eq!(small.allocate_tid_with_max(3), Some(2));
        assert_eq!(small.allocate_tid_with_max(3), Some(3));
        assert_eq!(small.allocate_tid_with_max(3), None);
        // Freeing TID 2 makes it reusable after wrap.
        small.live_tids.remove(&2);
        assert_eq!(small.allocate_tid_with_max(3), Some(2));
        assert_eq!(small.allocate_tid_with_max(3), None);
    }
}
