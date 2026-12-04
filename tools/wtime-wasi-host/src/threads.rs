//! Multi-threaded `wasi:threads` (`wasi::thread-spawn`) host runtime for [`wtime_aot_host`].
//!
//! Implements the WebAssembly `wasi-threads` ABI:
//! - Guest import: `("wasi", "thread-spawn")` with core signature `(i32) -> i32`
//!   (`start_arg -> tid`, returning positive `tid >= 1` on success or `-1` on failure).
//! - Guest thread entry export: `"wasi_thread_start"` with core signature `(i32, i32) -> ()`
//!   (`(tid, start_arg)`).
//!
//! Each spawned guest thread runs on a dedicated OS thread with its own [`wtime_aot_host::Store`]
//! created on the same [`wtime_aot_host::Engine`], instantiates the module sharing the parent's
//! [`wtime_aot_host::SharedMemory`], enforces [`WasiThreadsConfig::max_threads`], isolates child
//! guest traps and panics without crashing the host process, and joins deterministically via
//! [`WasiThreadsCtx::join_all_threads`] (and automatically on owner [`Drop`]).

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use wtime_aot_host::{
    Caller, Error, Extern, ExternType, Linker, Module, Result as HostResult, SharedMemory, Store,
    ValType,
};

use crate::WasiExit;

/// Standard `wasi-threads` import module name (`"wasi"`).
pub const WASI_THREADS_MODULE: &str = "wasi";

/// Standard `wasi-threads` spawn import function name (`"thread-spawn"`).
pub const WASI_THREAD_SPAWN: &str = "thread-spawn";

/// Standard `wasi-threads` child thread entry export name (`"wasi_thread_start"`).
pub const WASI_THREAD_START: &str = "wasi_thread_start";

/// Default maximum number of concurrently active child guest threads.
pub const DEFAULT_MAX_WASI_THREADS: usize = 16;

/// Upper exclusive bound on valid positive `wasi-threads` thread IDs (`1..=0x1fff_ffff`).
const MAX_VALID_TID: i32 = 0x2000_0000;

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
}

impl Default for WasiThreadsConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl WasiThreadsConfig {
    /// Creates a new configuration with `max_threads = 16` and the default OS thread stack size.
    pub fn new() -> Self {
        Self {
            max_threads: DEFAULT_MAX_WASI_THREADS,
            stack_size: None,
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
}

/// Captured trap or host failure from a spawned `wasi:threads` child guest thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WasiThreadError {
    /// Thread ID (`>= 1`) assigned to the child guest thread.
    pub tid: i32,
    /// Human-readable description of the guest trap or host error.
    pub message: String,
}

struct WasiThreadsState {
    max_threads: usize,
    active_threads: AtomicUsize,
    spawned_total: AtomicUsize,
    next_tid: AtomicI32,
    shared_memory: Mutex<Option<SharedMemory>>,
    handles: Mutex<Vec<JoinHandle<()>>>,
    errors: Mutex<Vec<WasiThreadError>>,
}

impl WasiThreadsState {
    fn new(max_threads: usize) -> Self {
        Self {
            max_threads,
            active_threads: AtomicUsize::new(0),
            spawned_total: AtomicUsize::new(0),
            next_tid: AtomicI32::new(1),
            shared_memory: Mutex::new(None),
            handles: Mutex::new(Vec::new()),
            errors: Mutex::new(Vec::new()),
        }
    }

    fn record_error(&self, tid: i32, message: String) {
        let mut errors = self.errors.lock().unwrap_or_else(|e| e.into_inner());
        errors.push(WasiThreadError { tid, message });
    }

    fn reap_finished_handles(&self) {
        let finished: Vec<JoinHandle<()>> = {
            let mut handles = self.handles.lock().unwrap_or_else(|e| e.into_inner());
            let mut done = Vec::new();
            let mut i = 0;
            while i < handles.len() {
                if handles[i].is_finished() {
                    done.push(handles.swap_remove(i));
                } else {
                    i += 1;
                }
            }
            done
        };
        let cur_id = thread::current().id();
        for handle in finished {
            if handle.thread().id() != cur_id {
                let _ = handle.join();
            }
        }
    }

    fn join_all(&self) -> Vec<WasiThreadError> {
        let cur_id = thread::current().id();
        loop {
            let batch: Vec<JoinHandle<()>> = {
                let mut handles = self.handles.lock().unwrap_or_else(|e| e.into_inner());
                let mut take = Vec::new();
                let mut i = 0;
                while i < handles.len() {
                    if handles[i].thread().id() != cur_id {
                        take.push(handles.swap_remove(i));
                    } else {
                        i += 1;
                    }
                }
                take
            };
            if batch.is_empty() {
                break;
            }
            for handle in batch {
                let _ = handle.join();
            }
        }
        self.errors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Host state tracking spawned `wasi:threads` child OS threads, concurrency limits, and captured
/// child traps.
///
/// The owning [`WasiThreadsCtx`] automatically joins all spawned child threads when dropped so no
/// background guest thread can outlive the parent context. Child thread stores created via
/// [`WasiThreadsCtx::child_handle`] share the same active-thread budget and join registry without
/// triggering a self-join when a child exits.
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

    /// Creates a non-owning child handle sharing the same thread budget, TID allocator, join
    /// registry, and trap log as `self`.
    ///
    /// Dropping a child handle does not join sibling threads (preventing self-join deadlocks when
    /// a child [`Store`] exits).
    pub fn child_handle(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
            is_owner: false,
        }
    }

    /// Attaches a fallback [`SharedMemory`] to supply to child instances when the linker did not
    /// already define the module's shared memory import.
    pub fn set_shared_memory(&self, memory: SharedMemory) {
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

    /// Returns the configured maximum number of concurrent child threads.
    pub fn max_threads(&self) -> usize {
        self.state.max_threads
    }

    /// Returns the number of currently active (running) child guest threads.
    pub fn active_threads(&self) -> usize {
        self.state.active_threads.load(Ordering::Acquire)
    }

    /// Returns the cumulative number of child threads successfully spawned by this context.
    pub fn spawned_count(&self) -> usize {
        self.state.spawned_total.load(Ordering::Acquire)
    }

    /// Returns a snapshot of all child guest traps or errors captured so far.
    pub fn recorded_errors(&self) -> Vec<WasiThreadError> {
        self.state
            .errors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Deterministically joins all spawned child OS threads (including any nested child threads
    /// spawned while joining) and returns all captured child traps/errors.
    pub fn join_all_threads(&self) -> Vec<WasiThreadError> {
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
}

impl Drop for ActiveThreadGuard {
    fn drop(&mut self) {
        self.state.active_threads.fetch_sub(1, Ordering::AcqRel);
    }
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

/// Registers the standard `wasi::thread-spawn` (`(i32) -> i32`) host import onto `linker` for
/// `module`, using `T::default()` to initialize each spawned child thread's [`Store`] data and
/// attaching a linked child [`WasiThreadsCtx`] via `get_ctx`.
///
/// Call this **after** defining other host imports (such as `wasi_snapshot_preview1` via
/// [`crate::add_to_linker`] and any [`SharedMemory`] import via
/// [`Linker::define_shared_memory`]) so child threads inherit the full linker bindings. If the
/// shared memory import was not yet defined on `linker`, the host also falls back to
/// [`WasiThreadsCtx::shared_memory`] or the calling instance's exported `"memory"`.
pub fn add_wasi_threads_to_linker<T: Default + 'static>(
    linker: &mut Linker<T>,
    module: &Module,
    config: WasiThreadsConfig,
    get_ctx: impl Fn(&mut T) -> &mut WasiThreadsCtx + Send + Sync + 'static,
) -> HostResult<()> {
    let get_ctx = Arc::new(get_ctx);
    let get_ctx_factory = Arc::clone(&get_ctx);
    add_wasi_threads_to_linker_with_store_factory(
        linker,
        module,
        config,
        move |data| get_ctx(data),
        move |child_threads| {
            let mut data = T::default();
            *get_ctx_factory(&mut data) = child_threads.child_handle();
            data
        },
    )
}

/// Registers the standard `wasi::thread-spawn` (`(i32) -> i32`) host import onto `linker` using a
/// custom `make_child_data` factory to construct each spawned child OS thread's [`Store`] state.
///
/// Use this variant when child threads need custom per-thread host state (for example, cloned
/// [`crate::WasiHostCtx`] handles with shared [`crate::MemoryPipe`]s or preopened directories) or
/// when `T` does not implement [`Default`].
pub fn add_wasi_threads_to_linker_with_store_factory<T: 'static>(
    linker: &mut Linker<T>,
    module: &Module,
    config: WasiThreadsConfig,
    get_ctx: impl Fn(&mut T) -> &mut WasiThreadsCtx + Send + Sync + 'static,
    make_child_data: impl Fn(&WasiThreadsCtx) -> T + Send + Sync + 'static,
) -> HostResult<()> {
    validate_thread_start_export(module)?;

    let engine = linker.engine().clone();
    let module_cloned = module.clone();
    let shared_imports = Arc::new(shared_memory_imports(module));
    let get_ctx: Arc<dyn Fn(&mut T) -> &mut WasiThreadsCtx + Send + Sync> = Arc::new(get_ctx);
    let make_child_data: Arc<dyn Fn(&WasiThreadsCtx) -> T + Send + Sync> =
        Arc::new(make_child_data);

    // Slot filled immediately after `func_wrap` below so every child thread's cloned linker ALSO
    // contains `wasi::thread-spawn` (supporting nested thread spawns!).
    let captured_linker: Arc<Mutex<Option<Linker<T>>>> = Arc::new(Mutex::new(None));
    let captured_for_cb = Arc::clone(&captured_linker);

    linker.func_wrap(
        WASI_THREADS_MODULE,
        WASI_THREAD_SPAWN,
        move |mut caller: Caller<'_, T>, start_arg: i32| -> i32 {
            let (state, fallback_mem) = {
                let ctx = get_ctx(caller.data_mut());
                (Arc::clone(&ctx.state), ctx.shared_memory())
            };

            // Opportunistically reap finished child handles before enforcing concurrency cap.
            state.reap_finished_handles();

            let effective_max = state.max_threads.min(config.max_threads);
            let mut cur = state.active_threads.load(Ordering::Acquire);
            loop {
                if cur >= effective_max {
                    return -1;
                }
                match state.active_threads.compare_exchange_weak(
                    cur,
                    cur + 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(actual) => cur = actual,
                }
            }

            let raw_tid = state.next_tid.fetch_add(1, Ordering::Relaxed);
            if !(1..MAX_VALID_TID).contains(&raw_tid) {
                state.active_threads.fetch_sub(1, Ordering::AcqRel);
                return -1;
            }
            let tid = raw_tid;

            let Some(mut child_linker) = captured_for_cb
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            else {
                state.active_threads.fetch_sub(1, Ordering::AcqRel);
                return -1;
            };

            // Ensure every shared-memory import of `module` is bound on `child_linker`, falling
            // back to `WasiThreadsCtx::shared_memory` or the parent instance's `"memory"` export.
            if shared_imports
                .iter()
                .any(|(m, n)| !child_linker.has_definition(m, n))
            {
                let shared_mem = fallback_mem.or_else(|| match caller.get_export("memory") {
                    Some(Extern::SharedMemory(sm)) => Some(sm),
                    _ => None,
                });
                let Some(sm) = shared_mem else {
                    state.active_threads.fetch_sub(1, Ordering::AcqRel);
                    return -1;
                };
                for (m, n) in shared_imports.iter() {
                    if !child_linker.has_definition(m, n)
                        && child_linker.define_shared_memory(m, n, sm.clone()).is_err()
                    {
                        state.active_threads.fetch_sub(1, Ordering::AcqRel);
                        return -1;
                    }
                }
            }

            let child_engine = engine.clone();
            let child_module = module_cloned.clone();
            let child_factory = Arc::clone(&make_child_data);
            let child_state = Arc::clone(&state);

            let mut builder = thread::Builder::new().name(format!("wasi-thread-{tid}"));
            if let Some(stack_size) = config.stack_size {
                builder = builder.stack_size(stack_size);
            }

            let spawn_res = builder.spawn(move || {
                let _active_guard = ActiveThreadGuard {
                    state: Arc::clone(&child_state),
                };
                let outcome = catch_unwind(AssertUnwindSafe(|| -> HostResult<()> {
                    let child_ctx = WasiThreadsCtx {
                        state: Arc::clone(&child_state),
                        is_owner: false,
                    };
                    let child_data = (child_factory)(&child_ctx);
                    let mut child_store = Store::new(&child_engine, child_data);
                    let instance = child_linker.instantiate(&mut child_store, &child_module)?;
                    let start = instance
                        .get_export(&mut child_store, WASI_THREAD_START)
                        .and_then(Extern::into_func)
                        .ok_or_else(|| {
                            Error::msg(format!(
                                "wasi-threads module does not export '{WASI_THREAD_START}'"
                            ))
                        })?
                        .typed::<(i32, i32), ()>(&child_store)?;
                    start.call(&mut child_store, (tid, start_arg))
                }));
                match outcome {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        if !matches!(WasiExit::from_error(&err), Some(WasiExit { code: 0 })) {
                            child_state.record_error(tid, err.to_string());
                        }
                    }
                    Err(panic_payload) => {
                        let msg = if let Some(s) = panic_payload.downcast_ref::<&str>() {
                            format!("child thread panicked: {s}")
                        } else if let Some(s) = panic_payload.downcast_ref::<String>() {
                            format!("child thread panicked: {s}")
                        } else {
                            "child thread panicked".to_string()
                        };
                        child_state.record_error(tid, msg);
                    }
                }
            });

            match spawn_res {
                Ok(handle) => {
                    state.spawned_total.fetch_add(1, Ordering::Relaxed);
                    state
                        .handles
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(handle);
                    tid
                }
                Err(_) => {
                    state.active_threads.fetch_sub(1, Ordering::AcqRel);
                    -1
                }
            }
        },
    )?;

    *captured_linker.lock().unwrap_or_else(|e| e.into_inner()) = Some(linker.clone());
    Ok(())
}
