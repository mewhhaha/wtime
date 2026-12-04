//! Native AOT Component Model Async (`0.3` preview) canonical built-ins and async lift/lower
//! invocation helpers.
//!
//! Wires all 26 Component Model Async canonical built-ins (`task.*`, `waitable-set.*`,
//! `waitable.join`, `subtask.*`, `stream.*`, `future.*`, `error-context.*`), plus async
//! `canon lift` (stackful and callback-driven) and async `canon lower`, directly onto
//! [`wtime_component::AsyncStateTable`] and [`wtime_aot_host::Func`] while keeping
//! `wtime-component-host` strictly `#![forbid(unsafe_code)]`.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use wtime_aot_host::{
    AsContext, AsContextMut, Engine, Error, Func, Memory, Result, Store, StoreContextMut, Val,
};
use wtime_component::{
    ActiveCallScope, AsyncEventCode, AsyncResultCode, AsyncStateTable, CallBorrowScope, CanonFunc,
    CanonOpt, ComponentError, ComponentFuncType, ComponentLimits, ComponentVal, SubtaskState,
    ValType, core_func_type_for_async_lift, core_func_type_for_async_lower,
    core_func_type_for_task_return, pack_handle_pair, validate_async_builtin_options,
};
use wtime_types::{FuncType as CoreFuncType, ValType as CoreValType};

use crate::async_rt::{
    AsyncTransferRollbackGuard, ComponentCallAsync, call_core_func_async_typed,
    prealloc_guest_ptrs_async,
};
use crate::canon::{
    FlatCursor, MAX_FLAT_PARAMS, NativeCanonOptions, PreallocGuestGuard, aot_func_type_matches,
    byte_size, check_aligned_range, checked_ptr_add, collect_lifted_arg_allocs,
    core_func_type_to_aot, ensure_may_leave, ensure_memory32, flat_types, lift_flat,
    load_from_memory, load_string, prepare_lifted_args, store_to_memory, validate_realloc_func,
    write_bytes,
};
use crate::instance::NativeComponentFunc;
use crate::resource::{NativeResources, component_err, trap_uncaught_wasm_exception};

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

    if let Ok(mut guard) = async_state.lock() {
        let _ = guard.take_task_return();
    }

    let mut ctx = store.as_context_mut();
    let (core_args, borrow_guard, _arg_transfers) =
        match prepare_lifted_args(&mut ctx, func_ty, opts, resources.table(), args) {
            Ok(prepared) => prepared,
            Err(err) => return Err((err, true)),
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
                        .waitable_set_poll(set)
                        .map_err(|e| (component_err(e), false))?;
                    match ev {
                        Some(e) => (e.code.as_u32(), e.waitable, e.payload),
                        None => {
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

    let returned = async_state
        .lock()
        .map_err(|_| {
            (
                component_err(ComponentError::resource("async state lock poisoned")),
                false,
            )
        })?
        .take_task_return();

    match (returned, &func_ty.result) {
        (Some(val), _) => Ok(val),
        (None, None) => Ok(None),
        (None, Some(_)) => Err((
            component_err(ComponentError::canon(
                "async lifted function returned without invoking task.return",
            )),
            false,
        )),
    }
}

/// Drives an async `canon lift`-ed native core function asynchronously on a managed guest fiber
/// (`call_core_func_async_typed`), supporting both stackful and callback-driven async tasks.
#[allow(clippy::too_many_arguments)]
pub(crate) fn invoke_async_lifted_async<'a, T: Send + 'static>(
    store: &'a mut Store<T>,
    core_func: Func,
    callback: Option<Func>,
    func_ty: ComponentFuncType,
    opts: NativeCanonOptions,
    resources: NativeResources<T>,
    async_state: Arc<Mutex<AsyncStateTable>>,
    args: Vec<ComponentVal>,
) -> ComponentCallAsync<'a, Option<ComponentVal>> {
    ComponentCallAsync::new(async move {
        if let Ok(mut guard) = async_state.lock() {
            let _ = guard.take_task_return();
        }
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
                    1 => (AsyncEventCode::None.as_u32(), 0u32, 0u32),
                    2 => {
                        let ev = async_state
                            .lock()
                            .map_err(|_| {
                                component_err(ComponentError::resource("async state lock poisoned"))
                            })?
                            .waitable_set_poll(set)
                            .map_err(component_err)?;
                        match ev {
                            Some(e) => (e.code.as_u32(), e.waitable, e.payload),
                            None => {
                                arg_guard.release_borrows();
                                return Err(component_err(ComponentError::canon(
                                    "async callback WAIT blocked with no ready events",
                                )));
                            }
                        }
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

        let returned = async_state
            .lock()
            .map_err(|_| component_err(ComponentError::resource("async state lock poisoned")))?
            .take_task_return();

        match (returned, &func_ty.result) {
            (Some(val), _) => Ok(val),
            (None, None) => Ok(None),
            (None, Some(_)) => Err(component_err(ComponentError::canon(
                "async lifted function returned without invoking task.return",
            ))),
        }
    })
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
            let has_result = func_ty.result.is_some();
            let (param_slice, retptr) = if has_result {
                let split = core_args.len().checked_sub(1).ok_or_else(|| {
                    component_err(ComponentError::canon(
                        "async canon lower missing return pointer argument",
                    ))
                })?;
                let rp = expect_i32_arg(core_args, split, "async canon lower")? as u32;
                (&core_args[..split], Some(rp))
            } else {
                (core_args, None)
            };

            let flat_param_types: Vec<CoreValType> = func_ty
                .params
                .iter()
                .flat_map(|(_, t)| flat_types(t))
                .collect();
            let lifted_args = if flat_param_types.len() > MAX_FLAT_PARAMS {
                let ptr = expect_i32_arg(param_slice, 0, "async canon lower")? as u32;
                let param_tys: Vec<ValType> =
                    func_ty.params.iter().map(|(_, t)| t.clone()).collect();
                let tuple_ty = ValType::Tuple(param_tys);
                let ComponentVal::Tuple(elems) = load_from_memory(
                    &caller,
                    &runtime_opts,
                    res_handle.table(),
                    borrow_guard.scope_mut(),
                    ptr,
                    &tuple_ty,
                )?
                else {
                    unreachable!()
                };
                elems
            } else {
                let mut cursor = FlatCursor::new(param_slice);
                let mut out = Vec::with_capacity(func_ty.params.len());
                for (_, ty) in &func_ty.params {
                    out.push(lift_flat(
                        &caller,
                        &runtime_opts,
                        res_handle.table(),
                        borrow_guard.scope_mut(),
                        ty,
                        &mut cursor,
                    )?);
                }
                cursor.ensure_empty()?;
                out
            };

            let result = match target.call_checked(&mut caller, &res_handle, &lifted_args) {
                Ok(val) => val,
                Err((err, _)) => {
                    borrow_guard.release();
                    return Err(err);
                }
            };
            borrow_guard.release();

            if let (Some(res_ty), Some(ptr), Some(val)) = (&func_ty.result, retptr, result) {
                let mut temp_scope = CallBorrowScope::new();
                store_to_memory(
                    &mut caller,
                    &runtime_opts,
                    res_handle.table(),
                    &mut temp_scope,
                    ptr,
                    res_ty,
                    &val,
                )?;
                release_temp_borrows(res_handle.table(), &mut temp_scope);
            }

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
    may_leave: &Arc<AtomicBool>,
    context: &str,
    options: &[CanonOpt],
    allow_realloc: bool,
    allow_async: bool,
    core_memories: &[Memory],
    core_funcs: &[Func],
    store: &StoreContextMut<'_, T>,
    resources: &NativeResources<T>,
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
    })
}

/// Evaluates any of the 26 Component Model Async (`0.3` preview) canonical built-ins and produces
/// the corresponding native AOT host [`Func`].
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) fn eval_async_builtin<T: 'static>(
    engine: &Engine,
    instance_id: u64,
    may_leave: &Arc<AtomicBool>,
    canon: &CanonFunc,
    core_memories: &[Memory],
    core_funcs: &[Func],
    resolve_valtype_fn: &dyn Fn(wtime_component::RawValType) -> Result<ValType>,
    expect_stream_elem: &dyn Fn(u32) -> Result<Option<ValType>>,
    expect_future_elem: &dyn Fn(u32) -> Result<Option<ValType>>,
    store: &mut StoreContextMut<'_, T>,
    resources: &NativeResources<T>,
    async_state: &Arc<Mutex<AsyncStateTable>>,
    limits: ComponentLimits,
) -> Result<Func> {
    let async_handle = Arc::clone(async_state);
    match canon {
        CanonFunc::TaskReturn {
            result,
            named_results,
            options,
        } => {
            let res_ty = if let Some(vt) = result {
                Some(resolve_valtype_fn(*vt)?)
            } else if named_results.is_empty() {
                None
            } else if named_results.len() == 1 {
                Some(resolve_valtype_fn(named_results[0].1)?)
            } else {
                let mut fields = Vec::with_capacity(named_results.len());
                for (name, vt) in named_results {
                    fields.push((name.clone(), resolve_valtype_fn(*vt)?));
                }
                Some(ValType::Record(fields))
            };
            let runtime_opts = resolve_async_builtin_opts(
                engine,
                instance_id,
                may_leave,
                "canon task.return",
                options,
                false,
                false,
                core_memories,
                core_funcs,
                store,
                resources,
                limits,
            )?;
            let core_sig =
                core_func_type_to_aot(engine, &core_func_type_for_task_return(res_ty.as_ref()))?;
            let res_handle = resources.clone();
            Func::try_new(&mut *store, core_sig, move |caller, args, _results| {
                let mut borrow_scope = CallBorrowScope::new();
                let lifted = match &res_ty {
                    None => None,
                    Some(ty) => {
                        let flat = flat_types(ty);
                        let val = if flat.len() > MAX_FLAT_PARAMS {
                            let ptr = expect_i32_arg(args, 0, "canon task.return")? as u32;
                            load_from_memory(
                                &caller,
                                &runtime_opts,
                                res_handle.table(),
                                &mut borrow_scope,
                                ptr,
                                ty,
                            )?
                        } else {
                            let mut cursor = FlatCursor::new(args);
                            let v = lift_flat(
                                &caller,
                                &runtime_opts,
                                res_handle.table(),
                                &mut borrow_scope,
                                ty,
                                &mut cursor,
                            )?;
                            cursor.ensure_empty()?;
                            v
                        };
                        Some(val)
                    }
                };
                release_temp_borrows(res_handle.table(), &mut borrow_scope);
                async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .set_task_return(lifted);
                Ok(())
            })
        }
        CanonFunc::TaskBackpressure => {
            let sig =
                core_func_type_to_aot(engine, &CoreFuncType::new(vec![CoreValType::I32], vec![]))?;
            Func::try_new(&mut *store, sig, move |_caller, args, _results| {
                let flag = expect_i32_arg(args, 0, "canon task.backpressure")?;
                async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .set_backpressure(flag != 0);
                Ok(())
            })
        }
        CanonFunc::WaitableSetNew => {
            let sig =
                core_func_type_to_aot(engine, &CoreFuncType::new(vec![], vec![CoreValType::I32]))?;
            Func::try_new(&mut *store, sig, move |_caller, _args, results| {
                let handle = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .waitable_set_new()
                    .map_err(component_err)?;
                results[0] = Val::I32(handle as i32);
                Ok(())
            })
        }
        CanonFunc::WaitableSetWait { memory, .. } | CanonFunc::WaitableSetPoll { memory, .. } => {
            let is_wait = matches!(canon, CanonFunc::WaitableSetWait { .. });
            let mem = *core_memories.get(*memory as usize).ok_or_else(|| {
                component_err(ComponentError::validation(format!(
                    "waitable-set memory index {memory} out of bounds"
                )))
            })?;
            ensure_memory32(&*store, mem)
                .map_err(|e| component_err(ComponentError::validation(e.to_string())))?;
            let sig = core_func_type_to_aot(
                engine,
                &CoreFuncType::new(
                    vec![CoreValType::I32, CoreValType::I32],
                    vec![CoreValType::I32],
                ),
            )?;
            Func::try_new(&mut *store, sig, move |mut caller, args, results| {
                let set = expect_i32_arg(args, 0, "canon waitable-set")? as u32;
                let payload_ptr = expect_i32_arg(args, 1, "canon waitable-set")? as u32;
                let ev = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .waitable_set_poll(set)
                    .map_err(component_err)?;
                match ev {
                    Some(event) => {
                        check_aligned_range(&caller, mem, payload_ptr, 4, 8)?;
                        let mut buf = [0u8; 8];
                        buf[0..4].copy_from_slice(&event.waitable.to_le_bytes());
                        buf[4..8].copy_from_slice(&event.payload.to_le_bytes());
                        write_bytes(&mut caller, mem, payload_ptr, &buf)?;
                        results[0] = Val::I32(event.code.as_u32() as i32);
                        Ok(())
                    }
                    None if !is_wait => {
                        results[0] = Val::I32(AsyncEventCode::None.as_u32() as i32);
                        Ok(())
                    }
                    None => Err(component_err(ComponentError::canon(
                        "waitable-set.wait blocked with no ready events",
                    ))),
                }
            })
        }
        CanonFunc::WaitableSetDrop => {
            let sig =
                core_func_type_to_aot(engine, &CoreFuncType::new(vec![CoreValType::I32], vec![]))?;
            Func::try_new(&mut *store, sig, move |_caller, args, _results| {
                let set = expect_i32_arg(args, 0, "canon waitable-set.drop")? as u32;
                async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .waitable_set_drop(set)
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
                let waitable = expect_i32_arg(args, 0, "canon waitable.join")? as u32;
                let set = expect_i32_arg(args, 1, "canon waitable.join")? as u32;
                async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .waitable_join(waitable, set)
                    .map_err(component_err)?;
                Ok(())
            })
        }
        CanonFunc::SubtaskDrop => {
            let sig =
                core_func_type_to_aot(engine, &CoreFuncType::new(vec![CoreValType::I32], vec![]))?;
            Func::try_new(&mut *store, sig, move |_caller, args, _results| {
                let subtask = expect_i32_arg(args, 0, "canon subtask.drop")? as u32;
                async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .subtask_drop(subtask)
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
                let subtask = expect_i32_arg(args, 0, "canon subtask.cancel")? as u32;
                let code = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .subtask_cancel(subtask)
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
                let (r, w) = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .stream_new(elem_ty.clone())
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
                may_leave,
                "canon stream.read",
                options,
                true,
                true,
                core_memories,
                core_funcs,
                store,
                resources,
                limits,
            )?;
            let res_handle = resources.clone();
            let sig = core_func_type_to_aot(
                engine,
                &CoreFuncType::new(
                    vec![CoreValType::I32, CoreValType::I32, CoreValType::I32],
                    vec![CoreValType::I32],
                ),
            )?;
            Func::try_new(&mut *store, sig, move |mut caller, args, results| {
                let handle = expect_i32_arg(args, 0, "canon stream.read")? as u32;
                let ptr = expect_i32_arg(args, 1, "canon stream.read")? as u32;
                let count = expect_i32_arg(args, 2, "canon stream.read")? as u32;
                if (count as usize) > runtime_opts.limits.max_list_elements {
                    return Err(component_err(ComponentError::limit(format!(
                        "stream.read count {count} exceeds limit {}",
                        runtime_opts.limits.max_list_elements
                    ))));
                }
                let (code, items) = {
                    let mut guard = async_handle.lock().map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?;
                    guard
                        .stream_read(handle, count as usize)
                        .map_err(component_err)?
                };
                if let Some(ety) = &elem_ty
                    && !items.is_empty()
                {
                    let elem_size = byte_size(ety).map_err(component_err)?;
                    let mut temp_scope = CallBorrowScope::new();
                    for (i, item) in items.iter().enumerate() {
                        let elem_ptr = checked_elem_ptr(ptr, i as u32, elem_size)?;
                        store_to_memory(
                            &mut caller,
                            &runtime_opts,
                            res_handle.table(),
                            &mut temp_scope,
                            elem_ptr,
                            ety,
                            item,
                        )?;
                    }
                    release_temp_borrows(res_handle.table(), &mut temp_scope);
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
                may_leave,
                "canon stream.write",
                options,
                false,
                true,
                core_memories,
                core_funcs,
                store,
                resources,
                limits,
            )?;
            let res_handle = resources.clone();
            let sig = core_func_type_to_aot(
                engine,
                &CoreFuncType::new(
                    vec![CoreValType::I32, CoreValType::I32, CoreValType::I32],
                    vec![CoreValType::I32],
                ),
            )?;
            Func::try_new(&mut *store, sig, move |caller, args, results| {
                let handle = expect_i32_arg(args, 0, "canon stream.write")? as u32;
                let ptr = expect_i32_arg(args, 1, "canon stream.write")? as u32;
                let count = expect_i32_arg(args, 2, "canon stream.write")? as u32;
                if (count as usize) > runtime_opts.limits.max_list_elements {
                    return Err(component_err(ComponentError::limit(format!(
                        "stream.write count {count} exceeds limit {}",
                        runtime_opts.limits.max_list_elements
                    ))));
                }
                let items = match &elem_ty {
                    Some(ety) => {
                        let elem_size = byte_size(ety).map_err(component_err)?;
                        let mut temp_scope = CallBorrowScope::new();
                        let mut out = Vec::with_capacity(count as usize);
                        for i in 0..count {
                            let elem_ptr = checked_elem_ptr(ptr, i, elem_size)?;
                            out.push(load_from_memory(
                                &caller,
                                &runtime_opts,
                                res_handle.table(),
                                &mut temp_scope,
                                elem_ptr,
                                ety,
                            )?);
                        }
                        release_temp_borrows(res_handle.table(), &mut temp_scope);
                        out
                    }
                    None => vec![ComponentVal::Bool(false); count as usize],
                };
                let code = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .stream_write(handle, items)
                    .map_err(component_err)?;
                results[0] = Val::I32(code as i32);
                Ok(())
            })
        }
        CanonFunc::StreamCancelRead { ty, .. } => {
            let _ = expect_stream_elem(*ty)?;
            let sig = core_func_type_to_aot(
                engine,
                &CoreFuncType::new(vec![CoreValType::I32], vec![CoreValType::I32]),
            )?;
            Func::try_new(&mut *store, sig, move |_caller, args, results| {
                let handle = expect_i32_arg(args, 0, "canon stream.cancel-read")? as u32;
                let code = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .stream_cancel_read(handle)
                    .map_err(component_err)?;
                results[0] = Val::I32(code as i32);
                Ok(())
            })
        }
        CanonFunc::StreamCancelWrite { ty, .. } => {
            let _ = expect_stream_elem(*ty)?;
            let sig = core_func_type_to_aot(
                engine,
                &CoreFuncType::new(vec![CoreValType::I32], vec![CoreValType::I32]),
            )?;
            Func::try_new(&mut *store, sig, move |_caller, args, results| {
                let handle = expect_i32_arg(args, 0, "canon stream.cancel-write")? as u32;
                let code = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .stream_cancel_write(handle)
                    .map_err(component_err)?;
                results[0] = Val::I32(code as i32);
                Ok(())
            })
        }
        CanonFunc::StreamDropReadable { ty } => {
            let _ = expect_stream_elem(*ty)?;
            let sig =
                core_func_type_to_aot(engine, &CoreFuncType::new(vec![CoreValType::I32], vec![]))?;
            Func::try_new(&mut *store, sig, move |_caller, args, _results| {
                let handle = expect_i32_arg(args, 0, "canon stream.drop-readable")? as u32;
                async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .stream_drop_readable(handle)
                    .map_err(component_err)?;
                Ok(())
            })
        }
        CanonFunc::StreamDropWritable { ty } => {
            let _ = expect_stream_elem(*ty)?;
            let sig =
                core_func_type_to_aot(engine, &CoreFuncType::new(vec![CoreValType::I32], vec![]))?;
            Func::try_new(&mut *store, sig, move |_caller, args, _results| {
                let handle = expect_i32_arg(args, 0, "canon stream.drop-writable")? as u32;
                async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .stream_drop_writable(handle)
                    .map_err(component_err)?;
                Ok(())
            })
        }
        CanonFunc::FutureNew { ty } => {
            let elem_ty = expect_future_elem(*ty)?;
            let sig =
                core_func_type_to_aot(engine, &CoreFuncType::new(vec![], vec![CoreValType::I64]))?;
            Func::try_new(&mut *store, sig, move |_caller, _args, results| {
                let (r, w) = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .future_new(elem_ty.clone())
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
                may_leave,
                "canon future.read",
                options,
                true,
                true,
                core_memories,
                core_funcs,
                store,
                resources,
                limits,
            )?;
            let res_handle = resources.clone();
            let sig = core_func_type_to_aot(
                engine,
                &CoreFuncType::new(
                    vec![CoreValType::I32, CoreValType::I32],
                    vec![CoreValType::I32],
                ),
            )?;
            Func::try_new(&mut *store, sig, move |mut caller, args, results| {
                let handle = expect_i32_arg(args, 0, "canon future.read")? as u32;
                let ptr = expect_i32_arg(args, 1, "canon future.read")? as u32;
                let (code, value) = {
                    let mut guard = async_handle.lock().map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?;
                    guard.future_read(handle).map_err(component_err)?
                };
                if code == AsyncResultCode::COMPLETED
                    && let (Some(ety), Some(val)) = (&elem_ty, value)
                {
                    let mut temp_scope = CallBorrowScope::new();
                    store_to_memory(
                        &mut caller,
                        &runtime_opts,
                        res_handle.table(),
                        &mut temp_scope,
                        ptr,
                        ety,
                        &val,
                    )?;
                    release_temp_borrows(res_handle.table(), &mut temp_scope);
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
                may_leave,
                "canon future.write",
                options,
                false,
                true,
                core_memories,
                core_funcs,
                store,
                resources,
                limits,
            )?;
            let res_handle = resources.clone();
            let sig = core_func_type_to_aot(
                engine,
                &CoreFuncType::new(
                    vec![CoreValType::I32, CoreValType::I32],
                    vec![CoreValType::I32],
                ),
            )?;
            Func::try_new(&mut *store, sig, move |caller, args, results| {
                let handle = expect_i32_arg(args, 0, "canon future.write")? as u32;
                let ptr = expect_i32_arg(args, 1, "canon future.write")? as u32;
                let val = match &elem_ty {
                    Some(ety) => {
                        let mut temp_scope = CallBorrowScope::new();
                        let v = load_from_memory(
                            &caller,
                            &runtime_opts,
                            res_handle.table(),
                            &mut temp_scope,
                            ptr,
                            ety,
                        )?;
                        release_temp_borrows(res_handle.table(), &mut temp_scope);
                        Some(v)
                    }
                    None => None,
                };
                let code = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .future_write(handle, val)
                    .map_err(component_err)?;
                results[0] = Val::I32(code as i32);
                Ok(())
            })
        }
        CanonFunc::FutureCancelRead { ty, .. } => {
            let _ = expect_future_elem(*ty)?;
            let sig = core_func_type_to_aot(
                engine,
                &CoreFuncType::new(vec![CoreValType::I32], vec![CoreValType::I32]),
            )?;
            Func::try_new(&mut *store, sig, move |_caller, args, results| {
                let handle = expect_i32_arg(args, 0, "canon future.cancel-read")? as u32;
                let code = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .future_cancel_read(handle)
                    .map_err(component_err)?;
                results[0] = Val::I32(code as i32);
                Ok(())
            })
        }
        CanonFunc::FutureCancelWrite { ty, .. } => {
            let _ = expect_future_elem(*ty)?;
            let sig = core_func_type_to_aot(
                engine,
                &CoreFuncType::new(vec![CoreValType::I32], vec![CoreValType::I32]),
            )?;
            Func::try_new(&mut *store, sig, move |_caller, args, results| {
                let handle = expect_i32_arg(args, 0, "canon future.cancel-write")? as u32;
                let code = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .future_cancel_write(handle)
                    .map_err(component_err)?;
                results[0] = Val::I32(code as i32);
                Ok(())
            })
        }
        CanonFunc::FutureDropReadable { ty } => {
            let _ = expect_future_elem(*ty)?;
            let sig =
                core_func_type_to_aot(engine, &CoreFuncType::new(vec![CoreValType::I32], vec![]))?;
            Func::try_new(&mut *store, sig, move |_caller, args, _results| {
                let handle = expect_i32_arg(args, 0, "canon future.drop-readable")? as u32;
                async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .future_drop_readable(handle)
                    .map_err(component_err)?;
                Ok(())
            })
        }
        CanonFunc::FutureDropWritable { ty } => {
            let _ = expect_future_elem(*ty)?;
            let sig =
                core_func_type_to_aot(engine, &CoreFuncType::new(vec![CoreValType::I32], vec![]))?;
            Func::try_new(&mut *store, sig, move |_caller, args, _results| {
                let handle = expect_i32_arg(args, 0, "canon future.drop-writable")? as u32;
                async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .future_drop_writable(handle)
                    .map_err(component_err)?;
                Ok(())
            })
        }
        CanonFunc::ErrorContextNew { options } => {
            let runtime_opts = resolve_async_builtin_opts(
                engine,
                instance_id,
                may_leave,
                "canon error-context.new",
                options,
                false,
                false,
                core_memories,
                core_funcs,
                store,
                resources,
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
                let ptr = expect_i32_arg(args, 0, "canon error-context.new")? as u32;
                let len = expect_i32_arg(args, 1, "canon error-context.new")? as u32;
                let msg = load_string(&caller, &runtime_opts, ptr, len)?;
                let handle = async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .error_context_new(msg)
                    .map_err(component_err)?;
                results[0] = Val::I32(handle as i32);
                Ok(())
            })
        }
        CanonFunc::ErrorContextDebugMessage { options } => {
            let runtime_opts = resolve_async_builtin_opts(
                engine,
                instance_id,
                may_leave,
                "canon error-context.debug-message",
                options,
                true,
                false,
                core_memories,
                core_funcs,
                store,
                resources,
                limits,
            )?;
            let res_handle = resources.clone();
            let sig = core_func_type_to_aot(
                engine,
                &CoreFuncType::new(vec![CoreValType::I32, CoreValType::I32], vec![]),
            )?;
            Func::try_new(&mut *store, sig, move |mut caller, args, _results| {
                let handle = expect_i32_arg(args, 0, "canon error-context.debug-message")? as u32;
                let retptr = expect_i32_arg(args, 1, "canon error-context.debug-message")? as u32;
                let msg = {
                    let guard = async_handle.lock().map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?;
                    guard
                        .error_context_debug_message(handle)
                        .map(ToOwned::to_owned)
                        .map_err(component_err)?
                };
                let mut temp_scope = CallBorrowScope::new();
                store_to_memory(
                    &mut caller,
                    &runtime_opts,
                    res_handle.table(),
                    &mut temp_scope,
                    retptr,
                    &ValType::String,
                    &ComponentVal::String(msg),
                )?;
                release_temp_borrows(res_handle.table(), &mut temp_scope);
                Ok(())
            })
        }
        CanonFunc::ErrorContextDrop => {
            let sig =
                core_func_type_to_aot(engine, &CoreFuncType::new(vec![CoreValType::I32], vec![]))?;
            Func::try_new(&mut *store, sig, move |_caller, args, _results| {
                let handle = expect_i32_arg(args, 0, "canon error-context.drop")? as u32;
                async_handle
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .error_context_drop(handle)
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
