//! Native AOT Component Model Async (`0.3` preview) canonical built-ins and async lift/lower
//! invocation helpers.
//!
//! Wires all Component Model Async canonical built-ins (`task.*`, `backpressure.*`, `context.*`,
//! `thread.yield`, `waitable-set.*`, `waitable.join`, `subtask.*`, `stream.*`, `future.*`,
//! `error-context.*`), plus async `canon lift` (stackful and callback-driven) and async
//! `canon lower` (both synchronous and fiber-backed `func_async` host functions), directly onto
//! [`wtime_component::AsyncStateTable`] and [`wtime_aot_host::Func`] while keeping
//! `wtime-component-host` strictly `#![forbid(unsafe_code)]`.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use wtime_aot_host::{
    AsContext, AsContextMut, Caller, Engine, Error, Func, Memory, Result, Store, StoreContextMut,
    Val, WasmParams,
};
use wtime_component::{
    ActiveCallScope, AsyncEventCode, AsyncResultCode, AsyncStateTable, CallBorrowScope, CanonFunc,
    CanonOpt, ComponentError, ComponentFuncType, ComponentLimits, ComponentVal, FutureWritePlan,
    StreamWritePlan, SubtaskState, ValType, WaitableEvent, core_func_type_for_async_lift,
    core_func_type_for_async_lower, pack_handle_pair, validate_async_builtin_options,
};
use wtime_types::{FuncType as CoreFuncType, ValType as CoreValType};

use crate::async_rt::{
    AsyncCoreLowerer, AsyncTransferRollbackGuard, ComponentCallAsync, NativeAsyncHostCallContext,
    NativeAsyncHostCallback, call_core_func_async_typed, prealloc_guest_ptrs_async,
};
use crate::canon::{
    FlatCursor, MAX_FLAT_PARAMS, NativeCanonOptions, OwnTransferJournal, PreallocGuestGuard,
    alignment, aot_func_type_matches, byte_size, check_aligned_range, check_aligned_range_opts,
    checked_ptr_add, collect_lifted_arg_allocs, core_func_type_for_lower, core_func_type_to_aot,
    ensure_may_leave, ensure_memory32, flat_types, invoke_lifted_with_native_resources,
    lift_async_lowered_args_journaled, lift_flat_journaled, lift_lowered_args_journaled,
    load_from_memory_journaled, load_string, lower_async_lowered_result_with_native_resources,
    lower_lowered_result_with_native_resources, prepare_lifted_args, store_to_memory,
    store_to_memory_journaled, validate_realloc_func, write_bytes,
};
use crate::instance::NativeComponentFunc;
use crate::linker::NativeHostCallContext;
use crate::resource::{NativeResources, component_err, trap_uncaught_wasm_exception};

/// Shared per-component-tree registry tracking pending blocked `future.read` / `stream.read`
/// destination buffers and pending blocked `future.write` / `stream.write` transfer rollback
/// journals across native AOT async built-ins and callback loops.
#[derive(Clone, Default)]
pub struct PendingNativeAsyncIo {
    reads: Arc<Mutex<BTreeMap<(u64, u32), PendingReadTarget>>>,
    writes: Arc<Mutex<BTreeMap<(u64, u32), OwnTransferJournal>>>,
    read_count: Arc<AtomicUsize>,
    write_count: Arc<AtomicUsize>,
}

struct PendingReadTarget {
    ptr: u32,
    elem_ty: Option<Arc<ValType>>,
    opts: NativeCanonOptions,
}

impl PendingNativeAsyncIo {
    /// Creates an empty [`PendingNativeAsyncIo`] registry.
    pub fn new() -> Self {
        Self::default()
    }

    fn insert_read(&self, instance_id: u64, handle: u32, target: PendingReadTarget) {
        if let Ok(mut guard) = self.reads.lock()
            && guard.insert((instance_id, handle), target).is_none()
        {
            self.read_count.fetch_add(1, Ordering::Release);
        }
    }

    fn remove_read(&self, instance_id: u64, handle: u32) -> Option<PendingReadTarget> {
        if self.read_count.load(Ordering::Acquire) == 0 {
            return None;
        }
        let removed = self
            .reads
            .lock()
            .ok()
            .and_then(|mut guard| guard.remove(&(instance_id, handle)));
        if removed.is_some() {
            self.read_count.fetch_sub(1, Ordering::Release);
        }
        removed
    }

    fn insert_write(&self, instance_id: u64, handle: u32, journal: OwnTransferJournal) {
        if let Ok(mut guard) = self.writes.lock()
            && guard.insert((instance_id, handle), journal).is_none()
        {
            self.write_count.fetch_add(1, Ordering::Release);
        }
    }

    fn remove_write(&self, instance_id: u64, handle: u32) -> Option<OwnTransferJournal> {
        if self.write_count.load(Ordering::Acquire) == 0 {
            return None;
        }
        let removed = self
            .writes
            .lock()
            .ok()
            .and_then(|mut guard| guard.remove(&(instance_id, handle)));
        if removed.is_some() {
            self.write_count.fetch_sub(1, Ordering::Release);
        }
        removed
    }
}

type LowerComponentFuncFn<T> = Arc<
    dyn Fn(
            &Engine,
            &mut StoreContextMut<'_, T>,
            NativeComponentFunc<T>,
            ComponentFuncType,
            NativeCanonOptions,
            &NativeResources<T>,
            bool,
        ) -> Result<Func>
        + Send
        + Sync,
>;

type LowerDirectScalarFn<T> = Arc<
    dyn Fn(
            &Engine,
            &mut StoreContextMut<'_, T>,
            wtime_aot_host::FuncType,
            Func,
            Arc<AtomicBool>,
        ) -> Result<Func>
        + Send
        + Sync,
>;

/// Internal closure bundle capturing `T: Send + 'static` so cross-component `canon lower`
/// boundaries execute via [`wtime_aot_host::Func::try_new_reentrant_async`], allowing downstream
/// components (sync or async, stackful or callback-driven) to cooperatively suspend the active
/// guest fiber while still completing synchronously under `call()` when non-suspending.
pub(crate) struct CrossComponentLowerer<T> {
    lower_component_func: LowerComponentFuncFn<T>,
    lower_direct_scalar: LowerDirectScalarFn<T>,
}

impl<T> Clone for CrossComponentLowerer<T> {
    fn clone(&self) -> Self {
        Self {
            lower_component_func: Arc::clone(&self.lower_component_func),
            lower_direct_scalar: Arc::clone(&self.lower_direct_scalar),
        }
    }
}

impl<T> CrossComponentLowerer<T> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn lower_func(
        &self,
        engine: &Engine,
        store: &mut StoreContextMut<'_, T>,
        target: NativeComponentFunc<T>,
        func_ty: ComponentFuncType,
        runtime_opts: NativeCanonOptions,
        resources: &NativeResources<T>,
        is_async_lower: bool,
    ) -> Result<Func> {
        (self.lower_component_func)(
            engine,
            store,
            target,
            func_ty,
            runtime_opts,
            resources,
            is_async_lower,
        )
    }

    pub(crate) fn lower_direct_scalar(
        &self,
        engine: &Engine,
        store: &mut StoreContextMut<'_, T>,
        core_sig: wtime_aot_host::FuncType,
        callee_core: Func,
        may_leave: Arc<AtomicBool>,
    ) -> Result<Func> {
        (self.lower_direct_scalar)(engine, store, core_sig, callee_core, may_leave)
    }
}

struct YieldIfAsyncFuture {
    yielded: bool,
}

impl YieldIfAsyncFuture {
    fn new() -> Self {
        Self { yielded: false }
    }
}

impl Future for YieldIfAsyncFuture {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.yielded || cx.waker().will_wake(std::task::Waker::noop()) {
            Poll::Ready(())
        } else {
            self.yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

async fn invoke_component_func_on_caller<'a, T: Send + 'static>(
    mut caller: Caller<'a, T>,
    target: &NativeComponentFunc<T>,
    resources: &NativeResources<T>,
    args: &[ComponentVal],
) -> std::result::Result<(Caller<'a, T>, Option<ComponentVal>), (Error, bool)> {
    match target {
        NativeComponentFunc::Host(h) => {
            if let Some(ref async_cb) = h.async_callback {
                let async_ctx =
                    NativeAsyncHostCallContext::new(caller, Arc::clone(resources.table()));
                let (returned_ctx, out) = async_cb(async_ctx, args.to_vec())
                    .await
                    .map_err(|err| (err, false))?;
                let caller = returned_ctx.into_caller().map_err(|err| (err, false))?;
                Ok((caller, out))
            } else {
                let res = {
                    let mut ctx =
                        NativeHostCallContext::new(caller.as_context_mut(), resources.table());
                    (h.callback)(&mut ctx, args)
                };
                res.map(|v| (caller, v)).map_err(|err| (err, false))
            }
        }
        NativeComponentFunc::Lifted {
            core_func,
            ty,
            opts,
            resources: res,
            is_async: false,
            ..
        } => {
            let out =
                invoke_lifted_with_native_resources(&mut caller, *core_func, ty, opts, res, args)?;
            Ok((caller, out))
        }
        NativeComponentFunc::Lifted {
            core_func,
            ty,
            result_arc,
            opts,
            resources: res,
            is_async: true,
            callback,
            async_state,
            pending_io,
        } => {
            if args.len() != ty.params.len() {
                return Err((
                    component_err(ComponentError::canon(format!(
                        "argument count mismatch: expected {}, got {}",
                        ty.params.len(),
                        args.len()
                    ))),
                    true,
                ));
            }
            let async_instance_id = opts.async_instance_id;
            let (core_args, borrow_guard, arg_transfers) = match prepare_lifted_args(
                &mut caller.as_context_mut(),
                ty,
                opts,
                res.table(),
                args,
            ) {
                Ok(prepared) => prepared,
                Err(err) => return Err((err, true)),
            };
            let mut arg_guard =
                AsyncTransferRollbackGuard::new(res.clone(), borrow_guard, arg_transfers);
            let expected_res = result_arc
                .as_ref()
                .map(Arc::clone)
                .or_else(|| ty.result.clone().map(Arc::new));
            let task_guard = match TaskFrameGuard::enter(
                Arc::clone(async_state),
                async_instance_id,
                expected_res,
            ) {
                Ok(g) => g,
                Err(err) => return Err((err, false)),
            };

            let mut out_buf = if callback.is_some() {
                vec![Val::I32(0)]
            } else {
                Vec::new()
            };
            if let Err(err) = core_func
                .call(&mut caller, &core_args, &mut out_buf)
                .map_err(trap_uncaught_wasm_exception)
            {
                arg_guard.disarm_transfers();
                arg_guard.release_borrows();
                drop(task_guard);
                return Err((err, false));
            }
            arg_guard.disarm_transfers();

            if let Some(cb_func) = *callback {
                let mut status = match out_buf.first().copied() {
                    Some(Val::I32(v)) => v as u32,
                    _ => 0,
                };
                let mut steps = 0usize;
                const MAX_CALLBACK_STEPS: usize = 65_536;
                while (status & 0xf) != 0 {
                    steps += 1;
                    if steps > MAX_CALLBACK_STEPS {
                        arg_guard.release_borrows();
                        drop(task_guard);
                        return Err((
                            component_err(ComponentError::limit(
                                "async callback loop exceeded step limit",
                            )),
                            false,
                        ));
                    }
                    let code = status & 0xf;
                    let set = status >> 4;
                    let (ev_code, waitable, payload) = match code {
                        1 => {
                            YieldIfAsyncFuture::new().await;
                            (AsyncEventCode::None.as_u32(), 0u32, 0u32)
                        }
                        2 => {
                            let ev = WaitableSetReadyFuture::new(
                                Arc::clone(async_state),
                                async_instance_id,
                                set,
                            )
                            .await
                            .map_err(|err| (err, false))?;
                            commit_event_side_effects(
                                &mut caller.as_context_mut(),
                                async_instance_id,
                                ev,
                                async_state,
                                pending_io,
                                res.table(),
                            )
                            .map_err(|err| (err, false))?;
                            (ev.code.as_u32(), ev.waitable, ev.payload)
                        }
                        other => {
                            arg_guard.release_borrows();
                            drop(task_guard);
                            return Err((
                                component_err(ComponentError::canon(format!(
                                    "unknown async callback status code {other}"
                                ))),
                                false,
                            ));
                        }
                    };
                    let mut next_out = [Val::I32(0)];
                    if let Err(err) = cb_func
                        .call(
                            &mut caller,
                            &[
                                Val::I32(ev_code as i32),
                                Val::I32(waitable as i32),
                                Val::I32(payload as i32),
                            ],
                            &mut next_out,
                        )
                        .map_err(trap_uncaught_wasm_exception)
                    {
                        arg_guard.release_borrows();
                        drop(task_guard);
                        return Err((err, false));
                    }
                    status = match next_out[0] {
                        Val::I32(v) => v as u32,
                        _ => 0,
                    };
                }
            }

            arg_guard.release_borrows();
            let out = task_guard.finish().map_err(|err| (err, false))?;
            Ok((caller, out))
        }
    }
}

/// Builds a [`CrossComponentLowerer`] using [`wtime_aot_host::Func::try_new_reentrant_async`]
/// so cross-component boundaries cooperatively suspend on async fibers and still run synchronously
/// when non-suspending.
pub(crate) fn make_cross_component_lowerer<T: Send + 'static>() -> CrossComponentLowerer<T> {
    let lower_component_func = Arc::new(
        |engine: &Engine,
         store: &mut StoreContextMut<'_, T>,
         target: NativeComponentFunc<T>,
         func_ty: ComponentFuncType,
         runtime_opts: NativeCanonOptions,
         resources: &NativeResources<T>,
         is_async_lower: bool|
         -> Result<Func> {
            let core_sig = if is_async_lower {
                core_func_type_to_aot(engine, &core_func_type_for_async_lower(&func_ty))?
            } else {
                core_func_type_to_aot(engine, &core_func_type_for_lower(&func_ty))?
            };
            let res_handle = resources.clone();
            Func::try_new_reentrant_async(
                &mut *store,
                core_sig,
                move |caller, core_args, core_results| {
                    let target = target.clone();
                    let func_ty = func_ty.clone();
                    let runtime_opts = runtime_opts.clone();
                    let res_handle = res_handle.clone();
                    Box::new(async move {
                        ensure_may_leave(runtime_opts.may_leave.as_ref())?;
                        let mut borrow_guard = ActiveCallScope::new(Arc::clone(res_handle.table()));
                        let (lifted_args, retptr, lift_transfers) = if is_async_lower {
                            lift_async_lowered_args_journaled(
                                &caller,
                                &func_ty,
                                &runtime_opts,
                                res_handle.table(),
                                borrow_guard.scope_mut(),
                                core_args,
                            )?
                        } else {
                            lift_lowered_args_journaled(
                                &caller,
                                &func_ty,
                                &runtime_opts,
                                res_handle.table(),
                                borrow_guard.scope_mut(),
                                core_args,
                            )?
                        };
                        let mut guard = AsyncTransferRollbackGuard::new(
                            res_handle.clone(),
                            borrow_guard,
                            lift_transfers,
                        );
                        let (mut caller, result) = match invoke_component_func_on_caller(
                            caller,
                            &target,
                            &res_handle,
                            &lifted_args,
                        )
                        .await
                        {
                            Ok(pair) => pair,
                            Err((err, pre_call_failed)) => {
                                if !pre_call_failed {
                                    guard.disarm_transfers();
                                }
                                guard.release_borrows();
                                return Err(err);
                            }
                        };
                        guard.disarm_transfers();
                        guard.release_borrows();

                        if is_async_lower {
                            lower_async_lowered_result_with_native_resources(
                                &mut caller,
                                &func_ty,
                                &runtime_opts,
                                &res_handle,
                                retptr,
                                result,
                            )?;
                            if let Some(slot) = core_results.first_mut() {
                                *slot = Val::I32(SubtaskState::Returned as i32);
                            }
                        } else {
                            let lowered = lower_lowered_result_with_native_resources(
                                &mut caller,
                                &func_ty,
                                &runtime_opts,
                                &res_handle,
                                retptr,
                                result,
                            )?;
                            if lowered.len() != core_results.len() {
                                return Err(component_err(ComponentError::canon(format!(
                                    "canon lower result count mismatch: expected {}, got {}",
                                    core_results.len(),
                                    lowered.len()
                                ))));
                            }
                            core_results.copy_from_slice(&lowered);
                        }
                        Ok(())
                    })
                },
            )
        },
    );

    let lower_direct_scalar = Arc::new(
        |_engine: &Engine,
         store: &mut StoreContextMut<'_, T>,
         core_sig: wtime_aot_host::FuncType,
         callee_core: Func,
         may_leave: Arc<AtomicBool>|
         -> Result<Func> {
            Func::try_new_reentrant_async(
                &mut *store,
                core_sig,
                move |mut caller, core_args, core_results| {
                    let may_leave = Arc::clone(&may_leave);
                    Box::new(async move {
                        ensure_may_leave(Some(&may_leave))?;
                        callee_core
                            .call(&mut caller, core_args, core_results)
                            .map_err(trap_uncaught_wasm_exception)
                    })
                },
            )
        },
    );

    CrossComponentLowerer {
        lower_component_func,
        lower_direct_scalar,
    }
}

/// Internal closure capturing `T: Send + 'static` so [`crate::NativeComponentLinker`] can lower
/// `canon waitable-set.wait` through [`wtime_aot_host::Linker::func_wrap_async`] and cooperatively
/// suspend managed guest fibers when no event is immediately queued.
pub(crate) type WaitableWaitLowerer<T> = Arc<
    dyn Fn(
            &Engine,
            &mut StoreContextMut<'_, T>,
            u64,
            Memory,
            Arc<AtomicBool>,
            Arc<Mutex<AsyncStateTable>>,
            PendingNativeAsyncIo,
            NativeResources<T>,
        ) -> Result<Func>
        + Send
        + Sync,
>;

fn release_temp_borrows(
    resources: &Arc<Mutex<wtime_component::ResourceTable>>,
    scope: &mut CallBorrowScope,
) {
    if scope.is_empty() {
        return;
    }
    let pending = if let Ok(mut guard) = resources.lock() {
        scope.release_all(&mut guard)
    } else {
        Vec::new()
    };
    for dtor in pending {
        let _ = dtor.invoke_host_or_into_guest();
    }
}

fn expect_i32_arg(args: &[Val], idx: usize, context: &str) -> Result<i32> {
    match args.get(idx) {
        Some(Val::I32(v)) => Ok(*v),
        _ => Err(component_err(ComponentError::canon(format!(
            "{context} expected i32 argument at position {idx}"
        )))),
    }
}

fn checked_elem_ptr(base: u32, index: u32, elem_size: u32) -> Result<u32> {
    let offset = index.checked_mul(elem_size).ok_or_else(|| {
        component_err(ComponentError::canon(
            "async buffer element offset overflow",
        ))
    })?;
    checked_ptr_add(base, offset)
}

fn store_stream_items<T>(
    store: &mut StoreContextMut<'_, T>,
    opts: &NativeCanonOptions,
    resources: &Arc<Mutex<wtime_component::ResourceTable>>,
    ptr: u32,
    elem_ty: &ValType,
    items: &[ComponentVal],
) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let elem_size = byte_size(elem_ty).map_err(component_err)?;
    let mut temp_scope = CallBorrowScope::new();
    let mut journal = OwnTransferJournal::default();
    let mut res = Ok(());
    for (i, item) in items.iter().enumerate() {
        let elem_ptr = match checked_elem_ptr(ptr, i as u32, elem_size) {
            Ok(p) => p,
            Err(e) => {
                res = Err(e);
                break;
            }
        };
        if let Err(e) = store_to_memory_journaled(
            &mut *store,
            opts,
            resources,
            &mut temp_scope,
            &mut journal,
            elem_ptr,
            elem_ty,
            item,
        ) {
            res = Err(e);
            break;
        }
    }
    release_temp_borrows(resources, &mut temp_scope);
    match res {
        Ok(()) => {
            journal.commit();
            Ok(())
        }
        Err(e) => {
            journal.rollback(resources);
            Err(e)
        }
    }
}

fn commit_event_side_effects<T>(
    store: &mut StoreContextMut<'_, T>,
    instance_id: u64,
    event: WaitableEvent,
    async_state: &Arc<Mutex<AsyncStateTable>>,
    pending_io: &PendingNativeAsyncIo,
    resources: &Arc<Mutex<wtime_component::ResourceTable>>,
) -> Result<()> {
    match event.code {
        AsyncEventCode::FutureRead => {
            let target = pending_io.remove_read(instance_id, event.waitable);
            if event.payload == AsyncResultCode::COMPLETED
                && let Some(target) = target
            {
                let delivered = async_state
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .future_take_delivered_in(instance_id, event.waitable)
                    .map_err(component_err)?;
                if let (Some(ety), Some(val)) = (&target.elem_ty, delivered) {
                    let mut temp_scope = CallBorrowScope::new();
                    let res = store_to_memory(
                        &mut *store,
                        &target.opts,
                        resources,
                        &mut temp_scope,
                        target.ptr,
                        ety,
                        &val,
                    );
                    release_temp_borrows(resources, &mut temp_scope);
                    res?;
                }
            }
        }
        AsyncEventCode::StreamRead => {
            let target = pending_io.remove_read(instance_id, event.waitable);
            if AsyncResultCode::count(event.payload) > 0
                && let Some(target) = target
            {
                if matches!(target.elem_ty.as_deref(), Some(ValType::U8)) {
                    let bytes = async_state
                        .lock()
                        .map_err(|_| {
                            component_err(ComponentError::resource("async state lock poisoned"))
                        })?
                        .stream_take_delivered_bytes_in(instance_id, event.waitable)
                        .map_err(component_err)?;
                    if !bytes.is_empty() {
                        let len_u32 = u32::try_from(bytes.len()).map_err(|_| {
                            component_err(ComponentError::canon("stream.read buffer size overflow"))
                        })?;
                        let mem = check_aligned_range_opts(
                            &*store,
                            &target.opts,
                            target.ptr,
                            1,
                            len_u32,
                        )?;
                        mem.write(&mut *store, target.ptr as usize, &bytes)
                            .map_err(|e| {
                                component_err(ComponentError::canon(format!(
                                    "stream.read memory write failed: {e}"
                                )))
                            })?;
                    }
                } else {
                    let items = async_state
                        .lock()
                        .map_err(|_| {
                            component_err(ComponentError::resource("async state lock poisoned"))
                        })?
                        .stream_take_delivered_in(instance_id, event.waitable)
                        .map_err(component_err)?;
                    if let Some(ety) = &target.elem_ty {
                        store_stream_items(
                            store,
                            &target.opts,
                            resources,
                            target.ptr,
                            ety,
                            &items,
                        )?;
                    }
                }
            }
        }
        AsyncEventCode::StreamWrite => {
            if let Some(mut journal) = pending_io.remove_write(instance_id, event.waitable) {
                let status = AsyncResultCode::status(event.payload);
                let count = AsyncResultCode::count(event.payload);
                if (status == AsyncResultCode::DROPPED || status == AsyncResultCode::CANCELLED)
                    && count == 0
                {
                    journal.rollback(resources);
                } else {
                    journal.commit();
                }
            }
        }
        AsyncEventCode::FutureWrite => {
            if let Some(mut journal) = pending_io.remove_write(instance_id, event.waitable) {
                if event.payload == AsyncResultCode::COMPLETED {
                    journal.commit();
                } else {
                    journal.rollback(resources);
                }
            }
        }
        AsyncEventCode::None | AsyncEventCode::Subtask | AsyncEventCode::TaskCancelled => {}
    }
    Ok(())
}

/// RAII guard pushing a per-task frame onto `async_state` for an active async `canon lift` call
/// and discarding it automatically if the call traps or its future is cancelled mid-flight.
struct TaskFrameGuard {
    async_state: Arc<Mutex<AsyncStateTable>>,
    instance_id: u64,
    active: bool,
}

impl TaskFrameGuard {
    fn enter(
        async_state: Arc<Mutex<AsyncStateTable>>,
        instance_id: u64,
        expected_result: Option<Arc<ValType>>,
    ) -> Result<Self> {
        async_state
            .lock()
            .map_err(|_| component_err(ComponentError::resource("async state lock poisoned")))?
            .push_task_frame_arc_in(instance_id, expected_result)
            .map_err(component_err)?;
        Ok(Self {
            async_state,
            instance_id,
            active: true,
        })
    }

    fn finish(mut self) -> Result<Option<ComponentVal>> {
        self.active = false;
        self.async_state
            .lock()
            .map_err(|_| component_err(ComponentError::resource("async state lock poisoned")))?
            .pop_task_frame_in(self.instance_id)
            .map_err(component_err)
    }
}

impl Drop for TaskFrameGuard {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            if let Ok(mut guard) = self.async_state.lock() {
                guard.discard_task_frame_in(self.instance_id);
            }
        }
    }
}

/// Future yielding control once to the active async executor before resuming (`YIELD`).
struct YieldOnceFuture {
    yielded: bool,
}

impl YieldOnceFuture {
    fn new() -> Self {
        Self { yielded: false }
    }
}

impl Future for YieldOnceFuture {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.yielded {
            Poll::Ready(())
        } else {
            self.yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

/// Future waiting cooperatively for a waitable set in `async_state` to deliver a ready
/// [`WaitableEvent`], trapping immediately on genuine deadlock (`!can_make_progress`).
struct WaitableSetReadyFuture {
    async_state: Arc<Mutex<AsyncStateTable>>,
    instance_id: u64,
    set: u32,
    waker_token: Option<u64>,
}

impl WaitableSetReadyFuture {
    fn new(async_state: Arc<Mutex<AsyncStateTable>>, instance_id: u64, set: u32) -> Self {
        Self {
            async_state,
            instance_id,
            set,
            waker_token: None,
        }
    }
}

impl Future for WaitableSetReadyFuture {
    type Output = Result<WaitableEvent>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut guard = match this.async_state.lock() {
            Ok(g) => g,
            Err(_) => {
                return Poll::Ready(Err(component_err(ComponentError::resource(
                    "async state lock poisoned",
                ))));
            }
        };
        if let Some(tok) = this.waker_token.take() {
            guard.unregister_waitable_set_waker_in(this.instance_id, this.set, tok);
        }
        match guard.waitable_set_poll_in(this.instance_id, this.set) {
            Ok(Some(ev)) => Poll::Ready(Ok(ev)),
            Ok(None) => match guard.waitable_set_can_make_progress_in(this.instance_id, this.set) {
                Ok(true) => {
                    match guard.register_waitable_set_waker_in(
                        this.instance_id,
                        this.set,
                        cx.waker().clone(),
                    ) {
                        Ok(tok) => {
                            this.waker_token = Some(tok);
                            Poll::Pending
                        }
                        Err(e) => Poll::Ready(Err(component_err(e))),
                    }
                }
                Ok(false) => Poll::Ready(Err(component_err(ComponentError::canon(
                    "waitable-set.wait deadlocked with no pending progress",
                )))),
                Err(e) => Poll::Ready(Err(component_err(e))),
            },
            Err(e) => Poll::Ready(Err(component_err(e))),
        }
    }
}

impl Drop for WaitableSetReadyFuture {
    fn drop(&mut self) {
        if let Some(tok) = self.waker_token.take()
            && let Ok(mut guard) = self.async_state.lock()
        {
            guard.unregister_waitable_set_waker_in(self.instance_id, self.set, tok);
        }
    }
}

/// Builds a [`WaitableWaitLowerer`] wiring `canon waitable-set.wait` through
/// [`wtime_aot_host::Linker::func_wrap_async`] so waiting on an empty waitable set with active
/// pending operations cooperatively suspends the guest fiber until woken by a peer.
pub(crate) fn make_waitable_wait_lowerer<T: Send + 'static>() -> WaitableWaitLowerer<T> {
    Arc::new(
        |_engine, store, async_instance_id, mem, may_leave, async_state, pending_io, resources| {
            Ok(Func::wrap_async(
                &mut *store,
                move |mut caller: Caller<'_, T>, (set, payload_ptr): (i32, i32)| {
                    let may_leave = Arc::clone(&may_leave);
                    let async_state = Arc::clone(&async_state);
                    let pending_io = pending_io.clone();
                    let resources = resources.clone();
                    Box::new(async move {
                        ensure_may_leave(Some(&may_leave))?;
                        let set = set as u32;
                        let payload_ptr = payload_ptr as u32;
                        check_aligned_range(&caller, mem, payload_ptr, 4, 8)?;
                        let event = WaitableSetReadyFuture::new(
                            Arc::clone(&async_state),
                            async_instance_id,
                            set,
                        )
                        .await?;
                        commit_event_side_effects(
                            &mut caller.as_context_mut(),
                            async_instance_id,
                            event,
                            &async_state,
                            &pending_io,
                            resources.table(),
                        )?;
                        check_aligned_range(&caller, mem, payload_ptr, 4, 8)?;
                        let mut buf = [0u8; 8];
                        buf[0..4].copy_from_slice(&event.waitable.to_le_bytes());
                        buf[4..8].copy_from_slice(&event.payload.to_le_bytes());
                        write_bytes(&mut caller, mem, payload_ptr, &buf)?;
                        Ok(event.code.as_u32() as i32)
                    })
                },
            ))
        },
    )
}

/// Validates that an async `canon lift` core function matches the Component Model Async ABI
/// signature (`core_func_type_for_async_lift`).
pub(crate) fn validate_async_lifted_core_func(
    engine: &Engine,
    store: impl AsContext,
    func: Func,
    func_ty: &ComponentFuncType,
    has_callback: bool,
) -> Result<()> {
    let expected = core_func_type_to_aot(
        engine,
        &core_func_type_for_async_lift(func_ty, has_callback),
    )?;
    let actual = func.ty(store);
    if !aot_func_type_matches(&actual, &expected) {
        return Err(component_err(ComponentError::validation(format!(
            "async canon lift core function signature mismatch: expected {:?} -> {:?}, got {:?} -> {:?}",
            expected.params().collect::<Vec<_>>(),
            expected.results().collect::<Vec<_>>(),
            actual.params().collect::<Vec<_>>(),
            actual.results().collect::<Vec<_>>(),
        ))));
    }
    Ok(())
}

/// Validates that an async `canon lift` callback core function has exact signature
/// `(i32, i32, i32) -> (i32)`.
pub(crate) fn validate_async_callback_func(
    engine: &Engine,
    store: impl AsContext,
    func: Func,
) -> Result<()> {
    let expected = core_func_type_to_aot(
        engine,
        &CoreFuncType::new(
            vec![CoreValType::I32, CoreValType::I32, CoreValType::I32],
            vec![CoreValType::I32],
        ),
    )?;
    let actual = func.ty(store);
    if !aot_func_type_matches(&actual, &expected) {
        return Err(component_err(ComponentError::validation(format!(
            "async canon lift callback signature mismatch: expected (i32, i32, i32) -> (i32), got {:?} -> {:?}",
            actual.params().collect::<Vec<_>>(),
            actual.results().collect::<Vec<_>>(),
        ))));
    }
    Ok(())
}

/// Drives an async `canon lift`-ed native core function synchronously (supporting both stackful
/// and callback-driven tasks) and returns the value delivered via `canon task.return`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn invoke_async_lifted_with_native_resources<T>(
    mut store: impl AsContextMut<Data = T>,
    core_func: Func,
    callback: Option<Func>,
    func_ty: &ComponentFuncType,
    opts: &NativeCanonOptions,
    resources: &NativeResources<T>,
    async_state: &Arc<Mutex<AsyncStateTable>>,
    pending_io: &PendingNativeAsyncIo,
    args: &[ComponentVal],
) -> std::result::Result<Option<ComponentVal>, (Error, bool)> {
    if args.len() != func_ty.params.len() {
        return Err((
            component_err(ComponentError::canon(format!(
                "argument count mismatch: expected {}, got {}",
                func_ty.params.len(),
                args.len()
            ))),
            true,
        ));
    }

    let async_instance_id = opts.async_instance_id;
    let mut ctx = store.as_context_mut();
    let (core_args, borrow_guard, _arg_transfers) =
        match prepare_lifted_args(&mut ctx, func_ty, opts, resources.table(), args) {
            Ok(prepared) => prepared,
            Err(err) => return Err((err, true)),
        };

    let task_guard = match TaskFrameGuard::enter(
        Arc::clone(async_state),
        async_instance_id,
        func_ty.result.clone().map(Arc::new),
    ) {
        Ok(g) => g,
        Err(err) => {
            borrow_guard.release();
            return Err((err, false));
        }
    };

    let mut out_buf = if callback.is_some() {
        vec![Val::I32(0)]
    } else {
        Vec::new()
    };
    if let Err(err) = core_func
        .call(&mut ctx, &core_args, &mut out_buf)
        .map_err(trap_uncaught_wasm_exception)
    {
        drop(task_guard);
        borrow_guard.release();
        return Err((err, false));
    }

    if let Some(cb_func) = callback {
        let mut status = match out_buf.first().copied() {
            Some(Val::I32(v)) => v as u32,
            _ => 0,
        };
        let mut steps = 0usize;
        const MAX_CALLBACK_STEPS: usize = 65_536;
        while (status & 0xf) != 0 {
            steps += 1;
            if steps > MAX_CALLBACK_STEPS {
                drop(task_guard);
                borrow_guard.release();
                return Err((
                    component_err(ComponentError::limit(
                        "async callback loop exceeded step limit",
                    )),
                    false,
                ));
            }
            let code = status & 0xf;
            let set = status >> 4;
            let (ev_code, waitable, payload) = match code {
                1 => (AsyncEventCode::None.as_u32(), 0u32, 0u32), // YIELD
                2 => {
                    // WAIT(set)
                    let ev = async_state
                        .lock()
                        .map_err(|_| {
                            (
                                component_err(ComponentError::resource(
                                    "async state lock poisoned",
                                )),
                                false,
                            )
                        })?
                        .waitable_set_poll_in(async_instance_id, set)
                        .map_err(|e| (component_err(e), false))?;
                    match ev {
                        Some(e) => {
                            if let Err(err) = commit_event_side_effects(
                                &mut ctx,
                                async_instance_id,
                                e,
                                async_state,
                                pending_io,
                                resources.table(),
                            ) {
                                drop(task_guard);
                                borrow_guard.release();
                                return Err((err, false));
                            }
                            (e.code.as_u32(), e.waitable, e.payload)
                        }
                        None => {
                            drop(task_guard);
                            borrow_guard.release();
                            return Err((
                                component_err(ComponentError::canon(
                                    "async callback WAIT blocked with no ready events",
                                )),
                                false,
                            ));
                        }
                    }
                }
                other => {
                    drop(task_guard);
                    borrow_guard.release();
                    return Err((
                        component_err(ComponentError::canon(format!(
                            "unknown async callback status code {other}"
                        ))),
                        false,
                    ));
                }
            };
            let mut next_out = [Val::I32(0)];
            if let Err(err) = cb_func
                .call(
                    &mut ctx,
                    &[
                        Val::I32(ev_code as i32),
                        Val::I32(waitable as i32),
                        Val::I32(payload as i32),
                    ],
                    &mut next_out,
                )
                .map_err(trap_uncaught_wasm_exception)
            {
                drop(task_guard);
                borrow_guard.release();
                return Err((err, false));
            }
            status = match next_out[0] {
                Val::I32(v) => v as u32,
                _ => 0,
            };
        }
    }

    borrow_guard.release();
    task_guard.finish().map_err(|err| (err, false))
}

/// Drives an async `canon lift`-ed native core function asynchronously on a managed guest fiber
/// (`call_core_func_async_typed`), supporting both stackful and callback-driven async tasks.
#[allow(clippy::too_many_arguments)]
pub(crate) fn invoke_async_lifted_async<'a, T: Send + 'static>(
    store: &'a mut Store<T>,
    core_func: Func,
    callback: Option<Func>,
    func_ty: Arc<ComponentFuncType>,
    result_arc: Option<Arc<ValType>>,
    opts: NativeCanonOptions,
    resources: NativeResources<T>,
    async_state: Arc<Mutex<AsyncStateTable>>,
    pending_io: PendingNativeAsyncIo,
    args: Vec<ComponentVal>,
) -> ComponentCallAsync<'a, Option<ComponentVal>> {
    ComponentCallAsync::new(async move {
        let async_instance_id = opts.async_instance_id;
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
        let expected_res = result_arc.or_else(|| func_ty.result.clone().map(Arc::new));
        let task_guard =
            TaskFrameGuard::enter(Arc::clone(&async_state), async_instance_id, expected_res)?;

        let raw_results = call_core_func_async_typed(&mut *store, core_func, &core_args).await?;
        arg_guard.disarm_transfers();

        if let Some(cb_func) = callback {
            let mut status = match raw_results.first().copied() {
                Some(Val::I32(v)) => v as u32,
                _ => 0,
            };
            let mut steps = 0usize;
            const MAX_CALLBACK_STEPS: usize = 65_536;
            while (status & 0xf) != 0 {
                steps += 1;
                if steps > MAX_CALLBACK_STEPS {
                    arg_guard.release_borrows();
                    return Err(component_err(ComponentError::limit(
                        "async callback loop exceeded step limit",
                    )));
                }
                let code = status & 0xf;
                let set = status >> 4;
                let (ev_code, waitable, payload) = match code {
                    1 => {
                        YieldOnceFuture::new().await;
                        (AsyncEventCode::None.as_u32(), 0u32, 0u32)
                    }
                    2 => {
                        let ev = WaitableSetReadyFuture::new(
                            Arc::clone(&async_state),
                            async_instance_id,
                            set,
                        )
                        .await?;
                        commit_event_side_effects(
                            &mut store.as_context_mut(),
                            async_instance_id,
                            ev,
                            &async_state,
                            &pending_io,
                            resources.table(),
                        )?;
                        (ev.code.as_u32(), ev.waitable, ev.payload)
                    }
                    other => {
                        arg_guard.release_borrows();
                        return Err(component_err(ComponentError::canon(format!(
                            "unknown async callback status code {other}"
                        ))));
                    }
                };
                let next_out = call_core_func_async_typed(
                    &mut *store,
                    cb_func,
                    &[
                        Val::I32(ev_code as i32),
                        Val::I32(waitable as i32),
                        Val::I32(payload as i32),
                    ],
                )
                .await?;
                status = match next_out.first().copied() {
                    Some(Val::I32(v)) => v as u32,
                    _ => 0,
                };
            }
        }

        arg_guard.release_borrows();
        task_guard.finish()
    })
}

// -----------------------------------------------------------------------------
// Component Model Async `canon lower (async)` for `func_async` Host Callbacks
// -----------------------------------------------------------------------------

async fn run_cm_async_lowered_call<'a, T: Send + 'static>(
    caller: Caller<'a, T>,
    core_args: Vec<Val>,
    func_ty: ComponentFuncType,
    runtime_opts: NativeCanonOptions,
    res_handle: NativeResources<T>,
    callback: NativeAsyncHostCallback<T>,
) -> Result<i32> {
    ensure_may_leave(runtime_opts.may_leave.as_ref())?;
    let mut borrow_guard = ActiveCallScope::new(Arc::clone(res_handle.table()));
    let (lifted_args, retptr, lift_transfers) = lift_async_lowered_args_journaled(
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
    let (returned_ctx, result) = callback(async_ctx, lifted_args).await?;
    guard.disarm_transfers();
    guard.release_borrows();
    let mut caller = returned_ctx.into_caller()?;
    lower_async_lowered_result_with_native_resources(
        &mut caller,
        &func_ty,
        &runtime_opts,
        &res_handle,
        retptr,
        result,
    )?;
    Ok(SubtaskState::Returned as i32)
}

#[allow(clippy::too_many_arguments)]
fn wrap_cm_async_sig<T, P>(
    _engine: &Engine,
    store: &mut StoreContextMut<'_, T>,
    func_ty: ComponentFuncType,
    runtime_opts: NativeCanonOptions,
    resources: NativeResources<T>,
    callback: NativeAsyncHostCallback<T>,
    encode_args: fn(P) -> Vec<Val>,
) -> Result<Func>
where
    T: Send + 'static,
    P: WasmParams + Send + 'static,
{
    Ok(Func::wrap_async(&mut *store, move |caller, params: P| {
        let core_args = encode_args(params);
        let ft = func_ty.clone();
        let opts = runtime_opts.clone();
        let res = resources.clone();
        let cb = Arc::clone(&callback);
        Box::new(
            async move { run_cm_async_lowered_call(caller, core_args, ft, opts, res, cb).await },
        )
    }))
}

#[inline]
fn val_i32(v: i32) -> Val {
    Val::I32(v)
}
#[inline]
fn val_i64(v: i64) -> Val {
    Val::I64(v)
}
#[inline]
fn val_f32(v: f32) -> Val {
    Val::F32(v.to_bits())
}
#[inline]
fn val_f64(v: f64) -> Val {
    Val::F64(v.to_bits())
}

macro_rules! cm_async_arm {
    ($engine:expr, $store:expr, $ft:expr, $opts:expr, $res:expr, $cb:expr, (); ) => {
        wrap_cm_async_sig::<T, ()>($engine, $store, $ft, $opts, $res, $cb, |()| Vec::new())
    };
    ($engine:expr, $store:expr, $ft:expr, $opts:expr, $res:expr, $cb:expr, $t0:ty; $f0:ident) => {
        wrap_cm_async_sig::<T, $t0>($engine, $store, $ft, $opts, $res, $cb, |a| vec![$f0(a)])
    };
    ($engine:expr, $store:expr, $ft:expr, $opts:expr, $res:expr, $cb:expr, ($t0:ty, $t1:ty); $f0:ident, $f1:ident) => {
        wrap_cm_async_sig::<T, ($t0, $t1)>($engine, $store, $ft, $opts, $res, $cb, |(a, b)| {
            vec![$f0(a), $f1(b)]
        })
    };
    ($engine:expr, $store:expr, $ft:expr, $opts:expr, $res:expr, $cb:expr, ($t0:ty, $t1:ty, $t2:ty); $f0:ident, $f1:ident, $f2:ident) => {
        wrap_cm_async_sig::<T, ($t0, $t1, $t2)>(
            $engine,
            $store,
            $ft,
            $opts,
            $res,
            $cb,
            |(a, b, c)| vec![$f0(a), $f1(b), $f2(c)],
        )
    };
    ($engine:expr, $store:expr, $ft:expr, $opts:expr, $res:expr, $cb:expr, ($t0:ty, $t1:ty, $t2:ty, $t3:ty); $f0:ident, $f1:ident, $f2:ident, $f3:ident) => {
        wrap_cm_async_sig::<T, ($t0, $t1, $t2, $t3)>(
            $engine,
            $store,
            $ft,
            $opts,
            $res,
            $cb,
            |(a, b, c, d)| vec![$f0(a), $f1(b), $f2(c), $f3(d)],
        )
    };
    ($engine:expr, $store:expr, $ft:expr, $opts:expr, $res:expr, $cb:expr, ($t0:ty, $t1:ty, $t2:ty, $t3:ty, $t4:ty); $f0:ident, $f1:ident, $f2:ident, $f3:ident, $f4:ident) => {
        wrap_cm_async_sig::<T, ($t0, $t1, $t2, $t3, $t4)>(
            $engine,
            $store,
            $ft,
            $opts,
            $res,
            $cb,
            |(a, b, c, d, e)| vec![$f0(a), $f1(b), $f2(c), $f3(d), $f4(e)],
        )
    };
}

/// Builds an [`AsyncCoreLowerer`] for Component Model Async `canon lower (async)` targeting an
/// async host function registered via `func_async` (`(params..., retptr?) -> (i32)`).
pub(crate) fn make_cm_async_core_lowerer<T: Send + 'static>(
    callback: NativeAsyncHostCallback<T>,
) -> AsyncCoreLowerer<T> {
    Arc::new(move |engine, store, func_ty, runtime_opts, resources| {
        lower_cm_async_callback_to_core_func(
            engine,
            store,
            func_ty,
            runtime_opts,
            resources,
            Arc::clone(&callback),
        )
    })
}

fn lower_cm_async_callback_to_core_func<T: Send + 'static>(
    engine: &Engine,
    store: &mut StoreContextMut<'_, T>,
    func_ty: ComponentFuncType,
    runtime_opts: NativeCanonOptions,
    resources: NativeResources<T>,
    callback: NativeAsyncHostCallback<T>,
) -> Result<Func> {
    use CoreValType::{F32, F64, I32, I64};
    let core_sig = core_func_type_for_async_lower(&func_ty);
    match core_sig.params.as_slice() {
        [] => cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (); ),
        [I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, i32; val_i32)
        }
        [I64] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, i64; val_i64)
        }
        [F32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, f32; val_f32)
        }
        [F64] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, f64; val_f64)
        }
        [I32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, i32); val_i32, val_i32)
        }
        [I32, I64] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, i64); val_i32, val_i64)
        }
        [I32, F32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, f32); val_i32, val_f32)
        }
        [I32, F64] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, f64); val_i32, val_f64)
        }
        [I64, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i64, i32); val_i64, val_i32)
        }
        [I64, I64] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i64, i64); val_i64, val_i64)
        }
        [I64, F32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i64, f32); val_i64, val_f32)
        }
        [I64, F64] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i64, f64); val_i64, val_f64)
        }
        [F32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (f32, i32); val_f32, val_i32)
        }
        [F32, I64] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (f32, i64); val_f32, val_i64)
        }
        [F32, F32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (f32, f32); val_f32, val_f32)
        }
        [F32, F64] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (f32, f64); val_f32, val_f64)
        }
        [F64, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (f64, i32); val_f64, val_i32)
        }
        [F64, I64] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (f64, i64); val_f64, val_i64)
        }
        [F64, F32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (f64, f32); val_f64, val_f32)
        }
        [F64, F64] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (f64, f64); val_f64, val_f64)
        }
        [I32, I32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, i32, i32); val_i32, val_i32, val_i32)
        }
        [I32, I32, I64] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, i32, i64); val_i32, val_i32, val_i64)
        }
        [I32, I32, F32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, i32, f32); val_i32, val_i32, val_f32)
        }
        [I32, I32, F64] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, i32, f64); val_i32, val_i32, val_f64)
        }
        [I32, I64, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, i64, i32); val_i32, val_i64, val_i32)
        }
        [I32, I64, I64] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, i64, i64); val_i32, val_i64, val_i64)
        }
        [I32, F32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, f32, i32); val_i32, val_f32, val_i32)
        }
        [I32, F64, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, f64, i32); val_i32, val_f64, val_i32)
        }
        [I64, I32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i64, i32, i32); val_i64, val_i32, val_i32)
        }
        [I64, I32, I64] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i64, i32, i64); val_i64, val_i32, val_i64)
        }
        [I64, I64, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i64, i64, i32); val_i64, val_i64, val_i32)
        }
        [I64, I64, I64] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i64, i64, i64); val_i64, val_i64, val_i64)
        }
        [F32, I32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (f32, i32, i32); val_f32, val_i32, val_i32)
        }
        [F32, F32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (f32, f32, i32); val_f32, val_f32, val_i32)
        }
        [F32, F32, F32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (f32, f32, f32); val_f32, val_f32, val_f32)
        }
        [F64, I32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (f64, i32, i32); val_f64, val_i32, val_i32)
        }
        [F64, F64, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (f64, f64, i32); val_f64, val_f64, val_i32)
        }
        [F64, F64, F64] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (f64, f64, f64); val_f64, val_f64, val_f64)
        }
        [I32, I32, I32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, i32, i32, i32); val_i32, val_i32, val_i32, val_i32)
        }
        [I32, I32, I32, I64] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, i32, i32, i64); val_i32, val_i32, val_i32, val_i64)
        }
        [I32, I32, I64, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, i32, i64, i32); val_i32, val_i32, val_i64, val_i32)
        }
        [I32, I32, I64, I64] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, i32, i64, i64); val_i32, val_i32, val_i64, val_i64)
        }
        [I32, I64, I32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, i64, i32, i32); val_i32, val_i64, val_i32, val_i32)
        }
        [I32, I64, I32, I64] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, i64, i32, i64); val_i32, val_i64, val_i32, val_i64)
        }
        [I32, I64, I64, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, i64, i64, i32); val_i32, val_i64, val_i64, val_i32)
        }
        [I32, I64, I64, I64] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, i64, i64, i64); val_i32, val_i64, val_i64, val_i64)
        }
        [I64, I32, I32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i64, i32, i32, i32); val_i64, val_i32, val_i32, val_i32)
        }
        [I64, I32, I32, I64] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i64, i32, i32, i64); val_i64, val_i32, val_i32, val_i64)
        }
        [I64, I32, I64, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i64, i32, i64, i32); val_i64, val_i32, val_i64, val_i32)
        }
        [I64, I32, I64, I64] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i64, i32, i64, i64); val_i64, val_i32, val_i64, val_i64)
        }
        [I64, I64, I32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i64, i64, i32, i32); val_i64, val_i64, val_i32, val_i32)
        }
        [I64, I64, I32, I64] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i64, i64, i32, i64); val_i64, val_i64, val_i32, val_i64)
        }
        [I64, I64, I64, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i64, i64, i64, i32); val_i64, val_i64, val_i64, val_i32)
        }
        [I64, I64, I64, I64] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i64, i64, i64, i64); val_i64, val_i64, val_i64, val_i64)
        }
        [F32, F32, F32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (f32, f32, f32, i32); val_f32, val_f32, val_f32, val_i32)
        }
        [F32, F32, F32, F32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (f32, f32, f32, f32); val_f32, val_f32, val_f32, val_f32)
        }
        [F64, F64, F64, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (f64, f64, f64, i32); val_f64, val_f64, val_f64, val_i32)
        }
        [F64, F64, F64, F64] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (f64, f64, f64, f64); val_f64, val_f64, val_f64, val_f64)
        }
        [I32, I32, F32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, i32, f32, i32); val_i32, val_i32, val_f32, val_i32)
        }
        [I32, I32, F64, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, i32, f64, i32); val_i32, val_i32, val_f64, val_i32)
        }
        [I32, F32, I32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, f32, i32, i32); val_i32, val_f32, val_i32, val_i32)
        }
        [I32, F64, I32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, f64, i32, i32); val_i32, val_f64, val_i32, val_i32)
        }
        [F32, I32, I32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (f32, i32, i32, i32); val_f32, val_i32, val_i32, val_i32)
        }
        [F64, I32, I32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (f64, i32, i32, i32); val_f64, val_i32, val_i32, val_i32)
        }
        [I32, I32, I32, I32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, i32, i32, i32, i32); val_i32, val_i32, val_i32, val_i32, val_i32)
        }
        [I32, I32, I32, I64, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, i32, i32, i64, i32); val_i32, val_i32, val_i32, val_i64, val_i32)
        }
        [I32, I32, I64, I32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, i32, i64, i32, i32); val_i32, val_i32, val_i64, val_i32, val_i32)
        }
        [I32, I32, I64, I64, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, i32, i64, i64, i32); val_i32, val_i32, val_i64, val_i64, val_i32)
        }
        [I32, I64, I32, I32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, i64, i32, i32, i32); val_i32, val_i64, val_i32, val_i32, val_i32)
        }
        [I32, I64, I32, I64, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, i64, i32, i64, i32); val_i32, val_i64, val_i32, val_i64, val_i32)
        }
        [I32, I64, I64, I32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, i64, i64, i32, i32); val_i32, val_i64, val_i64, val_i32, val_i32)
        }
        [I32, I64, I64, I64, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i32, i64, i64, i64, i32); val_i32, val_i64, val_i64, val_i64, val_i32)
        }
        [I64, I32, I32, I32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i64, i32, i32, i32, i32); val_i64, val_i32, val_i32, val_i32, val_i32)
        }
        [I64, I32, I32, I64, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i64, i32, i32, i64, i32); val_i64, val_i32, val_i32, val_i64, val_i32)
        }
        [I64, I32, I64, I32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i64, i32, i64, i32, i32); val_i64, val_i32, val_i64, val_i32, val_i32)
        }
        [I64, I32, I64, I64, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i64, i32, i64, i64, i32); val_i64, val_i32, val_i64, val_i64, val_i32)
        }
        [I64, I64, I32, I32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i64, i64, i32, i32, i32); val_i64, val_i64, val_i32, val_i32, val_i32)
        }
        [I64, I64, I32, I64, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i64, i64, i32, i64, i32); val_i64, val_i64, val_i32, val_i64, val_i32)
        }
        [I64, I64, I64, I32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i64, i64, i64, i32, i32); val_i64, val_i64, val_i64, val_i32, val_i32)
        }
        [I64, I64, I64, I64, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (i64, i64, i64, i64, i32); val_i64, val_i64, val_i64, val_i64, val_i32)
        }
        [F32, F32, F32, F32, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (f32, f32, f32, f32, i32); val_f32, val_f32, val_f32, val_f32, val_i32)
        }
        [F64, F64, F64, F64, I32] => {
            cm_async_arm!(engine, store, func_ty, runtime_opts, resources, callback, (f64, f64, f64, f64, i32); val_f64, val_f64, val_f64, val_f64, val_i32)
        }
        other => Err(component_err(ComponentError::link(format!(
            "unsupported async canon lower host parameter signature: {other:?}"
        )))),
    }
}

/// Lowers an async `canon lower` call (`(params..., retptr?) -> (i32)` returning
/// `SubtaskState::Returned`) into a native [`Func`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_async_lower<T: 'static>(
    engine: &Engine,
    store: &mut StoreContextMut<'_, T>,
    target: NativeComponentFunc<T>,
    func_ty: ComponentFuncType,
    runtime_opts: NativeCanonOptions,
    resources: &NativeResources<T>,
) -> Result<Func> {
    let core_sig = core_func_type_to_aot(engine, &core_func_type_for_async_lower(&func_ty))?;
    let res_handle = resources.clone();
    Func::try_new(
        &mut *store,
        core_sig,
        move |mut caller, core_args, core_results| {
            ensure_may_leave(runtime_opts.may_leave.as_ref())?;
            let mut borrow_guard = ActiveCallScope::new(Arc::clone(res_handle.table()));
            let (lifted_args, retptr, mut lift_transfers) = lift_async_lowered_args_journaled(
                &caller,
                &func_ty,
                &runtime_opts,
                res_handle.table(),
                borrow_guard.scope_mut(),
                core_args,
            )?;

            let result = match target.call_checked(&mut caller, &res_handle, &lifted_args) {
                Ok(val) => val,
                Err((err, pre_call_failed)) => {
                    borrow_guard.release();
                    if pre_call_failed {
                        lift_transfers.rollback(res_handle.table());
                    }
                    return Err(err);
                }
            };
            borrow_guard.release();

            lower_async_lowered_result_with_native_resources(
                &mut caller,
                &func_ty,
                &runtime_opts,
                &res_handle,
                retptr,
                result,
            )?;

            if let Some(slot) = core_results.first_mut() {
                *slot = Val::I32(SubtaskState::Returned as i32);
            }
            Ok(())
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn resolve_async_builtin_opts<T>(
    engine: &Engine,
    instance_id: u64,
    async_instance_id: u64,
    may_leave: &Arc<AtomicBool>,
    context: &str,
    options: &[CanonOpt],
    allow_realloc: bool,
    allow_async: bool,
    core_memories: &[Memory],
    core_funcs: &[Func],
    store: &StoreContextMut<'_, T>,
    resources: &NativeResources<T>,
    async_state: &Arc<Mutex<AsyncStateTable>>,
    limits: ComponentLimits,
) -> Result<NativeCanonOptions> {
    let validated = validate_async_builtin_options(
        context,
        options,
        allow_realloc,
        allow_async,
        core_memories.len(),
        core_funcs.len(),
    )
    .map_err(component_err)?;
    let memory = match validated.memory {
        Some(m) => {
            let mem = core_memories[m as usize];
            ensure_memory32(store, mem)
                .map_err(|e| component_err(ComponentError::validation(e.to_string())))?;
            Some(mem)
        }
        None => None,
    };
    let realloc = match validated.realloc {
        Some(f) => {
            let rf = core_funcs[f as usize];
            validate_realloc_func(engine, store, rf)?;
            Some(rf)
        }
        None => None,
    };
    Ok(NativeCanonOptions {
        encoding: validated.encoding,
        memory,
        realloc,
        post_return: None,
        limits,
        target_instance_id: Some(instance_id),
        resource_owners: Some(Arc::clone(resources.defining_instances())),
        may_leave: Some(Arc::clone(may_leave)),
        async_state: Some(Arc::clone(async_state)),
        async_instance_id,
    })
}

/// Evaluates any Component Model Async (`0.3` preview) canonical built-in and produces the
/// corresponding native AOT host [`Func`].
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) fn eval_async_builtin<T: 'static>(
    engine: &Engine,
    instance_id: u64,
    async_instance_id: u64,
    may_leave: &Arc<AtomicBool>,
    canon: &CanonFunc,
    core_memories: &[Memory],
    core_funcs: &[Func],
    resolve_valtype_fn: &dyn Fn(wtime_component::RawValType) -> Result<Arc<ValType>>,
    expect_stream_elem: &dyn Fn(u32) -> Result<Option<Arc<ValType>>>,
    expect_future_elem: &dyn Fn(u32) -> Result<Option<Arc<ValType>>>,
    store: &mut StoreContextMut<'_, T>,
    resources: &NativeResources<T>,
    async_state: &Arc<Mutex<AsyncStateTable>>,
    pending_io: &PendingNativeAsyncIo,
    waitable_wait_lowerer: Option<&WaitableWaitLowerer<T>>,
    limits: ComponentLimits,
) -> Result<Func> {
    let async_handle = Arc::clone(async_state);
    let may_leave_flag = Arc::clone(may_leave);
    match canon {
        CanonFunc::TaskReturn {
            result,
            named_results,
            options,
        } => {
            let res_ty: Option<Arc<ValType>> = if let Some(vt) = result {
                Some(resolve_valtype_fn(*vt)?)
            } else if named_results.is_empty() {
                None
            } else if named_results.len() == 1 {
                Some(resolve_valtype_fn(named_results[0].1)?)
            } else {
                let mut fields = Vec::with_capacity(named_results.len());
                for (name, vt) in named_results {
                    fields.push((name.clone(), (*resolve_valtype_fn(*vt)?).clone()));
                }
                Some(Arc::new(ValType::Record(fields)))
            };
            let runtime_opts = resolve_async_builtin_opts(
                engine,
                instance_id,
                async_instance_id,
                may_leave,
                "canon task.return",
                options,
                false,
                false,
                core_memories,
                core_funcs,
                store,
                resources,
                async_state,
                limits,
            )?;
            let (core_ft, is_indirect) = match res_ty.as_deref() {
                None => (CoreFuncType::new(Vec::new(), Vec::new()), false),
                Some(ty) => {
                    let flat = flat_types(ty);
                    if flat.len() > MAX_FLAT_PARAMS {
                        (CoreFuncType::new(vec![CoreValType::I32], Vec::new()), true)
                    } else {
                        (CoreFuncType::new(flat, Vec::new()), false)
                    }
                }
            };
            let core_sig = core_func_type_to_aot(engine, &core_ft)?;
            let res_handle = resources.clone();
            Func::try_new(&mut *store, core_sig, move |caller, args, _results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let mut borrow_scope = CallBorrowScope::new();
                let mut transfers = OwnTransferJournal::default();
                let lifted_res: Result<Option<ComponentVal>> = match res_ty.as_deref() {
                    None => Ok(None),
                    Some(ty) => {
                        if is_indirect {
                            expect_i32_arg(args, 0, "canon task.return").and_then(|raw| {
                                load_from_memory_journaled(
                                    &caller,
                                    &runtime_opts,
                                    res_handle.table(),
                                    &mut borrow_scope,
                                    &mut transfers,
                                    raw as u32,
                                    ty,
                                )
                                .map(Some)
                            })
                        } else {
                            let mut cursor = FlatCursor::new(args);
                            lift_flat_journaled(
                                &caller,
                                &runtime_opts,
                                res_handle.table(),
                                &mut borrow_scope,
                                &mut transfers,
                                ty,
                                &mut cursor,
                            )
                            .and_then(|v| {
                                cursor.ensure_empty()?;
                                Ok(Some(v))
                            })
                        }
                    }
                };
                release_temp_borrows(res_handle.table(), &mut borrow_scope);
                let lifted = match lifted_res {
                    Ok(v) => v,
                    Err(e) => {
                        transfers.rollback(res_handle.table());
                        return Err(e);
                    }
                };
                let delivery = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .task_return_in(async_instance_id, res_ty.as_deref(), lifted)
                    .map_err(component_err);
                if let Err(e) = delivery {
                    transfers.rollback(res_handle.table());
                    return Err(e);
                }
                transfers.commit();
                Ok(())
            })
        }
        CanonFunc::TaskCancel => {
            let sig = core_func_type_to_aot(engine, &CoreFuncType::new(vec![], vec![]))?;
            Func::try_new(&mut *store, sig, move |_caller, _args, _results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .task_cancel_in(async_instance_id)
                    .map_err(component_err)?;
                Ok(())
            })
        }
        CanonFunc::ContextGet { ty, slot } => {
            if *ty != CoreValType::I32 {
                return Err(component_err(ComponentError::validation(format!(
                    "context.get only supports i32 in Component Model Async 0.3, got {ty:?}"
                ))));
            }
            let slot = *slot;
            let sig =
                core_func_type_to_aot(engine, &CoreFuncType::new(vec![], vec![CoreValType::I32]))?;
            Func::try_new(&mut *store, sig, move |_caller, _args, results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let v = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .context_get_in(async_instance_id, slot)
                    .map_err(component_err)?;
                results[0] = Val::I32(v as i32);
                Ok(())
            })
        }
        CanonFunc::ContextSet { ty, slot } => {
            if *ty != CoreValType::I32 {
                return Err(component_err(ComponentError::validation(format!(
                    "context.set only supports i32 in Component Model Async 0.3, got {ty:?}"
                ))));
            }
            let slot = *slot;
            let sig =
                core_func_type_to_aot(engine, &CoreFuncType::new(vec![CoreValType::I32], vec![]))?;
            Func::try_new(&mut *store, sig, move |_caller, args, _results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let val = expect_i32_arg(args, 0, "canon context.set")? as u32;
                async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .context_set_in(async_instance_id, slot, val)
                    .map_err(component_err)?;
                Ok(())
            })
        }
        CanonFunc::ThreadYield => {
            let sig =
                core_func_type_to_aot(engine, &CoreFuncType::new(vec![], vec![CoreValType::I32]))?;
            Func::try_new(&mut *store, sig, move |_caller, _args, results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                results[0] = Val::I32(0);
                Ok(())
            })
        }
        CanonFunc::BackpressureInc => {
            let sig = core_func_type_to_aot(engine, &CoreFuncType::new(vec![], vec![]))?;
            Func::try_new(&mut *store, sig, move |_caller, _args, _results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .backpressure_inc_in(async_instance_id)
                    .map_err(component_err)?;
                Ok(())
            })
        }
        CanonFunc::BackpressureDec => {
            let sig = core_func_type_to_aot(engine, &CoreFuncType::new(vec![], vec![]))?;
            Func::try_new(&mut *store, sig, move |_caller, _args, _results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .backpressure_dec_in(async_instance_id)
                    .map_err(component_err)?;
                Ok(())
            })
        }
        CanonFunc::WaitableSetNew => {
            let sig =
                core_func_type_to_aot(engine, &CoreFuncType::new(vec![], vec![CoreValType::I32]))?;
            Func::try_new(&mut *store, sig, move |_caller, _args, results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let handle = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .waitable_set_new_in(async_instance_id)
                    .map_err(component_err)?;
                results[0] = Val::I32(handle as i32);
                Ok(())
            })
        }
        CanonFunc::WaitableSetWait { memory } => {
            let mem = *core_memories.get(*memory as usize).ok_or_else(|| {
                component_err(ComponentError::validation(format!(
                    "waitable-set memory index {memory} out of bounds"
                )))
            })?;
            ensure_memory32(&*store, mem)
                .map_err(|e| component_err(ComponentError::validation(e.to_string())))?;
            if let Some(lowerer) = waitable_wait_lowerer {
                return lowerer(
                    engine,
                    store,
                    async_instance_id,
                    mem,
                    may_leave_flag,
                    async_handle,
                    pending_io.clone(),
                    resources.clone(),
                );
            }
            let pending_io = pending_io.clone();
            let res_handle = resources.clone();
            let sig = core_func_type_to_aot(
                engine,
                &CoreFuncType::new(
                    vec![CoreValType::I32, CoreValType::I32],
                    vec![CoreValType::I32],
                ),
            )?;
            Func::try_new(&mut *store, sig, move |mut caller, args, results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let set = expect_i32_arg(args, 0, "canon waitable-set.wait")? as u32;
                let payload_ptr = expect_i32_arg(args, 1, "canon waitable-set.wait")? as u32;
                check_aligned_range(&caller, mem, payload_ptr, 4, 8)?;
                let ev = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .waitable_set_poll_in(async_instance_id, set)
                    .map_err(component_err)?;
                match ev {
                    Some(event) => {
                        commit_event_side_effects(
                            &mut caller.as_context_mut(),
                            async_instance_id,
                            event,
                            &async_handle,
                            &pending_io,
                            res_handle.table(),
                        )?;
                        let mut buf = [0u8; 8];
                        buf[0..4].copy_from_slice(&event.waitable.to_le_bytes());
                        buf[4..8].copy_from_slice(&event.payload.to_le_bytes());
                        write_bytes(&mut caller, mem, payload_ptr, &buf)?;
                        results[0] = Val::I32(event.code.as_u32() as i32);
                        Ok(())
                    }
                    None => Err(component_err(ComponentError::canon(
                        "waitable-set.wait blocked with no ready events",
                    ))),
                }
            })
        }
        CanonFunc::WaitableSetPoll { memory } => {
            let mem = *core_memories.get(*memory as usize).ok_or_else(|| {
                component_err(ComponentError::validation(format!(
                    "waitable-set memory index {memory} out of bounds"
                )))
            })?;
            ensure_memory32(&*store, mem)
                .map_err(|e| component_err(ComponentError::validation(e.to_string())))?;
            let pending_io = pending_io.clone();
            let res_handle = resources.clone();
            let sig = core_func_type_to_aot(
                engine,
                &CoreFuncType::new(
                    vec![CoreValType::I32, CoreValType::I32],
                    vec![CoreValType::I32],
                ),
            )?;
            Func::try_new(&mut *store, sig, move |mut caller, args, results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let set = expect_i32_arg(args, 0, "canon waitable-set.poll")? as u32;
                let payload_ptr = expect_i32_arg(args, 1, "canon waitable-set.poll")? as u32;
                check_aligned_range(&caller, mem, payload_ptr, 4, 8)?;
                let ev = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .waitable_set_poll_in(async_instance_id, set)
                    .map_err(component_err)?;
                match ev {
                    Some(event) => {
                        commit_event_side_effects(
                            &mut caller.as_context_mut(),
                            async_instance_id,
                            event,
                            &async_handle,
                            &pending_io,
                            res_handle.table(),
                        )?;
                        let mut buf = [0u8; 8];
                        buf[0..4].copy_from_slice(&event.waitable.to_le_bytes());
                        buf[4..8].copy_from_slice(&event.payload.to_le_bytes());
                        write_bytes(&mut caller, mem, payload_ptr, &buf)?;
                        results[0] = Val::I32(event.code.as_u32() as i32);
                        Ok(())
                    }
                    None => {
                        write_bytes(&mut caller, mem, payload_ptr, &[0u8; 8])?;
                        results[0] = Val::I32(AsyncEventCode::None.as_u32() as i32);
                        Ok(())
                    }
                }
            })
        }
        CanonFunc::WaitableSetDrop => {
            let sig =
                core_func_type_to_aot(engine, &CoreFuncType::new(vec![CoreValType::I32], vec![]))?;
            Func::try_new(&mut *store, sig, move |_caller, args, _results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let set = expect_i32_arg(args, 0, "canon waitable-set.drop")? as u32;
                async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .waitable_set_drop_in(async_instance_id, set)
                    .map_err(component_err)?;
                Ok(())
            })
        }
        CanonFunc::WaitableJoin => {
            let sig = core_func_type_to_aot(
                engine,
                &CoreFuncType::new(vec![CoreValType::I32, CoreValType::I32], vec![]),
            )?;
            Func::try_new(&mut *store, sig, move |_caller, args, _results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let waitable = expect_i32_arg(args, 0, "canon waitable.join")? as u32;
                let set = expect_i32_arg(args, 1, "canon waitable.join")? as u32;
                async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .waitable_join_in(async_instance_id, waitable, set)
                    .map_err(component_err)?;
                Ok(())
            })
        }
        CanonFunc::SubtaskDrop => {
            let sig =
                core_func_type_to_aot(engine, &CoreFuncType::new(vec![CoreValType::I32], vec![]))?;
            Func::try_new(&mut *store, sig, move |_caller, args, _results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let subtask = expect_i32_arg(args, 0, "canon subtask.drop")? as u32;
                async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .subtask_drop_in(async_instance_id, subtask)
                    .map_err(component_err)?;
                Ok(())
            })
        }
        CanonFunc::SubtaskCancel { .. } => {
            let sig = core_func_type_to_aot(
                engine,
                &CoreFuncType::new(vec![CoreValType::I32], vec![CoreValType::I32]),
            )?;
            Func::try_new(&mut *store, sig, move |_caller, args, results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let subtask = expect_i32_arg(args, 0, "canon subtask.cancel")? as u32;
                let code = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .subtask_cancel_in(async_instance_id, subtask)
                    .map_err(component_err)?;
                results[0] = Val::I32(code as i32);
                Ok(())
            })
        }
        CanonFunc::StreamNew { ty } => {
            let elem_ty = expect_stream_elem(*ty)?;
            let sig =
                core_func_type_to_aot(engine, &CoreFuncType::new(vec![], vec![CoreValType::I64]))?;
            Func::try_new(&mut *store, sig, move |_caller, _args, results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let (r, w) = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .stream_new_arc_in(async_instance_id, elem_ty.clone())
                    .map_err(component_err)?;
                results[0] = Val::I64(pack_handle_pair(r, w) as i64);
                Ok(())
            })
        }
        CanonFunc::StreamRead { ty, options } => {
            let elem_ty = expect_stream_elem(*ty)?;
            let runtime_opts = resolve_async_builtin_opts(
                engine,
                instance_id,
                async_instance_id,
                may_leave,
                "canon stream.read",
                options,
                true,
                true,
                core_memories,
                core_funcs,
                store,
                resources,
                async_state,
                limits,
            )?;
            let elem_layout = match &elem_ty {
                Some(ety) => Some((alignment(ety), byte_size(ety).map_err(component_err)?)),
                None => None,
            };
            let res_handle = resources.clone();
            let pending_io = pending_io.clone();
            let sig = core_func_type_to_aot(
                engine,
                &CoreFuncType::new(
                    vec![CoreValType::I32, CoreValType::I32, CoreValType::I32],
                    vec![CoreValType::I32],
                ),
            )?;
            Func::try_new(&mut *store, sig, move |mut caller, args, results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let handle = expect_i32_arg(args, 0, "canon stream.read")? as u32;
                let ptr = expect_i32_arg(args, 1, "canon stream.read")? as u32;
                let count = expect_i32_arg(args, 2, "canon stream.read")? as u32;
                if (count as usize) > runtime_opts.limits.max_list_elements {
                    return Err(component_err(ComponentError::limit(format!(
                        "stream.read count {count} exceeds limit {}",
                        runtime_opts.limits.max_list_elements
                    ))));
                }
                if matches!(elem_ty.as_deref(), Some(ValType::U8)) {
                    let mem = check_aligned_range_opts(&caller, &runtime_opts, ptr, 1, count)?;
                    let (code, bytes) = async_handle
                        .lock()
                        .map_err(|_| {
                            component_err(ComponentError::resource("async state lock poisoned"))
                        })?
                        .stream_read_bytes_in(async_instance_id, handle, count as usize)
                        .map_err(component_err)?;
                    if code == AsyncResultCode::BLOCKED {
                        pending_io.insert_read(
                            async_instance_id,
                            handle,
                            PendingReadTarget {
                                ptr,
                                elem_ty: elem_ty.clone(),
                                opts: runtime_opts.clone(),
                            },
                        );
                    } else if !bytes.is_empty() {
                        mem.write(&mut caller.as_context_mut(), ptr as usize, &bytes)
                            .map_err(|e| {
                                component_err(ComponentError::canon(format!(
                                    "stream.read memory write failed: {e}"
                                )))
                            })?;
                    }
                    results[0] = Val::I32(code as i32);
                    return Ok(());
                }
                if let Some((elem_align, elem_size)) = elem_layout {
                    let total_bytes = count.checked_mul(elem_size).ok_or_else(|| {
                        component_err(ComponentError::canon("stream.read buffer size overflow"))
                    })?;
                    check_aligned_range_opts(&caller, &runtime_opts, ptr, elem_align, total_bytes)?;
                }
                let (code, items) = {
                    let mut guard = async_handle.lock().map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?;
                    guard
                        .stream_read_in(
                            async_instance_id,
                            handle,
                            Some(elem_ty.as_deref()),
                            count as usize,
                        )
                        .map_err(component_err)?
                };
                if code == AsyncResultCode::BLOCKED {
                    pending_io.insert_read(
                        async_instance_id,
                        handle,
                        PendingReadTarget {
                            ptr,
                            elem_ty: elem_ty.clone(),
                            opts: runtime_opts.clone(),
                        },
                    );
                } else if let Some(ety) = &elem_ty
                    && !items.is_empty()
                {
                    store_stream_items(
                        &mut caller.as_context_mut(),
                        &runtime_opts,
                        res_handle.table(),
                        ptr,
                        ety,
                        &items,
                    )?;
                }
                results[0] = Val::I32(code as i32);
                Ok(())
            })
        }
        CanonFunc::StreamWrite { ty, options } => {
            let elem_ty = expect_stream_elem(*ty)?;
            let runtime_opts = resolve_async_builtin_opts(
                engine,
                instance_id,
                async_instance_id,
                may_leave,
                "canon stream.write",
                options,
                false,
                true,
                core_memories,
                core_funcs,
                store,
                resources,
                async_state,
                limits,
            )?;
            let elem_layout = match &elem_ty {
                Some(ety) => Some((alignment(ety), byte_size(ety).map_err(component_err)?)),
                None => None,
            };
            let res_handle = resources.clone();
            let pending_io = pending_io.clone();
            let sig = core_func_type_to_aot(
                engine,
                &CoreFuncType::new(
                    vec![CoreValType::I32, CoreValType::I32, CoreValType::I32],
                    vec![CoreValType::I32],
                ),
            )?;
            Func::try_new(&mut *store, sig, move |caller, args, results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let handle = expect_i32_arg(args, 0, "canon stream.write")? as u32;
                let ptr = expect_i32_arg(args, 1, "canon stream.write")? as u32;
                let count = expect_i32_arg(args, 2, "canon stream.write")? as u32;
                if (count as usize) > runtime_opts.limits.max_list_elements {
                    return Err(component_err(ComponentError::limit(format!(
                        "stream.write count {count} exceeds limit {}",
                        runtime_opts.limits.max_list_elements
                    ))));
                }
                if matches!(elem_ty.as_deref(), Some(ValType::U8)) {
                    let mem = check_aligned_range_opts(&caller, &runtime_opts, ptr, 1, count)?;
                    let len = count as usize;
                    let mut stack_buf = [0u8; 4096];
                    let mut heap_buf = Vec::new();
                    let slice: &[u8] = if len == 0 {
                        &[]
                    } else if len <= stack_buf.len() {
                        let dst = &mut stack_buf[..len];
                        mem.read(&caller, ptr as usize, dst).map_err(|e| {
                            component_err(ComponentError::canon(format!(
                                "stream.write memory read failed: {e}"
                            )))
                        })?;
                        dst
                    } else {
                        heap_buf.resize(len, 0);
                        mem.read(&caller, ptr as usize, &mut heap_buf)
                            .map_err(|e| {
                                component_err(ComponentError::canon(format!(
                                    "stream.write memory read failed: {e}"
                                )))
                            })?;
                        &heap_buf
                    };
                    let code = async_handle
                        .lock()
                        .map_err(|_| {
                            component_err(ComponentError::resource("async state lock poisoned"))
                        })?
                        .stream_write_bytes_in(async_instance_id, handle, slice)
                        .map_err(component_err)?;
                    results[0] = Val::I32(code as i32);
                    return Ok(());
                }
                if let Some((elem_align, elem_size)) = elem_layout {
                    let total_bytes = count.checked_mul(elem_size).ok_or_else(|| {
                        component_err(ComponentError::canon("stream.write buffer size overflow"))
                    })?;
                    check_aligned_range_opts(&caller, &runtime_opts, ptr, elem_align, total_bytes)?;
                }
                let plan = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .stream_write_plan_in(
                        async_instance_id,
                        handle,
                        Some(elem_ty.as_deref()),
                        count as usize,
                    )
                    .map_err(component_err)?;
                let lift_count = match plan {
                    StreamWritePlan::Dropped => {
                        results[0] = Val::I32(AsyncResultCode::DROPPED as i32);
                        return Ok(());
                    }
                    StreamWritePlan::Immediate(n) | StreamWritePlan::Block(n) => n,
                };

                let mut journal = OwnTransferJournal::default();
                let items = match &elem_ty {
                    Some(ety) => {
                        let elem_size = byte_size(ety).map_err(component_err)?;
                        let mut temp_scope = CallBorrowScope::new();
                        let mut out = Vec::with_capacity(lift_count);
                        let mut lift_err = None;
                        for i in 0..lift_count {
                            let elem_ptr = match checked_elem_ptr(ptr, i as u32, elem_size) {
                                Ok(p) => p,
                                Err(e) => {
                                    lift_err = Some(e);
                                    break;
                                }
                            };
                            match load_from_memory_journaled(
                                &caller,
                                &runtime_opts,
                                res_handle.table(),
                                &mut temp_scope,
                                &mut journal,
                                elem_ptr,
                                ety,
                            ) {
                                Ok(v) => out.push(v),
                                Err(e) => {
                                    lift_err = Some(e);
                                    break;
                                }
                            }
                        }
                        release_temp_borrows(res_handle.table(), &mut temp_scope);
                        if let Some(e) = lift_err {
                            journal.rollback(res_handle.table());
                            return Err(e);
                        }
                        out
                    }
                    None => vec![ComponentVal::Bool(false); lift_count],
                };
                let write_res = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .stream_write_in(async_instance_id, handle, Some(elem_ty.as_deref()), items)
                    .map_err(component_err);
                let code = match write_res {
                    Ok(c) => c,
                    Err(e) => {
                        journal.rollback(res_handle.table());
                        return Err(e);
                    }
                };
                if code == AsyncResultCode::BLOCKED {
                    if !journal.is_empty() {
                        pending_io.insert_write(async_instance_id, handle, journal);
                    }
                } else if AsyncResultCode::status(code) == AsyncResultCode::DROPPED
                    && AsyncResultCode::count(code) == 0
                {
                    journal.rollback(res_handle.table());
                } else {
                    journal.commit();
                }
                results[0] = Val::I32(code as i32);
                Ok(())
            })
        }
        CanonFunc::StreamCancelRead { ty, .. } => {
            let elem_ty = expect_stream_elem(*ty)?;
            let pending_io = pending_io.clone();
            let res_handle = resources.clone();
            let sig = core_func_type_to_aot(
                engine,
                &CoreFuncType::new(vec![CoreValType::I32], vec![CoreValType::I32]),
            )?;
            Func::try_new(&mut *store, sig, move |mut caller, args, results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let handle = expect_i32_arg(args, 0, "canon stream.cancel-read")? as u32;
                let (code, delivered) = {
                    let mut guard = async_handle.lock().map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?;
                    let code = guard
                        .stream_cancel_read_in(async_instance_id, handle, Some(elem_ty.as_deref()))
                        .map_err(component_err)?;
                    let delivered = if AsyncResultCode::count(code) > 0 {
                        guard
                            .stream_take_delivered_in(async_instance_id, handle)
                            .map_err(component_err)?
                    } else {
                        Vec::new()
                    };
                    (code, delivered)
                };
                let target = pending_io.remove_read(async_instance_id, handle);
                if !delivered.is_empty()
                    && let Some(target) = target
                    && let Some(ety) = &target.elem_ty
                {
                    store_stream_items(
                        &mut caller.as_context_mut(),
                        &target.opts,
                        res_handle.table(),
                        target.ptr,
                        ety,
                        &delivered,
                    )?;
                }
                results[0] = Val::I32(code as i32);
                Ok(())
            })
        }
        CanonFunc::StreamCancelWrite { ty, .. } => {
            let elem_ty = expect_stream_elem(*ty)?;
            let pending_io = pending_io.clone();
            let res_handle = resources.clone();
            let sig = core_func_type_to_aot(
                engine,
                &CoreFuncType::new(vec![CoreValType::I32], vec![CoreValType::I32]),
            )?;
            Func::try_new(&mut *store, sig, move |_caller, args, results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let handle = expect_i32_arg(args, 0, "canon stream.cancel-write")? as u32;
                let code = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .stream_cancel_write_in(async_instance_id, handle, Some(elem_ty.as_deref()))
                    .map_err(component_err)?;
                if let Some(mut journal) = pending_io.remove_write(async_instance_id, handle) {
                    if AsyncResultCode::count(code) == 0 {
                        journal.rollback(res_handle.table());
                    } else {
                        journal.commit();
                    }
                }
                results[0] = Val::I32(code as i32);
                Ok(())
            })
        }
        CanonFunc::StreamDropReadable { ty } => {
            let elem_ty = expect_stream_elem(*ty)?;
            let pending_io = pending_io.clone();
            let sig =
                core_func_type_to_aot(engine, &CoreFuncType::new(vec![CoreValType::I32], vec![]))?;
            Func::try_new(&mut *store, sig, move |_caller, args, _results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let handle = expect_i32_arg(args, 0, "canon stream.drop-readable")? as u32;
                async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .stream_drop_readable_in(async_instance_id, handle, Some(elem_ty.as_deref()))
                    .map_err(component_err)?;
                let _ = pending_io.remove_read(async_instance_id, handle);
                Ok(())
            })
        }
        CanonFunc::StreamDropWritable { ty } => {
            let elem_ty = expect_stream_elem(*ty)?;
            let pending_io = pending_io.clone();
            let res_handle = resources.clone();
            let sig =
                core_func_type_to_aot(engine, &CoreFuncType::new(vec![CoreValType::I32], vec![]))?;
            Func::try_new(&mut *store, sig, move |_caller, args, _results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let handle = expect_i32_arg(args, 0, "canon stream.drop-writable")? as u32;
                async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .stream_drop_writable_in(async_instance_id, handle, Some(elem_ty.as_deref()))
                    .map_err(component_err)?;
                if let Some(mut journal) = pending_io.remove_write(async_instance_id, handle) {
                    journal.rollback(res_handle.table());
                }
                Ok(())
            })
        }
        CanonFunc::FutureNew { ty } => {
            let elem_ty = expect_future_elem(*ty)?;
            let sig =
                core_func_type_to_aot(engine, &CoreFuncType::new(vec![], vec![CoreValType::I64]))?;
            Func::try_new(&mut *store, sig, move |_caller, _args, results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let (r, w) = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .future_new_arc_in(async_instance_id, elem_ty.clone())
                    .map_err(component_err)?;
                results[0] = Val::I64(pack_handle_pair(r, w) as i64);
                Ok(())
            })
        }
        CanonFunc::FutureRead { ty, options } => {
            let elem_ty = expect_future_elem(*ty)?;
            let runtime_opts = resolve_async_builtin_opts(
                engine,
                instance_id,
                async_instance_id,
                may_leave,
                "canon future.read",
                options,
                true,
                true,
                core_memories,
                core_funcs,
                store,
                resources,
                async_state,
                limits,
            )?;
            let elem_layout = match &elem_ty {
                Some(ety) => Some((alignment(ety), byte_size(ety).map_err(component_err)?)),
                None => None,
            };
            let res_handle = resources.clone();
            let pending_io = pending_io.clone();
            let sig = core_func_type_to_aot(
                engine,
                &CoreFuncType::new(
                    vec![CoreValType::I32, CoreValType::I32],
                    vec![CoreValType::I32],
                ),
            )?;
            Func::try_new(&mut *store, sig, move |mut caller, args, results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let handle = expect_i32_arg(args, 0, "canon future.read")? as u32;
                let ptr = expect_i32_arg(args, 1, "canon future.read")? as u32;
                if let Some((align, size)) = elem_layout {
                    check_aligned_range_opts(&caller, &runtime_opts, ptr, align, size)?;
                }
                let (code, value) = {
                    let mut guard = async_handle.lock().map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?;
                    guard
                        .future_read_in(async_instance_id, handle, Some(elem_ty.as_deref()))
                        .map_err(component_err)?
                };
                if code == AsyncResultCode::BLOCKED {
                    pending_io.insert_read(
                        async_instance_id,
                        handle,
                        PendingReadTarget {
                            ptr,
                            elem_ty: elem_ty.clone(),
                            opts: runtime_opts.clone(),
                        },
                    );
                } else if code == AsyncResultCode::COMPLETED
                    && let (Some(ety), Some(val)) = (&elem_ty, value)
                {
                    let mut temp_scope = CallBorrowScope::new();
                    let res = store_to_memory(
                        &mut caller,
                        &runtime_opts,
                        res_handle.table(),
                        &mut temp_scope,
                        ptr,
                        ety,
                        &val,
                    );
                    release_temp_borrows(res_handle.table(), &mut temp_scope);
                    res?;
                }
                results[0] = Val::I32(code as i32);
                Ok(())
            })
        }
        CanonFunc::FutureWrite { ty, options } => {
            let elem_ty = expect_future_elem(*ty)?;
            let runtime_opts = resolve_async_builtin_opts(
                engine,
                instance_id,
                async_instance_id,
                may_leave,
                "canon future.write",
                options,
                false,
                true,
                core_memories,
                core_funcs,
                store,
                resources,
                async_state,
                limits,
            )?;
            let elem_layout = match &elem_ty {
                Some(ety) => Some((alignment(ety), byte_size(ety).map_err(component_err)?)),
                None => None,
            };
            let res_handle = resources.clone();
            let pending_io = pending_io.clone();
            let sig = core_func_type_to_aot(
                engine,
                &CoreFuncType::new(
                    vec![CoreValType::I32, CoreValType::I32],
                    vec![CoreValType::I32],
                ),
            )?;
            Func::try_new(&mut *store, sig, move |caller, args, results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let handle = expect_i32_arg(args, 0, "canon future.write")? as u32;
                let ptr = expect_i32_arg(args, 1, "canon future.write")? as u32;
                if let Some((align, size)) = elem_layout {
                    check_aligned_range_opts(&caller, &runtime_opts, ptr, align, size)?;
                }
                let plan = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .future_write_plan_in(async_instance_id, handle, Some(elem_ty.as_deref()))
                    .map_err(component_err)?;
                if plan == FutureWritePlan::Dropped {
                    results[0] = Val::I32(AsyncResultCode::DROPPED as i32);
                    return Ok(());
                }
                let mut journal = OwnTransferJournal::default();
                let val = match &elem_ty {
                    Some(ety) => {
                        let mut temp_scope = CallBorrowScope::new();
                        let loaded = load_from_memory_journaled(
                            &caller,
                            &runtime_opts,
                            res_handle.table(),
                            &mut temp_scope,
                            &mut journal,
                            ptr,
                            ety,
                        );
                        release_temp_borrows(res_handle.table(), &mut temp_scope);
                        match loaded {
                            Ok(v) => Some(v),
                            Err(e) => {
                                journal.rollback(res_handle.table());
                                return Err(e);
                            }
                        }
                    }
                    None => None,
                };
                let write_res = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .future_write_in(async_instance_id, handle, Some(elem_ty.as_deref()), val)
                    .map_err(component_err);
                let code = match write_res {
                    Ok(c) => c,
                    Err(e) => {
                        journal.rollback(res_handle.table());
                        return Err(e);
                    }
                };
                if code == AsyncResultCode::BLOCKED {
                    if !journal.is_empty() {
                        pending_io.insert_write(async_instance_id, handle, journal);
                    }
                } else if code == AsyncResultCode::DROPPED {
                    journal.rollback(res_handle.table());
                } else {
                    journal.commit();
                }
                results[0] = Val::I32(code as i32);
                Ok(())
            })
        }
        CanonFunc::FutureCancelRead { ty, .. } => {
            let elem_ty = expect_future_elem(*ty)?;
            let pending_io = pending_io.clone();
            let res_handle = resources.clone();
            let sig = core_func_type_to_aot(
                engine,
                &CoreFuncType::new(vec![CoreValType::I32], vec![CoreValType::I32]),
            )?;
            Func::try_new(&mut *store, sig, move |mut caller, args, results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let handle = expect_i32_arg(args, 0, "canon future.cancel-read")? as u32;
                let (code, delivered) = {
                    let mut guard = async_handle.lock().map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?;
                    let code = guard
                        .future_cancel_read_in(async_instance_id, handle, Some(elem_ty.as_deref()))
                        .map_err(component_err)?;
                    let delivered = if code == AsyncResultCode::COMPLETED {
                        guard
                            .future_take_delivered_in(async_instance_id, handle)
                            .map_err(component_err)?
                    } else {
                        None
                    };
                    (code, delivered)
                };
                let target = pending_io.remove_read(async_instance_id, handle);
                if code == AsyncResultCode::COMPLETED
                    && let Some(target) = target
                    && let (Some(ety), Some(val)) = (&target.elem_ty, delivered)
                {
                    let mut temp_scope = CallBorrowScope::new();
                    let res = store_to_memory(
                        &mut caller,
                        &target.opts,
                        res_handle.table(),
                        &mut temp_scope,
                        target.ptr,
                        ety,
                        &val,
                    );
                    release_temp_borrows(res_handle.table(), &mut temp_scope);
                    res?;
                }
                results[0] = Val::I32(code as i32);
                Ok(())
            })
        }
        CanonFunc::FutureCancelWrite { ty, .. } => {
            let elem_ty = expect_future_elem(*ty)?;
            let pending_io = pending_io.clone();
            let res_handle = resources.clone();
            let sig = core_func_type_to_aot(
                engine,
                &CoreFuncType::new(vec![CoreValType::I32], vec![CoreValType::I32]),
            )?;
            Func::try_new(&mut *store, sig, move |_caller, args, results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let handle = expect_i32_arg(args, 0, "canon future.cancel-write")? as u32;
                let code = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .future_cancel_write_in(async_instance_id, handle, Some(elem_ty.as_deref()))
                    .map_err(component_err)?;
                if let Some(mut journal) = pending_io.remove_write(async_instance_id, handle) {
                    if code == AsyncResultCode::COMPLETED {
                        journal.commit();
                    } else {
                        journal.rollback(res_handle.table());
                    }
                }
                results[0] = Val::I32(code as i32);
                Ok(())
            })
        }
        CanonFunc::FutureDropReadable { ty } => {
            let elem_ty = expect_future_elem(*ty)?;
            let pending_io = pending_io.clone();
            let sig =
                core_func_type_to_aot(engine, &CoreFuncType::new(vec![CoreValType::I32], vec![]))?;
            Func::try_new(&mut *store, sig, move |_caller, args, _results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let handle = expect_i32_arg(args, 0, "canon future.drop-readable")? as u32;
                async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .future_drop_readable_in(async_instance_id, handle, Some(elem_ty.as_deref()))
                    .map_err(component_err)?;
                let _ = pending_io.remove_read(async_instance_id, handle);
                Ok(())
            })
        }
        CanonFunc::FutureDropWritable { ty } => {
            let elem_ty = expect_future_elem(*ty)?;
            let pending_io = pending_io.clone();
            let res_handle = resources.clone();
            let sig =
                core_func_type_to_aot(engine, &CoreFuncType::new(vec![CoreValType::I32], vec![]))?;
            Func::try_new(&mut *store, sig, move |_caller, args, _results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let handle = expect_i32_arg(args, 0, "canon future.drop-writable")? as u32;
                async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .future_drop_writable_in(async_instance_id, handle, Some(elem_ty.as_deref()))
                    .map_err(component_err)?;
                if let Some(mut journal) = pending_io.remove_write(async_instance_id, handle) {
                    journal.rollback(res_handle.table());
                }
                Ok(())
            })
        }
        CanonFunc::ErrorContextNew { options } => {
            let runtime_opts = resolve_async_builtin_opts(
                engine,
                instance_id,
                async_instance_id,
                may_leave,
                "canon error-context.new",
                options,
                false,
                false,
                core_memories,
                core_funcs,
                store,
                resources,
                async_state,
                limits,
            )?;
            let sig = core_func_type_to_aot(
                engine,
                &CoreFuncType::new(
                    vec![CoreValType::I32, CoreValType::I32],
                    vec![CoreValType::I32],
                ),
            )?;
            Func::try_new(&mut *store, sig, move |caller, args, results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let ptr = expect_i32_arg(args, 0, "canon error-context.new")? as u32;
                let len = expect_i32_arg(args, 1, "canon error-context.new")? as u32;
                let msg = load_string(&caller, &runtime_opts, ptr, len)?;
                let handle = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .error_context_new_in(async_instance_id, msg)
                    .map_err(component_err)?;
                results[0] = Val::I32(handle as i32);
                Ok(())
            })
        }
        CanonFunc::ErrorContextDebugMessage { options } => {
            let runtime_opts = resolve_async_builtin_opts(
                engine,
                instance_id,
                async_instance_id,
                may_leave,
                "canon error-context.debug-message",
                options,
                true,
                false,
                core_memories,
                core_funcs,
                store,
                resources,
                async_state,
                limits,
            )?;
            let res_handle = resources.clone();
            let sig = core_func_type_to_aot(
                engine,
                &CoreFuncType::new(vec![CoreValType::I32, CoreValType::I32], vec![]),
            )?;
            Func::try_new(&mut *store, sig, move |mut caller, args, _results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let handle = expect_i32_arg(args, 0, "canon error-context.debug-message")? as u32;
                let retptr = expect_i32_arg(args, 1, "canon error-context.debug-message")? as u32;
                check_aligned_range_opts(&caller, &runtime_opts, retptr, 4, 8)?;
                let msg = {
                    let guard = async_handle.lock().map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?;
                    guard
                        .error_context_debug_message_in(async_instance_id, handle)
                        .map(ToOwned::to_owned)
                        .map_err(component_err)?
                };
                let mut temp_scope = CallBorrowScope::new();
                let res = store_to_memory(
                    &mut caller,
                    &runtime_opts,
                    res_handle.table(),
                    &mut temp_scope,
                    retptr,
                    &ValType::String,
                    &ComponentVal::String(msg),
                );
                release_temp_borrows(res_handle.table(), &mut temp_scope);
                res
            })
        }
        CanonFunc::ErrorContextDrop => {
            let sig =
                core_func_type_to_aot(engine, &CoreFuncType::new(vec![CoreValType::I32], vec![]))?;
            Func::try_new(&mut *store, sig, move |_caller, args, _results| {
                ensure_may_leave(Some(&may_leave_flag))?;
                let handle = expect_i32_arg(args, 0, "canon error-context.drop")? as u32;
                async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .error_context_drop_in(async_instance_id, handle)
                    .map_err(component_err)?;
                Ok(())
            })
        }
        CanonFunc::Lift { .. }
        | CanonFunc::Lower { .. }
        | CanonFunc::ResourceNew { .. }
        | CanonFunc::ResourceRep { .. }
        | CanonFunc::ResourceDrop { .. } => {
            unreachable!("non-async canon variant routed to eval_async_builtin")
        }
    }
}
