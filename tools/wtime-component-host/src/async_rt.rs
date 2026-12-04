//! Cooperative single-threaded async component runtime, managed guest-fiber execution
//! ([`ComponentCallAsync`]), and async `canon lower` host function bridging.
//!
//! Built directly on [`wtime_aot_host::TypedFunc::call_async`] and
//! [`wtime_aot_host::Linker::func_wrap_async`] with `#![forbid(unsafe_code)]` and zero external
//! dependencies. Multiple [`crate::NativeComponentInstance`] futures can run concurrently on a
//! single OS thread via [`AsyncComponentRuntime`]: whenever a guest invokes an async WASI Preview 2
//! operation (`wasi:io/poll`, blocking stream reads/writes, sockets, or outbound HTTP) or hits
//! `Store::fuel_async_yield_interval`, its managed guest fiber suspends immediately (`Poll::Pending`)
//! and yields the thread to other runnable components.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use wtime_aot_host::{
    AsContext, AsContextMut, Caller, Engine, Extern, Func, Linker as CoreLinker, Result, Store,
    StoreContext, StoreContextMut, TypedFunc, Val, ValType as AotValType, WasmParams, WasmResults,
};
use wtime_component::{
    ActiveCallScope, ComponentError, ComponentFuncType, ComponentResult, ComponentVal,
    ResourceTable,
};
use wtime_types::ValType as CoreValType;

use crate::canon::{
    MayLeaveGuard, NativeCanonOptions, OwnTransferJournal, PreallocGuestGuard, check_aligned_range,
    collect_lifted_arg_allocs, core_func_type_for_lower, ensure_may_leave, expect_f32, expect_f64,
    expect_i32, expect_i64, lift_lifted_results, lift_lowered_args_journaled,
    lower_lowered_result_with_native_resources, prepare_lifted_args, require_memory,
};
use crate::resource::{NativeResources, component_err, trap_uncaught_wasm_exception};

// -----------------------------------------------------------------------------
// `ComponentCallAsync<'a, R>`: Thread-Bound (`!Send`) Guest Fiber Future
// -----------------------------------------------------------------------------

/// Future returned by [`crate::NativeComponentFunc::call_async`],
/// [`crate::NativeComponentInstance::call_async`], and [`crate::TypedComponentFunc::call_async`].
///
/// Executes the target native AOT component function on a managed, guard-page-protected guest
/// fiber (`wtime_aot_host::TypedFunc::call_async`), cooperatively yielding `Poll::Pending` when
/// calling async host imports (such as async `wasi:io/poll`, `wasi:http`, or `wasi:sockets`) or
/// when `Store::fuel_async_yield_interval` expires.
///
/// Intentionally `!Send` (thread-bound to the polling OS thread) matching
/// [`wtime_aot_host::CallAsync`].
pub struct ComponentCallAsync<'a, R> {
    fut: Pin<Box<dyn Future<Output = Result<R>> + 'a>>,
    _not_send: PhantomData<*const ()>,
}

impl<R> Unpin for ComponentCallAsync<'_, R> {}

impl<'a, R> ComponentCallAsync<'a, R> {
    /// Wraps an inner future into a thread-bound [`ComponentCallAsync`].
    pub(crate) fn new(fut: impl Future<Output = Result<R>> + 'a) -> Self {
        Self {
            fut: Box::pin(fut),
            _not_send: PhantomData,
        }
    }
}

impl<R> Future for ComponentCallAsync<'_, R> {
    type Output = Result<R>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.fut.as_mut().poll(cx)
    }
}

// -----------------------------------------------------------------------------
// Cooperative Single-Threaded Reactor & `AsyncComponentRuntime`
// -----------------------------------------------------------------------------

struct ReactorState {
    ready: VecDeque<usize>,
    queued: Vec<bool>,
    deadlines: Vec<Option<Instant>>,
}

struct ReactorHub {
    state: Mutex<ReactorState>,
    cvar: Condvar,
}

impl ReactorHub {
    fn new(num_tasks: usize) -> Arc<Self> {
        let mut ready = VecDeque::with_capacity(num_tasks);
        for i in 0..num_tasks {
            ready.push_back(i);
        }
        Arc::new(Self {
            state: Mutex::new(ReactorState {
                ready,
                queued: vec![true; num_tasks],
                deadlines: vec![None; num_tasks],
            }),
            cvar: Condvar::new(),
        })
    }

    fn mark_ready(&self, task_id: usize) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.queued.get_mut(task_id)
            && !*slot
        {
            *slot = true;
            guard.ready.push_back(task_id);
        }
        self.cvar.notify_one();
    }

    fn register_deadline(&self, task_id: usize, deadline: Instant) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.deadlines.get_mut(task_id) {
            *slot = Some(match *slot {
                Some(prev) => prev.min(deadline),
                None => deadline,
            });
        }
    }
}

struct TaskWaker {
    task_id: usize,
    hub: Arc<ReactorHub>,
}

impl Wake for TaskWaker {
    fn wake(self: Arc<Self>) {
        self.hub.mark_ready(self.task_id);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.hub.mark_ready(self.task_id);
    }
}

thread_local! {
    static ACTIVE_REACTOR: RefCell<Option<(Arc<ReactorHub>, usize)>> = const { RefCell::new(None) };
}

struct ReactorScopeGuard {
    prev: Option<(Arc<ReactorHub>, usize)>,
}

impl ReactorScopeGuard {
    fn enter(hub: Arc<ReactorHub>, task_id: usize) -> Self {
        let prev = ACTIVE_REACTOR.with(|cell| cell.borrow_mut().replace((hub, task_id)));
        Self { prev }
    }
}

impl Drop for ReactorScopeGuard {
    fn drop(&mut self) {
        let prev = self.prev.take();
        ACTIVE_REACTOR.with(|cell| {
            *cell.borrow_mut() = prev;
        });
    }
}

/// Registers an interest deadline on the currently active single-threaded
/// [`AsyncComponentRuntime`] reactor, if one is driving this thread.
///
/// Returns `true` when registered with [`AsyncComponentRuntime`] (no extra timer thread needed),
/// or `false` when polled by an external async executor.
pub(crate) fn register_reactor_deadline(deadline: Instant) -> bool {
    ACTIVE_REACTOR.with(|cell| {
        if let Some((hub, task_id)) = cell.borrow().as_ref() {
            hub.register_deadline(*task_id, deadline);
            true
        } else {
            false
        }
    })
}

/// Schedules a wakeup for `cx` at `deadline` (using [`AsyncComponentRuntime`]'s timer reactor
/// when active, or falling back to a brief non-blocking re-poll wake on external executors).
pub(crate) fn schedule_poll_deadline(cx: &Context<'_>, deadline: Instant) {
    if !register_reactor_deadline(deadline) {
        let now = Instant::now();
        if deadline <= now {
            cx.waker().wake_by_ref();
        } else {
            let waker = cx.waker().clone();
            let wait = deadline.saturating_duration_since(now);
            std::thread::spawn(move || {
                std::thread::sleep(wait);
                waker.wake();
            });
        }
    }
}

/// Zero-dependency cooperative single-threaded async executor for native AOT WebAssembly
/// components.
///
/// Polls one or more `!Send` [`ComponentCallAsync`] futures concurrently on the calling OS thread,
/// multiplexing timers, nonblocking socket readiness, outbound HTTP responses, and fuel-yield
/// slices without blocking runnable components behind waiting ones.
#[derive(Clone, Debug, Default)]
pub struct AsyncComponentRuntime {
    fallback_park_slice: Duration,
}

impl AsyncComponentRuntime {
    /// Creates a new cooperative single-threaded [`AsyncComponentRuntime`].
    pub fn new() -> Self {
        Self {
            fallback_park_slice: Duration::from_millis(25),
        }
    }

    /// Drives a single future to completion on the current OS thread.
    pub fn block_on<F: Future>(&self, fut: F) -> F::Output {
        let mut results = self.run_concurrent(vec![
            Box::pin(fut) as Pin<Box<dyn Future<Output = F::Output>>>
        ]);
        results
            .pop()
            .expect("single future must produce exactly one result")
    }

    /// Runs a collection of boxed futures concurrently on the current OS thread until all complete,
    /// returning their outputs in the original submission order.
    pub fn run_concurrent<'a, R>(
        &self,
        futures: Vec<Pin<Box<dyn Future<Output = R> + 'a>>>,
    ) -> Vec<R> {
        let n = futures.len();
        if n == 0 {
            return Vec::new();
        }
        let hub = ReactorHub::new(n);
        let mut slots: Vec<Option<Pin<Box<dyn Future<Output = R> + 'a>>>> =
            futures.into_iter().map(Some).collect();
        let mut results: Vec<Option<R>> = (0..n).map(|_| None).collect();
        let wakers: Vec<Waker> = (0..n)
            .map(|task_id| {
                Waker::from(Arc::new(TaskWaker {
                    task_id,
                    hub: Arc::clone(&hub),
                }))
            })
            .collect();

        let mut remaining = n;
        let mut batch = Vec::with_capacity(n);

        while remaining > 0 {
            batch.clear();
            {
                let mut guard = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                for (id, slot) in slots.iter().enumerate() {
                    if let Some(t) = guard.deadlines[id]
                        && t <= now
                    {
                        guard.deadlines[id] = None;
                        if !guard.queued[id] && slot.is_some() {
                            guard.queued[id] = true;
                            guard.ready.push_back(id);
                        }
                    }
                }
                while let Some(id) = guard.ready.pop_front() {
                    guard.queued[id] = false;
                    guard.deadlines[id] = None;
                    batch.push(id);
                }
            }

            if batch.is_empty() {
                let guard = hub.state.lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                let mut earliest: Option<Instant> = None;
                for (id, dl) in guard.deadlines.iter().enumerate() {
                    if slots[id].is_some()
                        && let Some(t) = *dl
                    {
                        earliest = Some(match earliest {
                            Some(prev) => prev.min(t),
                            None => t,
                        });
                    }
                }
                if !guard.ready.is_empty() {
                    continue;
                }
                let wait = match earliest {
                    Some(t) if t <= now => continue,
                    Some(t) => t.saturating_duration_since(now),
                    None => self.fallback_park_slice,
                };
                let _ = hub.cvar.wait_timeout(guard, wait);
                continue;
            }

            for task_id in batch.iter().copied() {
                let Some(mut fut) = slots[task_id].take() else {
                    continue;
                };
                let mut cx = Context::from_waker(&wakers[task_id]);
                let _guard = ReactorScopeGuard::enter(Arc::clone(&hub), task_id);
                match fut.as_mut().poll(&mut cx) {
                    Poll::Ready(out) => {
                        results[task_id] = Some(out);
                        remaining -= 1;
                    }
                    Poll::Pending => {
                        slots[task_id] = Some(fut);
                    }
                }
            }
        }

        results
            .into_iter()
            .map(|r| r.expect("all concurrent futures completed"))
            .collect()
    }
}

/// Convenience function driving a single future on a default [`AsyncComponentRuntime`].
pub fn block_on<F: Future>(fut: F) -> F::Output {
    AsyncComponentRuntime::new().block_on(fut)
}

/// Convenience function running multiple boxed futures concurrently on a single OS thread.
pub fn run_concurrent<'a, R>(futures: Vec<Pin<Box<dyn Future<Output = R> + 'a>>>) -> Vec<R> {
    AsyncComponentRuntime::new().run_concurrent(futures)
}

// -----------------------------------------------------------------------------
// Async Host Callback Context & Lowering (`Linker::func_wrap_async`)
// -----------------------------------------------------------------------------

enum AsyncHostStore<'a, T> {
    Caller(Caller<'a, T>),
    Store(StoreContextMut<'a, T>),
}

/// Context passed to an asynchronous host component function registered via
/// [`crate::NativeComponentLinker::func_async`] or [`crate::NativeHostInstance::func_async`].
///
/// Owns store access (either a [`Caller<'a, T>`] when invoked from a guest fiber or a
/// [`StoreContextMut<'a, T>`] when invoked directly as a re-exported host function) and the shared
/// [`ResourceTable`] handle so the callback can hold them across `.await` suspension points.
pub struct NativeAsyncHostCallContext<'a, T> {
    store: AsyncHostStore<'a, T>,
    resources: Arc<Mutex<ResourceTable>>,
}

impl<'a, T> NativeAsyncHostCallContext<'a, T> {
    /// Creates a new [`NativeAsyncHostCallContext`] from an active [`Caller`] and shared
    /// [`ResourceTable`].
    pub fn new(caller: Caller<'a, T>, resources: Arc<Mutex<ResourceTable>>) -> Self {
        Self {
            store: AsyncHostStore::Caller(caller),
            resources,
        }
    }

    /// Creates a new [`NativeAsyncHostCallContext`] directly from a [`StoreContextMut`] (used when
    /// calling a re-exported async host function via `call_async`).
    pub(crate) fn from_store(
        store: StoreContextMut<'a, T>,
        resources: Arc<Mutex<ResourceTable>>,
    ) -> Self {
        Self {
            store: AsyncHostStore::Store(store),
            resources,
        }
    }

    /// Returns shared access to the store's user data `T`.
    pub fn data(&self) -> &T {
        match &self.store {
            AsyncHostStore::Caller(c) => c.data(),
            AsyncHostStore::Store(s) => s.data(),
        }
    }

    /// Returns mutable access to the store's user data `T`.
    pub fn data_mut(&mut self) -> &mut T {
        match &mut self.store {
            AsyncHostStore::Caller(c) => c.data_mut(),
            AsyncHostStore::Store(s) => s.data_mut(),
        }
    }

    /// Returns shared access to the active [`wtime_aot_host::Store`].
    pub fn store(&self) -> StoreContext<'_, T> {
        match &self.store {
            AsyncHostStore::Caller(c) => c.as_context(),
            AsyncHostStore::Store(s) => s.as_context(),
        }
    }

    /// Returns mutable access to the active [`wtime_aot_host::Store`].
    pub fn store_mut(&mut self) -> StoreContextMut<'_, T> {
        match &mut self.store {
            AsyncHostStore::Caller(c) => c.as_context_mut(),
            AsyncHostStore::Store(s) => s.as_context_mut(),
        }
    }

    /// Returns the shared handle to the component's [`ResourceTable`].
    pub fn resources(&self) -> &Arc<Mutex<ResourceTable>> {
        &self.resources
    }

    /// Splits this context into disjoint mutable store access and shared [`ResourceTable`] access.
    pub fn split(&mut self) -> (StoreContextMut<'_, T>, &Arc<Mutex<ResourceTable>>) {
        let store = match &mut self.store {
            AsyncHostStore::Caller(c) => c.as_context_mut(),
            AsyncHostStore::Store(s) => s.as_context_mut(),
        };
        (store, &self.resources)
    }

    /// Runs `f` with an exclusive lock on the component's [`ResourceTable`].
    pub fn with_resources<R>(
        &self,
        f: impl FnOnce(&mut ResourceTable) -> ComponentResult<R>,
    ) -> Result<R> {
        let mut guard = self
            .resources
            .lock()
            .map_err(|_| component_err(ComponentError::resource("resource table lock poisoned")))?;
        f(&mut guard).map_err(component_err)
    }

    pub(crate) fn into_caller(self) -> Result<Caller<'a, T>> {
        match self.store {
            AsyncHostStore::Caller(c) => Ok(c),
            AsyncHostStore::Store(_) => Err(component_err(ComponentError::canon(
                "async host context did not originate from a guest caller",
            ))),
        }
    }
}

/// Type-erased async host callback for a native Component Model function executed inside a
/// managed guest fiber.
pub type NativeAsyncHostCallback<T> = Arc<
    dyn for<'a> Fn(
            NativeAsyncHostCallContext<'a, T>,
            Vec<ComponentVal>,
        ) -> Pin<
            Box<
                dyn Future<
                        Output = Result<(NativeAsyncHostCallContext<'a, T>, Option<ComponentVal>)>,
                    > + Send
                    + 'a,
            >,
        > + Send
        + Sync,
>;

/// Internal closure capturing `T: Send + 'static` so [`crate::NativeComponentLinker::instantiate`]
/// keeps its existing `T: 'static` bound while lowering async host imports via
/// [`wtime_aot_host::Linker::func_wrap_async`].
pub(crate) type AsyncCoreLowerer<T> = Arc<
    dyn Fn(
            &Engine,
            &mut StoreContextMut<'_, T>,
            ComponentFuncType,
            NativeCanonOptions,
            NativeResources<T>,
        ) -> Result<Func>
        + Send
        + Sync,
>;

/// Builds an [`AsyncCoreLowerer`] bridging a [`NativeAsyncHostCallback`] to
/// [`wtime_aot_host::Linker::func_wrap_async`] for the exact lowered core WebAssembly signature.
pub(crate) fn make_async_core_lowerer<T: Send + 'static>(
    callback: NativeAsyncHostCallback<T>,
) -> AsyncCoreLowerer<T> {
    Arc::new(move |engine, store, func_ty, runtime_opts, resources| {
        lower_async_callback_to_core_func(
            engine,
            store,
            func_ty,
            runtime_opts,
            resources,
            Arc::clone(&callback),
        )
    })
}

/// RAII guard protecting call-scoped borrows and transferred `own<R>` handles across `.await`
/// points so cancelling/dropping a pending async future never strands a resource table entry.
struct AsyncTransferRollbackGuard<T> {
    resources: NativeResources<T>,
    borrow_guard: Option<ActiveCallScope>,
    transfers: OwnTransferJournal,
    armed: bool,
}

impl<T> AsyncTransferRollbackGuard<T> {
    fn new(
        resources: NativeResources<T>,
        borrow_guard: ActiveCallScope,
        transfers: OwnTransferJournal,
    ) -> Self {
        Self {
            resources,
            borrow_guard: Some(borrow_guard),
            transfers,
            armed: true,
        }
    }

    fn release_borrows(&mut self) {
        if let Some(bg) = self.borrow_guard.take() {
            bg.release();
        }
    }

    fn rollback_and_disarm(&mut self) {
        self.release_borrows();
        if self.armed {
            self.armed = false;
            self.transfers.rollback(self.resources.table());
        }
    }

    fn disarm_transfers(&mut self) {
        self.armed = false;
    }
}

impl<T> Drop for AsyncTransferRollbackGuard<T> {
    fn drop(&mut self) {
        self.release_borrows();
        if self.armed {
            self.armed = false;
            self.transfers.dispose_pending(self.resources.table());
        }
    }
}

async fn run_async_lowered_call<'a, T: Send + 'static>(
    caller: Caller<'a, T>,
    core_args: Vec<Val>,
    func_ty: ComponentFuncType,
    runtime_opts: NativeCanonOptions,
    res_handle: NativeResources<T>,
    callback: NativeAsyncHostCallback<T>,
) -> Result<Vec<Val>> {
    ensure_may_leave(runtime_opts.may_leave.as_ref())?;
    let mut borrow_guard = ActiveCallScope::new(Arc::clone(res_handle.table()));
    let (lifted_args, retptr, lift_transfers) = lift_lowered_args_journaled(
        &caller,
        &func_ty,
        &runtime_opts,
        res_handle.table(),
        borrow_guard.scope_mut(),
        &core_args,
    )?;
    let mut guard =
        AsyncTransferRollbackGuard::new(res_handle.clone(), borrow_guard, lift_transfers);
    let async_ctx = NativeAsyncHostCallContext::new(caller, Arc::clone(res_handle.table()));
    let (returned_ctx, result) = match callback(async_ctx, lifted_args).await {
        Ok(pair) => pair,
        Err(err) => {
            guard.rollback_and_disarm();
            return Err(err);
        }
    };
    guard.disarm_transfers();
    guard.release_borrows();
    let mut caller = returned_ctx.into_caller()?;
    lower_lowered_result_with_native_resources(
        &mut caller,
        &func_ty,
        &runtime_opts,
        &res_handle,
        retptr,
        result,
    )
}

#[allow(clippy::too_many_arguments)]
fn wrap_async_sig<T, P, R>(
    engine: &Engine,
    store: &mut StoreContextMut<'_, T>,
    func_ty: ComponentFuncType,
    runtime_opts: NativeCanonOptions,
    resources: NativeResources<T>,
    callback: NativeAsyncHostCallback<T>,
    encode_args: fn(P) -> Vec<Val>,
    decode_ret: fn(&[Val]) -> Result<R>,
) -> Result<Func>
where
    T: Send + 'static,
    P: WasmParams + Send + 'static,
    R: WasmResults + Send + 'static,
{
    let mut core_linker: CoreLinker<T> = CoreLinker::new(engine);
    core_linker.func_wrap_async("_", "_", move |caller, params: P| {
        let core_args = encode_args(params);
        let ft = func_ty.clone();
        let opts = runtime_opts.clone();
        let res = resources.clone();
        let cb = Arc::clone(&callback);
        Box::new(async move {
            let lowered = run_async_lowered_call(caller, core_args, ft, opts, res, cb).await?;
            decode_ret(&lowered)
        })
    })?;
    match core_linker.get(&mut *store, "_", "_")? {
        Extern::Func(f) => Ok(f),
        _ => Err(component_err(ComponentError::link(
            "failed to extract async lowered core function",
        ))),
    }
}

fn ret_unit(vals: &[Val]) -> Result<()> {
    if vals.is_empty() {
        Ok(())
    } else {
        Err(component_err(ComponentError::canon(
            "expected 0 lowered results",
        )))
    }
}

fn ret_i32(vals: &[Val]) -> Result<i32> {
    if vals.len() != 1 {
        return Err(component_err(ComponentError::canon(
            "expected 1 lowered i32 result",
        )));
    }
    expect_i32(vals[0])
}

fn ret_i64(vals: &[Val]) -> Result<i64> {
    if vals.len() != 1 {
        return Err(component_err(ComponentError::canon(
            "expected 1 lowered i64 result",
        )));
    }
    expect_i64(vals[0])
}

fn ret_f32(vals: &[Val]) -> Result<f32> {
    if vals.len() != 1 {
        return Err(component_err(ComponentError::canon(
            "expected 1 lowered f32 result",
        )));
    }
    Ok(f32::from_bits(expect_f32(vals[0])?))
}

fn ret_f64(vals: &[Val]) -> Result<f64> {
    if vals.len() != 1 {
        return Err(component_err(ComponentError::canon(
            "expected 1 lowered f64 result",
        )));
    }
    Ok(f64::from_bits(expect_f64(vals[0])?))
}

macro_rules! dispatch_async_lower_for_ret {
    ($engine:expr, $store:expr, $func_ty:expr, $opts:expr, $res:expr, $cb:expr, $params:expr, $ret_ty:ty, $ret_fn:expr) => {{
        use CoreValType::{F32, F64, I32, I64};
        match $params {
            [] => wrap_async_sig::<T, (), $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |()| Vec::new(),
                $ret_fn,
            ),
            [I32] => wrap_async_sig::<T, i32, $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |a| vec![Val::I32(a)],
                $ret_fn,
            ),
            [I64] => wrap_async_sig::<T, i64, $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |a| vec![Val::I64(a)],
                $ret_fn,
            ),
            [F32] => wrap_async_sig::<T, f32, $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |a| vec![Val::F32(a.to_bits())],
                $ret_fn,
            ),
            [F64] => wrap_async_sig::<T, f64, $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |a| vec![Val::F64(a.to_bits())],
                $ret_fn,
            ),
            [I32, I32] => wrap_async_sig::<T, (i32, i32), $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |(a, b)| vec![Val::I32(a), Val::I32(b)],
                $ret_fn,
            ),
            [I32, I64] => wrap_async_sig::<T, (i32, i64), $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |(a, b)| vec![Val::I32(a), Val::I64(b)],
                $ret_fn,
            ),
            [I64, I32] => wrap_async_sig::<T, (i64, i32), $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |(a, b)| vec![Val::I64(a), Val::I32(b)],
                $ret_fn,
            ),
            [I64, I64] => wrap_async_sig::<T, (i64, i64), $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |(a, b)| vec![Val::I64(a), Val::I64(b)],
                $ret_fn,
            ),
            [I32, I32, I32] => wrap_async_sig::<T, (i32, i32, i32), $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |(a, b, c)| vec![Val::I32(a), Val::I32(b), Val::I32(c)],
                $ret_fn,
            ),
            [I32, I64, I32] => wrap_async_sig::<T, (i32, i64, i32), $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |(a, b, c)| vec![Val::I32(a), Val::I64(b), Val::I32(c)],
                $ret_fn,
            ),
            [I32, I32, I32, I32] => wrap_async_sig::<T, (i32, i32, i32, i32), $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |(a, b, c, d)| vec![Val::I32(a), Val::I32(b), Val::I32(c), Val::I32(d)],
                $ret_fn,
            ),
            [I32, I32, I64, I32] => wrap_async_sig::<T, (i32, i32, i64, i32), $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |(a, b, c, d)| vec![Val::I32(a), Val::I32(b), Val::I64(c), Val::I32(d)],
                $ret_fn,
            ),
            [I32, I32, I32, I32, I32] => wrap_async_sig::<T, (i32, i32, i32, i32, i32), $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |(a, b, c, d, e)| {
                    vec![
                        Val::I32(a),
                        Val::I32(b),
                        Val::I32(c),
                        Val::I32(d),
                        Val::I32(e),
                    ]
                },
                $ret_fn,
            ),
            [I32, I32, I32, I32, I32, I32] => {
                wrap_async_sig::<T, (i32, i32, i32, i32, i32, i32), $ret_ty>(
                    $engine,
                    $store,
                    $func_ty,
                    $opts,
                    $res,
                    $cb,
                    |(a, b, c, d, e, f)| {
                        vec![
                            Val::I32(a),
                            Val::I32(b),
                            Val::I32(c),
                            Val::I32(d),
                            Val::I32(e),
                            Val::I32(f),
                        ]
                    },
                    $ret_fn,
                )
            }
            [I32, I32, I32, I32, I32, I32, I32] => {
                wrap_async_sig::<T, (i32, i32, i32, i32, i32, i32, i32), $ret_ty>(
                    $engine,
                    $store,
                    $func_ty,
                    $opts,
                    $res,
                    $cb,
                    |(a, b, c, d, e, f, g)| {
                        vec![
                            Val::I32(a),
                            Val::I32(b),
                            Val::I32(c),
                            Val::I32(d),
                            Val::I32(e),
                            Val::I32(f),
                            Val::I32(g),
                        ]
                    },
                    $ret_fn,
                )
            }
            [I32, I32, I32, I32, I32, I32, I32, I32] => {
                wrap_async_sig::<T, (i32, i32, i32, i32, i32, i32, i32, i32), $ret_ty>(
                    $engine,
                    $store,
                    $func_ty,
                    $opts,
                    $res,
                    $cb,
                    |(a, b, c, d, e, f, g, h)| {
                        vec![
                            Val::I32(a),
                            Val::I32(b),
                            Val::I32(c),
                            Val::I32(d),
                            Val::I32(e),
                            Val::I32(f),
                            Val::I32(g),
                            Val::I32(h),
                        ]
                    },
                    $ret_fn,
                )
            }
            [I32, I32, I32, I32, I32, I32, I32, I32, I32] => {
                wrap_async_sig::<T, (i32, i32, i32, i32, i32, i32, i32, i32, i32), $ret_ty>(
                    $engine,
                    $store,
                    $func_ty,
                    $opts,
                    $res,
                    $cb,
                    |(a, b, c, d, e, f, g, h, i)| {
                        vec![
                            Val::I32(a),
                            Val::I32(b),
                            Val::I32(c),
                            Val::I32(d),
                            Val::I32(e),
                            Val::I32(f),
                            Val::I32(g),
                            Val::I32(h),
                            Val::I32(i),
                        ]
                    },
                    $ret_fn,
                )
            }
            [I32, I32, I32, I32, I32, I32, I32, I32, I32, I32] => {
                wrap_async_sig::<T, (i32, i32, i32, i32, i32, i32, i32, i32, i32, i32), $ret_ty>(
                    $engine,
                    $store,
                    $func_ty,
                    $opts,
                    $res,
                    $cb,
                    |(a, b, c, d, e, f, g, h, i, j)| {
                        vec![
                            Val::I32(a),
                            Val::I32(b),
                            Val::I32(c),
                            Val::I32(d),
                            Val::I32(e),
                            Val::I32(f),
                            Val::I32(g),
                            Val::I32(h),
                            Val::I32(i),
                            Val::I32(j),
                        ]
                    },
                    $ret_fn,
                )
            }
            other => Err(component_err(ComponentError::link(format!(
                "unsupported async host lowered parameter signature: {other:?}"
            )))),
        }
    }};
}

fn lower_async_callback_to_core_func<T: Send + 'static>(
    engine: &Engine,
    store: &mut StoreContextMut<'_, T>,
    func_ty: ComponentFuncType,
    runtime_opts: NativeCanonOptions,
    resources: NativeResources<T>,
    callback: NativeAsyncHostCallback<T>,
) -> Result<Func> {
    let core_sig = core_func_type_for_lower(&func_ty);
    let params = core_sig.params.as_slice();
    match core_sig.results.as_slice() {
        [] => dispatch_async_lower_for_ret!(
            engine,
            store,
            func_ty,
            runtime_opts,
            resources,
            callback,
            params,
            (),
            ret_unit
        ),
        [CoreValType::I32] => dispatch_async_lower_for_ret!(
            engine,
            store,
            func_ty,
            runtime_opts,
            resources,
            callback,
            params,
            i32,
            ret_i32
        ),
        [CoreValType::I64] => dispatch_async_lower_for_ret!(
            engine,
            store,
            func_ty,
            runtime_opts,
            resources,
            callback,
            params,
            i64,
            ret_i64
        ),
        [CoreValType::F32] => dispatch_async_lower_for_ret!(
            engine,
            store,
            func_ty,
            runtime_opts,
            resources,
            callback,
            params,
            f32,
            ret_f32
        ),
        [CoreValType::F64] => dispatch_async_lower_for_ret!(
            engine,
            store,
            func_ty,
            runtime_opts,
            resources,
            callback,
            params,
            f64,
            ret_f64
        ),
        other => Err(component_err(ComponentError::link(format!(
            "unsupported async host lowered result signature: {other:?}"
        )))),
    }
}

// -----------------------------------------------------------------------------
// Dynamic Core `Func` Async Dispatch (on Managed Guest Fibers)
// -----------------------------------------------------------------------------

async fn call_typed_async_with_result<T, P, R>(
    store: &mut Store<T>,
    func: Func,
    params: P,
    encode_ret: fn(R) -> Vec<Val>,
) -> Result<Vec<Val>>
where
    T: Send + 'static,
    P: WasmParams,
    R: WasmResults,
{
    let typed = func.typed::<P, R>(&*store)?;
    let out = typed
        .call_async(store, params)
        .await
        .map_err(trap_uncaught_wasm_exception)?;
    Ok(encode_ret(out))
}

fn enc_unit(_: ()) -> Vec<Val> {
    Vec::new()
}
fn enc_i32(v: i32) -> Vec<Val> {
    vec![Val::I32(v)]
}
fn enc_i64(v: i64) -> Vec<Val> {
    vec![Val::I64(v)]
}
fn enc_f32(v: f32) -> Vec<Val> {
    vec![Val::F32(v.to_bits())]
}
fn enc_f64(v: f64) -> Vec<Val> {
    vec![Val::F64(v.to_bits())]
}

macro_rules! dispatch_core_async_params {
    ($store:expr, $func:expr, $args:expr, $param_tys:expr, $ret_ty:ty, $enc:expr) => {{
        use AotValType::{F32, F64, I32, I64};
        match $param_tys {
            [] => call_typed_async_with_result::<T, (), $ret_ty>($store, $func, (), $enc).await,
            [I32] => {
                call_typed_async_with_result::<T, i32, $ret_ty>(
                    $store,
                    $func,
                    expect_i32($args[0])?,
                    $enc,
                )
                .await
            }
            [I64] => {
                call_typed_async_with_result::<T, i64, $ret_ty>(
                    $store,
                    $func,
                    expect_i64($args[0])?,
                    $enc,
                )
                .await
            }
            [F32] => {
                call_typed_async_with_result::<T, f32, $ret_ty>(
                    $store,
                    $func,
                    f32::from_bits(expect_f32($args[0])?),
                    $enc,
                )
                .await
            }
            [F64] => {
                call_typed_async_with_result::<T, f64, $ret_ty>(
                    $store,
                    $func,
                    f64::from_bits(expect_f64($args[0])?),
                    $enc,
                )
                .await
            }
            [I32, I32] => {
                call_typed_async_with_result::<T, (i32, i32), $ret_ty>(
                    $store,
                    $func,
                    (expect_i32($args[0])?, expect_i32($args[1])?),
                    $enc,
                )
                .await
            }
            [I32, I64] => {
                call_typed_async_with_result::<T, (i32, i64), $ret_ty>(
                    $store,
                    $func,
                    (expect_i32($args[0])?, expect_i64($args[1])?),
                    $enc,
                )
                .await
            }
            [I32, F32] => {
                call_typed_async_with_result::<T, (i32, f32), $ret_ty>(
                    $store,
                    $func,
                    (expect_i32($args[0])?, f32::from_bits(expect_f32($args[1])?)),
                    $enc,
                )
                .await
            }
            [I32, F64] => {
                call_typed_async_with_result::<T, (i32, f64), $ret_ty>(
                    $store,
                    $func,
                    (expect_i32($args[0])?, f64::from_bits(expect_f64($args[1])?)),
                    $enc,
                )
                .await
            }
            [I64, I32] => {
                call_typed_async_with_result::<T, (i64, i32), $ret_ty>(
                    $store,
                    $func,
                    (expect_i64($args[0])?, expect_i32($args[1])?),
                    $enc,
                )
                .await
            }
            [I64, I64] => {
                call_typed_async_with_result::<T, (i64, i64), $ret_ty>(
                    $store,
                    $func,
                    (expect_i64($args[0])?, expect_i64($args[1])?),
                    $enc,
                )
                .await
            }
            [F32, F32] => {
                call_typed_async_with_result::<T, (f32, f32), $ret_ty>(
                    $store,
                    $func,
                    (
                        f32::from_bits(expect_f32($args[0])?),
                        f32::from_bits(expect_f32($args[1])?),
                    ),
                    $enc,
                )
                .await
            }
            [F64, F64] => {
                call_typed_async_with_result::<T, (f64, f64), $ret_ty>(
                    $store,
                    $func,
                    (
                        f64::from_bits(expect_f64($args[0])?),
                        f64::from_bits(expect_f64($args[1])?),
                    ),
                    $enc,
                )
                .await
            }
            [I32, I32, I32] => {
                call_typed_async_with_result::<T, (i32, i32, i32), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i32($args[1])?,
                        expect_i32($args[2])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I32, I64] => {
                call_typed_async_with_result::<T, (i32, i32, i64), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i32($args[1])?,
                        expect_i64($args[2])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I64, I32] => {
                call_typed_async_with_result::<T, (i32, i64, i32), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i64($args[1])?,
                        expect_i32($args[2])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I32, I32, I32] => {
                call_typed_async_with_result::<T, (i32, i32, i32, i32), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i32($args[1])?,
                        expect_i32($args[2])?,
                        expect_i32($args[3])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I32, I32, I32, I32] => {
                call_typed_async_with_result::<T, (i32, i32, i32, i32, i32), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i32($args[1])?,
                        expect_i32($args[2])?,
                        expect_i32($args[3])?,
                        expect_i32($args[4])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I32, I32, I32, I32, I32] => {
                call_typed_async_with_result::<T, (i32, i32, i32, i32, i32, i32), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i32($args[1])?,
                        expect_i32($args[2])?,
                        expect_i32($args[3])?,
                        expect_i32($args[4])?,
                        expect_i32($args[5])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I32, I32, I32, I32, I32, I32] => {
                call_typed_async_with_result::<T, (i32, i32, i32, i32, i32, i32, i32), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i32($args[1])?,
                        expect_i32($args[2])?,
                        expect_i32($args[3])?,
                        expect_i32($args[4])?,
                        expect_i32($args[5])?,
                        expect_i32($args[6])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I32, I32, I32, I32, I32, I32, I32] => call_typed_async_with_result::<
                T,
                (i32, i32, i32, i32, i32, i32, i32, i32),
                $ret_ty,
            >(
                $store,
                $func,
                (
                    expect_i32($args[0])?,
                    expect_i32($args[1])?,
                    expect_i32($args[2])?,
                    expect_i32($args[3])?,
                    expect_i32($args[4])?,
                    expect_i32($args[5])?,
                    expect_i32($args[6])?,
                    expect_i32($args[7])?,
                ),
                $enc,
            )
            .await,
            [I32, I32, I32, I32, I32, I32, I32, I32, I32] => {
                call_typed_async_with_result::<
                    T,
                    (i32, i32, i32, i32, i32, i32, i32, i32, i32),
                    $ret_ty,
                >(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i32($args[1])?,
                        expect_i32($args[2])?,
                        expect_i32($args[3])?,
                        expect_i32($args[4])?,
                        expect_i32($args[5])?,
                        expect_i32($args[6])?,
                        expect_i32($args[7])?,
                        expect_i32($args[8])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I32, I32, I32, I32, I32, I32, I32, I32, I32] => {
                call_typed_async_with_result::<
                    T,
                    (i32, i32, i32, i32, i32, i32, i32, i32, i32, i32),
                    $ret_ty,
                >(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i32($args[1])?,
                        expect_i32($args[2])?,
                        expect_i32($args[3])?,
                        expect_i32($args[4])?,
                        expect_i32($args[5])?,
                        expect_i32($args[6])?,
                        expect_i32($args[7])?,
                        expect_i32($args[8])?,
                        expect_i32($args[9])?,
                    ),
                    $enc,
                )
                .await
            }
            [I64, I64, I64] => {
                call_typed_async_with_result::<T, (i64, i64, i64), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i64($args[0])?,
                        expect_i64($args[1])?,
                        expect_i64($args[2])?,
                    ),
                    $enc,
                )
                .await
            }
            [I64, I64, I64, I64] => {
                call_typed_async_with_result::<T, (i64, i64, i64, i64), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i64($args[0])?,
                        expect_i64($args[1])?,
                        expect_i64($args[2])?,
                        expect_i64($args[3])?,
                    ),
                    $enc,
                )
                .await
            }
            [I64, I64, I64, I64, I64] => {
                call_typed_async_with_result::<T, (i64, i64, i64, i64, i64), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i64($args[0])?,
                        expect_i64($args[1])?,
                        expect_i64($args[2])?,
                        expect_i64($args[3])?,
                        expect_i64($args[4])?,
                    ),
                    $enc,
                )
                .await
            }
            [I64, I64, I64, I64, I64, I64] => {
                call_typed_async_with_result::<T, (i64, i64, i64, i64, i64, i64), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i64($args[0])?,
                        expect_i64($args[1])?,
                        expect_i64($args[2])?,
                        expect_i64($args[3])?,
                        expect_i64($args[4])?,
                        expect_i64($args[5])?,
                    ),
                    $enc,
                )
                .await
            }
            [I64, I64, I64, I64, I64, I64, I64] => {
                call_typed_async_with_result::<T, (i64, i64, i64, i64, i64, i64, i64), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i64($args[0])?,
                        expect_i64($args[1])?,
                        expect_i64($args[2])?,
                        expect_i64($args[3])?,
                        expect_i64($args[4])?,
                        expect_i64($args[5])?,
                        expect_i64($args[6])?,
                    ),
                    $enc,
                )
                .await
            }
            [I64, I64, I64, I64, I64, I64, I64, I64] => call_typed_async_with_result::<
                T,
                (i64, i64, i64, i64, i64, i64, i64, i64),
                $ret_ty,
            >(
                $store,
                $func,
                (
                    expect_i64($args[0])?,
                    expect_i64($args[1])?,
                    expect_i64($args[2])?,
                    expect_i64($args[3])?,
                    expect_i64($args[4])?,
                    expect_i64($args[5])?,
                    expect_i64($args[6])?,
                    expect_i64($args[7])?,
                ),
                $enc,
            )
            .await,
            [I64, I64, I64, I64, I64, I64, I64, I64, I64] => {
                call_typed_async_with_result::<
                    T,
                    (i64, i64, i64, i64, i64, i64, i64, i64, i64),
                    $ret_ty,
                >(
                    $store,
                    $func,
                    (
                        expect_i64($args[0])?,
                        expect_i64($args[1])?,
                        expect_i64($args[2])?,
                        expect_i64($args[3])?,
                        expect_i64($args[4])?,
                        expect_i64($args[5])?,
                        expect_i64($args[6])?,
                        expect_i64($args[7])?,
                        expect_i64($args[8])?,
                    ),
                    $enc,
                )
                .await
            }
            [I64, I64, I64, I64, I64, I64, I64, I64, I64, I64] => {
                call_typed_async_with_result::<
                    T,
                    (i64, i64, i64, i64, i64, i64, i64, i64, i64, i64),
                    $ret_ty,
                >(
                    $store,
                    $func,
                    (
                        expect_i64($args[0])?,
                        expect_i64($args[1])?,
                        expect_i64($args[2])?,
                        expect_i64($args[3])?,
                        expect_i64($args[4])?,
                        expect_i64($args[5])?,
                        expect_i64($args[6])?,
                        expect_i64($args[7])?,
                        expect_i64($args[8])?,
                        expect_i64($args[9])?,
                    ),
                    $enc,
                )
                .await
            }
            [I64, I32, I32] => {
                call_typed_async_with_result::<T, (i64, i32, i32), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i64($args[0])?,
                        expect_i32($args[1])?,
                        expect_i32($args[2])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I64, I64] => {
                call_typed_async_with_result::<T, (i32, i64, i64), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i64($args[1])?,
                        expect_i64($args[2])?,
                    ),
                    $enc,
                )
                .await
            }
            [I64, I64, I32] => {
                call_typed_async_with_result::<T, (i64, i64, i32), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i64($args[0])?,
                        expect_i64($args[1])?,
                        expect_i32($args[2])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I32, I32, I64] => {
                call_typed_async_with_result::<T, (i32, i32, i32, i64), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i32($args[1])?,
                        expect_i32($args[2])?,
                        expect_i64($args[3])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I32, I64, I32] => {
                call_typed_async_with_result::<T, (i32, i32, i64, i32), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i32($args[1])?,
                        expect_i64($args[2])?,
                        expect_i32($args[3])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I64, I32, I32] => {
                call_typed_async_with_result::<T, (i32, i64, i32, i32), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i64($args[1])?,
                        expect_i32($args[2])?,
                        expect_i32($args[3])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I32, I32, I32, I64] => {
                call_typed_async_with_result::<T, (i32, i32, i32, i32, i64), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i32($args[1])?,
                        expect_i32($args[2])?,
                        expect_i32($args[3])?,
                        expect_i64($args[4])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I32, I32, I32, I32, I64] => {
                call_typed_async_with_result::<T, (i32, i32, i32, i32, i32, i64), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i32($args[1])?,
                        expect_i32($args[2])?,
                        expect_i32($args[3])?,
                        expect_i32($args[4])?,
                        expect_i64($args[5])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I32, I32, I32, I32, I32, I64] => {
                call_typed_async_with_result::<T, (i32, i32, i32, i32, i32, i32, i64), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i32($args[1])?,
                        expect_i32($args[2])?,
                        expect_i32($args[3])?,
                        expect_i32($args[4])?,
                        expect_i32($args[5])?,
                        expect_i64($args[6])?,
                    ),
                    $enc,
                )
                .await
            }
            // Signature-independent dynamic async dispatch via `Func::call_async` for >10 flat
            // params or uncommon mixed-type flat shapes so every signature runs on a managed
            // guard-page-protected OS fiber with zero synchronous fallback.
            _ => {
                let ft = $func.ty(&*$store);
                let mut rets: Vec<Val> = ft
                    .results()
                    .map(|vt| match vt {
                        AotValType::I32 => Val::I32(0),
                        AotValType::I64 => Val::I64(0),
                        AotValType::F32 => Val::F32(0),
                        AotValType::F64 => Val::F64(0),
                        AotValType::V128 => Val::V128(0),
                        AotValType::Ref(_) => Val::AnyRef(None),
                    })
                    .collect();
                $func
                    .call_async($store.as_context_mut(), $args, &mut rets)
                    .await
                    .map_err(trap_uncaught_wasm_exception)?;
                Ok(rets)
            }
        }
    }};
}

/// Invokes a core WebAssembly [`Func`] asynchronously on a managed guest fiber via
/// [`wtime_aot_host::TypedFunc::call_async`].
pub(crate) async fn call_core_func_async_typed<T: Send + 'static>(
    store: &mut Store<T>,
    func: Func,
    args: &[Val],
) -> Result<Vec<Val>> {
    let ft = func.ty(&*store);
    let param_tys: Vec<AotValType> = ft.params().collect();
    let result_tys: Vec<AotValType> = ft.results().collect();
    match result_tys.as_slice() {
        [] => {
            dispatch_core_async_params!(store, func, args, param_tys.as_slice(), (), enc_unit)
        }
        [AotValType::I32] => {
            dispatch_core_async_params!(store, func, args, param_tys.as_slice(), i32, enc_i32)
        }
        [AotValType::I64] => {
            dispatch_core_async_params!(store, func, args, param_tys.as_slice(), i64, enc_i64)
        }
        [AotValType::F32] => {
            dispatch_core_async_params!(store, func, args, param_tys.as_slice(), f32, enc_f32)
        }
        [AotValType::F64] => {
            dispatch_core_async_params!(store, func, args, param_tys.as_slice(), f64, enc_f64)
        }
        _ => {
            let mut rets: Vec<Val> = result_tys
                .into_iter()
                .map(|vt| match vt {
                    AotValType::I32 => Val::I32(0),
                    AotValType::I64 => Val::I64(0),
                    AotValType::F32 => Val::F32(0),
                    AotValType::F64 => Val::F64(0),
                    AotValType::V128 => Val::V128(0),
                    AotValType::Ref(_) => Val::AnyRef(None),
                })
                .collect();
            func.call_async(store.as_context_mut(), args, &mut rets)
                .await
                .map_err(trap_uncaught_wasm_exception)?;
            Ok(rets)
        }
    }
}

/// Executes a batch of `(align, size)` `cabi_realloc` allocations asynchronously on managed guest
/// fibers while holding [`MayLeaveGuard`], validating each returned pointer against linear memory.
pub(crate) async fn prealloc_guest_ptrs_async<T: Send + 'static>(
    store: &mut Store<T>,
    opts: &NativeCanonOptions,
    realloc_typed: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
    allocs: &[(u32, u32)],
) -> Result<VecDeque<(u32, u32, u32)>> {
    if allocs.is_empty() {
        return Ok(VecDeque::new());
    }
    let mem = require_memory(&*store, opts)?;
    let realloc = match realloc_typed {
        Some(tf) => tf,
        None => {
            let rf = opts.realloc.ok_or_else(|| {
                component_err(ComponentError::canon(
                    "canonical realloc function is required to allocate guest memory",
                ))
            })?;
            rf.typed::<(i32, i32, i32, i32), i32>(&*store)?
        }
    };
    let mut out = VecDeque::with_capacity(allocs.len());
    let _may_leave = MayLeaveGuard::enter(opts.may_leave.as_ref());
    for &(align, size) in allocs {
        if size == 0 {
            continue;
        }
        let ptr = realloc
            .call_async(&mut *store, (0, 0, align as i32, size as i32))
            .await
            .map_err(trap_uncaught_wasm_exception)? as u32;
        check_aligned_range(&*store, mem, ptr, align, size)?;
        out.push_back((align, size, ptr));
    }
    Ok(out)
}

/// Invokes a `canon lift`-ed native component function asynchronously on a managed guest fiber.
pub(crate) fn invoke_lifted_async<'a, T: Send + 'static>(
    store: &'a mut Store<T>,
    core_func: Func,
    func_ty: ComponentFuncType,
    opts: NativeCanonOptions,
    resources: NativeResources<T>,
    args: Vec<ComponentVal>,
) -> ComponentCallAsync<'a, Option<ComponentVal>> {
    ComponentCallAsync::new(async move {
        let mut allocs = Vec::new();
        collect_lifted_arg_allocs(&func_ty, &opts, &args, &mut allocs)?;
        let prealloc = prealloc_guest_ptrs_async(&mut *store, &opts, None, &allocs).await?;
        let (core_args, borrow_guard, arg_transfers) = {
            let _prealloc_guard = PreallocGuestGuard::enter(prealloc);
            let mut ctx = store.as_context_mut();
            prepare_lifted_args(&mut ctx, &func_ty, &opts, resources.table(), &args)?
        };
        let mut arg_guard =
            AsyncTransferRollbackGuard::new(resources.clone(), borrow_guard, arg_transfers);
        let raw_results = call_core_func_async_typed(&mut *store, core_func, &core_args).await?;
        // Guest core function has run and taken ownership of any transferred `own<R>` arguments.
        arg_guard.disarm_transfers();
        let lifted = {
            let ctx = store.as_context_mut();
            match lift_lifted_results(&ctx, &func_ty, &opts, &resources, &raw_results) {
                Ok(v) => v,
                Err(err) => {
                    arg_guard.release_borrows();
                    return Err(err);
                }
            }
        };
        if let Some(post_return) = opts.post_return {
            let pr_res = {
                let _may_leave = MayLeaveGuard::enter(opts.may_leave.as_ref());
                call_core_func_async_typed(&mut *store, post_return, &raw_results)
                    .await
                    .and_then(|pr_results| {
                        if !pr_results.is_empty() {
                            Err(component_err(ComponentError::canon(
                                "post-return function must return 0 values",
                            )))
                        } else {
                            Ok(())
                        }
                    })
            };
            if let Err(err) = pr_res {
                if let Some(val) = lifted.as_ref() {
                    let mut ctx = store.as_context_mut();
                    resources.drop_owned_handles_in_val(&mut ctx, val);
                }
                arg_guard.release_borrows();
                return Err(err);
            }
        }
        arg_guard.release_borrows();
        Ok(lifted)
    })
}
