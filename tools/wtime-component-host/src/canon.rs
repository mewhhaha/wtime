//! Native AOT Component Model Canonical ABI engine over [`wtime_aot_host::Memory`] and
//! [`wtime_aot_host::Func`].
//!
//! Reuses all spec layout and flattening calculations from [`wtime_component::canon`] and executes
//! full bidirectional lifting (`core Wasm -> ComponentVal`) and lowering
//! (`ComponentVal -> core Wasm + linear memory via cabi_realloc + post-return`) directly against
//! native AOT-compiled linear memories and functions.
//!
//! Security invariants enforced across all memory operations:
//! - Rejects `memory64` (`MemoryType::is_64()`) in [`ensure_memory32`] and every memory helper.
//! - Uses checked `u64` -> `u32` non-wrapping pointer arithmetic (`checked_ptr_add`,
//!   `checked_elem_ptr`, `checked_range_end`) bounded strictly within the 32-bit address space.
//! - Enforces [`ComponentLimits`] (`max_string_bytes`, `max_list_elements`) and canonical alignment.
//! - Auto-releases call-scoped borrows via [`ActiveCallScope`] / [`CallBorrowScope`] outside locks.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use wtime_aot_host::{
    AsContext, AsContextMut, Engine, Error, Func, FuncType as AotFuncType, Memory, Result,
    StoreContext, StoreContextMut, Val, ValType as AotValType,
};
use wtime_component::{
    ActiveCallScope, AsyncStateTable, AsyncTransferJournal, CallBorrowScope, ComponentError,
    ComponentFuncType, ComponentLimits, ComponentVal, HOST_ASYNC_INSTANCE_ID, ResourceTable,
    ResourceTypeId, StringEncoding, ValType,
};
use wtime_types::{FuncType as CoreFuncType, ValType as CoreValType};

pub use wtime_component::canon::{
    MAX_FLAT_ASYNC_PARAMS, MAX_FLAT_PARAMS, MAX_FLAT_RESULTS, align_to, alignment, byte_size,
    core_func_type_for_lift, core_func_type_for_lower, core_func_type_for_post_return,
    discriminant_size, elem_offsets, flags_byte_size, flags_u32_count, flat_types,
    flatten_variant_payload, join_flat, variant_payload_offset,
};

use crate::resource::{
    NativeResources, collect_owned_handles, component_err, trap_uncaught_wasm_exception,
};

const LATIN1_UTF16_FLAG: u32 = 1 << 31;
const CANON_F32_NAN: u32 = 0x7fc0_0000;
const CANON_F64_NAN: u64 = 0x7ff8_0000_0000_0000;

/// Runtime binding of Canonical ABI options resolved to [`wtime_aot_host`] handles.
#[derive(Clone)]
pub struct NativeCanonOptions {
    /// Selected string encoding (`utf8`, `utf16`, or `latin1+utf16`).
    pub encoding: StringEncoding,
    /// Guest 32-bit linear memory used for strings, lists, and spilled params/results.
    pub memory: Option<Memory>,
    /// Guest `cabi_realloc(old_ptr, old_size, align, new_size) -> new_ptr` function.
    pub realloc: Option<Func>,
    /// Guest `post-return` cleanup function invoked after lifting a `canon lift` result.
    pub post_return: Option<Func>,
    /// Safety limits enforced on string/list allocations.
    pub limits: ComponentLimits,
    /// Destination component instance ID for `borrow<R>` lowering (`None` falls back to
    /// [`ResourceTable::is_locally_defined`] when used outside a component instance).
    pub target_instance_id: Option<u64>,
    /// Shared registry mapping locally defined guest [`ResourceTypeId`]s to their defining
    /// component instance IDs.
    pub resource_owners: Option<Arc<Mutex<BTreeMap<ResourceTypeId, u64>>>>,
    /// Per-component-instance `may_leave` flag cleared during `cabi_realloc` and `post-return`
    /// invocations and checked at every lowered import entry.
    pub may_leave: Option<Arc<AtomicBool>>,
    /// Optional shared Component Model Async handle table for validating and transferring
    /// `future`, `stream`, and `error-context` handles during lifting and lowering.
    pub async_state: Option<Arc<Mutex<AsyncStateTable>>>,
    /// Per-instance async handle namespace ID for the guest instance associated with these
    /// options.
    pub async_instance_id: u64,
}

impl Default for NativeCanonOptions {
    fn default() -> Self {
        Self {
            encoding: StringEncoding::Utf8,
            memory: None,
            realloc: None,
            post_return: None,
            limits: ComponentLimits::default(),
            target_instance_id: None,
            resource_owners: None,
            may_leave: None,
            async_state: None,
            async_instance_id: HOST_ASYNC_INSTANCE_ID,
        }
    }
}

/// RAII guard clearing a component instance's `may_leave` flag during `cabi_realloc` or
/// `post-return` execution and restoring the previous state on drop (even on trap or future
/// cancellation).
pub(crate) struct MayLeaveGuard {
    state: Option<(Arc<AtomicBool>, bool)>,
}

impl MayLeaveGuard {
    #[inline]
    pub(crate) fn enter(flag: Option<&Arc<AtomicBool>>) -> Self {
        let state = flag.map(|f| {
            let prev = f.swap(false, Ordering::AcqRel);
            (Arc::clone(f), prev)
        });
        Self { state }
    }
}

impl Drop for MayLeaveGuard {
    fn drop(&mut self) {
        if let Some((flag, prev)) = self.state.take() {
            flag.store(prev, Ordering::Release);
        }
    }
}

/// Enforces the Canonical ABI `may_leave` invariant on every lowered import entry.
#[inline]
pub(crate) fn ensure_may_leave(flag: Option<&Arc<AtomicBool>>) -> Result<()> {
    if let Some(f) = flag
        && !f.load(Ordering::Acquire)
    {
        return Err(component_err(ComponentError::canon(
            "cannot leave component instance",
        )));
    }
    Ok(())
}

thread_local! {
    static PREALLOC_GUEST_PTRS: RefCell<Option<VecDeque<(u32, u32, u32)>>> =
        const { RefCell::new(None) };
}

/// RAII guard supplying guest pointers that were pre-allocated asynchronously via
/// `cabi_realloc.call_async(...)` to the subsequent synchronous linear-memory write phase.
pub(crate) struct PreallocGuestGuard {
    prev: Option<VecDeque<(u32, u32, u32)>>,
}

impl PreallocGuestGuard {
    pub(crate) fn enter(ptrs: VecDeque<(u32, u32, u32)>) -> Self {
        let prev = PREALLOC_GUEST_PTRS.with(|cell| cell.borrow_mut().replace(ptrs));
        Self { prev }
    }
}

impl Drop for PreallocGuestGuard {
    fn drop(&mut self) {
        let prev = self.prev.take();
        PREALLOC_GUEST_PTRS.with(|cell| {
            *cell.borrow_mut() = prev;
        });
    }
}

fn take_prealloc_guest_ptr(align: u32, size: u32) -> Option<u32> {
    PREALLOC_GUEST_PTRS.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let queue = borrow.as_mut()?;
        if let Some(&(ea, es, ptr)) = queue.front()
            && ea == align
            && es == size
        {
            queue.pop_front();
            return Some(ptr);
        }
        None
    })
}

/// Appends the `(align, size)` `cabi_realloc` request required to lower `s` under `opts.encoding`.
pub(crate) fn collect_string_alloc(
    opts: &NativeCanonOptions,
    s: &str,
    out: &mut Vec<(u32, u32)>,
) -> Result<()> {
    match opts.encoding {
        StringEncoding::Utf8 => {
            let bytes = s.as_bytes();
            if bytes.len() > opts.limits.max_string_bytes {
                return Err(component_err(ComponentError::limit(
                    "string exceeds max_string_bytes",
                )));
            }
            let len = u32::try_from(bytes.len())
                .map_err(|_| component_err(ComponentError::canon("string length exceeds u32")))?;
            if len > 0 {
                out.push((1, len));
            }
            Ok(())
        }
        StringEncoding::Utf16 => collect_utf16_string_alloc(opts, s, false, out),
        StringEncoding::Latin1Utf16 => {
            if s.chars().all(|c| (c as u32) <= 0xff) {
                let char_len = s.chars().count();
                if char_len > opts.limits.max_string_bytes {
                    return Err(component_err(ComponentError::limit(
                        "string exceeds max_string_bytes",
                    )));
                }
                let len = u32::try_from(char_len).map_err(|_| {
                    component_err(ComponentError::canon("Latin-1 string length exceeds u32"))
                })?;
                if (len & LATIN1_UTF16_FLAG) != 0 {
                    return Err(component_err(ComponentError::canon(
                        "Latin-1 string length collides with tag",
                    )));
                }
                if len > 0 {
                    out.push((2, len));
                }
                Ok(())
            } else {
                collect_utf16_string_alloc(opts, s, true, out)
            }
        }
    }
}

fn collect_utf16_string_alloc(
    opts: &NativeCanonOptions,
    s: &str,
    tag_high_bit: bool,
    out: &mut Vec<(u32, u32)>,
) -> Result<()> {
    let unit_count = s.encode_utf16().count();
    let unit_len = u32::try_from(unit_count)
        .map_err(|_| component_err(ComponentError::canon("UTF-16 string length exceeds u32")))?;
    let byte_len = unit_len
        .checked_mul(2)
        .ok_or_else(|| component_err(ComponentError::canon("UTF-16 byte length overflow")))?;
    if (byte_len as usize) > opts.limits.max_string_bytes {
        return Err(component_err(ComponentError::limit(
            "UTF-16 string exceeds max_string_bytes",
        )));
    }
    if tag_high_bit && (unit_len & LATIN1_UTF16_FLAG) != 0 {
        return Err(component_err(ComponentError::canon(
            "UTF-16 string length collides with tag",
        )));
    }
    if unit_len > 0 {
        out.push((2, byte_len));
    }
    Ok(())
}

/// Appends the `(align, size)` `cabi_realloc` request required to lower a byte slice (`list<u8>`).
pub(crate) fn collect_bytes_list_alloc(
    opts: &NativeCanonOptions,
    bytes: &[u8],
    out: &mut Vec<(u32, u32)>,
) -> Result<()> {
    if bytes.len() > opts.limits.max_list_elements {
        return Err(component_err(ComponentError::limit(format!(
            "list length {} exceeds limit {}",
            bytes.len(),
            opts.limits.max_list_elements
        ))));
    }
    let len = u32::try_from(bytes.len())
        .map_err(|_| component_err(ComponentError::canon("list length exceeds u32")))?;
    if len > 0 {
        out.push((1, len));
    }
    Ok(())
}

/// Collects all `(align, size)` `cabi_realloc` allocations needed to lower `args` for a `canon lift`
/// call (in exact lowering order) so `invoke_lifted_async` can invoke `cabi_realloc` asynchronously.
pub(crate) fn collect_lifted_arg_allocs(
    func_ty: &ComponentFuncType,
    opts: &NativeCanonOptions,
    args: &[ComponentVal],
    out: &mut Vec<(u32, u32)>,
) -> Result<()> {
    if args.len() != func_ty.params.len() {
        return Ok(());
    }
    let flat_param_count: usize = func_ty
        .params
        .iter()
        .map(|(_, t)| flat_types(t).len())
        .sum();
    if flat_param_count > MAX_FLAT_PARAMS {
        let param_tys: Vec<ValType> = func_ty.params.iter().map(|(_, t)| t.clone()).collect();
        let tuple_ty = ValType::Tuple(param_tys);
        let size = byte_size(&tuple_ty).map_err(component_err)?;
        let align = alignment(&tuple_ty);
        if size > 0 {
            out.push((align, size));
        }
    }
    for ((_, ty), val) in func_ty.params.iter().zip(args.iter()) {
        collect_val_allocs(opts, ty, val, out)?;
    }
    Ok(())
}

fn collect_val_allocs(
    opts: &NativeCanonOptions,
    ty: &ValType,
    val: &ComponentVal,
    out: &mut Vec<(u32, u32)>,
) -> Result<()> {
    match (ty, val) {
        (ValType::String, ComponentVal::String(s)) => collect_string_alloc(opts, s, out),
        (ValType::List(elem_ty), ComponentVal::List(items)) => {
            if items.len() > opts.limits.max_list_elements {
                return Err(component_err(ComponentError::limit(format!(
                    "list length {} exceeds limit {}",
                    items.len(),
                    opts.limits.max_list_elements
                ))));
            }
            let len = u32::try_from(items.len())
                .map_err(|_| component_err(ComponentError::canon("list length exceeds u32")))?;
            if len == 0 {
                return Ok(());
            }
            let elem_align = alignment(elem_ty);
            let elem_size = byte_size(elem_ty).map_err(component_err)?;
            let total_bytes = len
                .checked_mul(elem_size)
                .ok_or_else(|| component_err(ComponentError::canon("list byte length overflow")))?;
            if total_bytes > 0 {
                out.push((elem_align, total_bytes));
            }
            if **elem_ty != ValType::U8 {
                for item in items {
                    collect_val_allocs(opts, elem_ty, item, out)?;
                }
            }
            Ok(())
        }
        (ValType::Record(fields), ComponentVal::Record(vals)) => {
            if fields.len() == vals.len() {
                for ((_, fty), (_, fval)) in fields.iter().zip(vals.iter()) {
                    collect_val_allocs(opts, fty, fval, out)?;
                }
            }
            Ok(())
        }
        (ValType::Tuple(elems), ComponentVal::Tuple(vals)) => {
            if elems.len() == vals.len() {
                for (ety, eval) in elems.iter().zip(vals.iter()) {
                    collect_val_allocs(opts, ety, eval, out)?;
                }
            }
            Ok(())
        }
        (
            ValType::Variant(cases),
            ComponentVal::Variant {
                discriminant,
                payload,
                ..
            },
        ) => {
            if let Some(case) = cases.get(*discriminant as usize)
                && let (Some(pty), Some(pval)) = (&case.ty, payload.as_deref())
            {
                collect_val_allocs(opts, pty, pval, out)?;
            }
            Ok(())
        }
        (ValType::Option(inner), ComponentVal::Option(Some(v))) => {
            collect_val_allocs(opts, inner, v, out)
        }
        (
            ValType::Result {
                ok: Some(ok_ty), ..
            },
            ComponentVal::Result(Ok(Some(v))),
        ) => collect_val_allocs(opts, ok_ty, v, out),
        (
            ValType::Result {
                err: Some(err_ty), ..
            },
            ComponentVal::Result(Err(Some(v))),
        ) => collect_val_allocs(opts, err_ty, v, out),
        _ => Ok(()),
    }
}

/// Checks whether two [`wtime_aot_host::FuncType`]s have identical core parameter and result lists.
#[inline]
pub(crate) fn aot_func_type_matches(actual: &AotFuncType, expected: &AotFuncType) -> bool {
    actual == expected
}

/// Validates that a `canon lift` core target function matches the Canonical ABI flattened signature.
pub(crate) fn validate_lifted_core_func(
    engine: &Engine,
    store: impl AsContext,
    func: Func,
    func_ty: &ComponentFuncType,
) -> Result<()> {
    let expected = core_func_type_to_aot(engine, &core_func_type_for_lift(func_ty))?;
    let actual = func.ty(store);
    if !aot_func_type_matches(&actual, &expected) {
        return Err(component_err(ComponentError::validation(format!(
            "canon lift core function signature mismatch: expected {:?} -> {:?}, got {:?} -> {:?}",
            expected.params().collect::<Vec<_>>(),
            expected.results().collect::<Vec<_>>(),
            actual.params().collect::<Vec<_>>(),
            actual.results().collect::<Vec<_>>(),
        ))));
    }
    Ok(())
}

/// Validates that a canonical `realloc` function has exact signature `(i32, i32, i32, i32) -> (i32)`.
pub(crate) fn validate_realloc_func(
    engine: &Engine,
    store: impl AsContext,
    func: Func,
) -> Result<()> {
    let expected = core_func_type_to_aot(
        engine,
        &CoreFuncType::new(
            vec![
                CoreValType::I32,
                CoreValType::I32,
                CoreValType::I32,
                CoreValType::I32,
            ],
            vec![CoreValType::I32],
        ),
    )?;
    let actual = func.ty(store);
    if !aot_func_type_matches(&actual, &expected) {
        return Err(component_err(ComponentError::validation(format!(
            "canonical realloc function must have signature (i32, i32, i32, i32) -> (i32), got {:?} -> {:?}",
            actual.params().collect::<Vec<_>>(),
            actual.results().collect::<Vec<_>>(),
        ))));
    }
    Ok(())
}

/// Validates that a `post-return` function has exact signature `(flat_results...) -> ()`.
pub(crate) fn validate_post_return_func(
    engine: &Engine,
    store: impl AsContext,
    func: Func,
    func_ty: &ComponentFuncType,
) -> Result<()> {
    let expected = core_func_type_to_aot(engine, &core_func_type_for_post_return(func_ty))?;
    let actual = func.ty(store);
    if !aot_func_type_matches(&actual, &expected) {
        return Err(component_err(ComponentError::validation(format!(
            "canonical post-return function signature mismatch: expected {:?} -> {:?}, got {:?} -> {:?}",
            expected.params().collect::<Vec<_>>(),
            expected.results().collect::<Vec<_>>(),
            actual.params().collect::<Vec<_>>(),
            actual.results().collect::<Vec<_>>(),
        ))));
    }
    Ok(())
}

/// Validates that a guest resource destructor function has exact signature `(i32) -> ()`.
pub(crate) fn validate_resource_dtor_func(
    engine: &Engine,
    store: impl AsContext,
    func: Func,
) -> Result<()> {
    let expected =
        core_func_type_to_aot(engine, &CoreFuncType::new(vec![CoreValType::I32], vec![]))?;
    let actual = func.ty(store);
    if !aot_func_type_matches(&actual, &expected) {
        return Err(component_err(ComponentError::validation(format!(
            "resource destructor must have signature (i32) -> (), got {:?} -> {:?}",
            actual.params().collect::<Vec<_>>(),
            actual.results().collect::<Vec<_>>(),
        ))));
    }
    Ok(())
}

/// Records `own<R>` and async (`future`, `stream`, `error-context`) handle transfers performed
/// during argument or result marshalling so any failure before handoff can roll them back
/// atomically.
#[derive(Default)]
pub(crate) struct OwnTransferJournal {
    transfers: Vec<(ResourceTypeId, u32, u32)>,
    async_state: Option<Arc<Mutex<AsyncStateTable>>>,
    async_transfers: AsyncTransferJournal,
}

impl OwnTransferJournal {
    pub(crate) fn is_empty(&self) -> bool {
        self.transfers.is_empty() && self.async_transfers.is_empty()
    }

    fn record(&mut self, type_id: ResourceTypeId, old_id: u32, new_id: u32) {
        self.transfers.push((type_id, old_id, new_id));
    }

    fn async_mut(
        &mut self,
        async_state: &Arc<Mutex<AsyncStateTable>>,
    ) -> &mut AsyncTransferJournal {
        if self.async_state.is_none() {
            self.async_state = Some(Arc::clone(async_state));
        }
        &mut self.async_transfers
    }

    pub(crate) fn commit(&mut self) {
        self.transfers.clear();
        self.async_transfers.commit();
    }

    pub(crate) fn rollback(&mut self, resources: &Arc<Mutex<ResourceTable>>) {
        if !self.transfers.is_empty() {
            if let Ok(mut guard) = resources.lock() {
                for (type_id, old_id, new_id) in self.transfers.drain(..).rev() {
                    let _ = guard.rollback_transfer_own(type_id, old_id, new_id);
                }
            } else {
                self.transfers.clear();
            }
        }
        if !self.async_transfers.is_empty() {
            if let Some(table) = &self.async_state
                && let Ok(mut guard) = table.lock()
            {
                self.async_transfers.rollback(&mut guard);
            } else {
                self.async_transfers.commit();
            }
        }
    }

    /// Disposes any still-live transferred `new_id` entries when an async call is cancelled before
    /// completion, invoking pure host destructors and dropping owned host payloads outside locks.
    pub(crate) fn dispose_pending(&mut self, resources: &Arc<Mutex<ResourceTable>>) {
        if !self.transfers.is_empty() {
            let entries: Vec<(ResourceTypeId, u32, u32)> = self.transfers.drain(..).rev().collect();
            for (type_id, _old_id, new_id) in entries {
                let pending = if let Ok(mut guard) = resources.lock() {
                    guard.drop_handle(type_id, new_id).ok().flatten()
                } else {
                    None
                };
                if let Some(dtor) = pending {
                    let _ = dtor.invoke_host_or_into_guest();
                }
            }
        }
        if !self.async_transfers.is_empty() {
            if let Some(table) = &self.async_state
                && let Ok(mut guard) = table.lock()
            {
                self.async_transfers.rollback(&mut guard);
            } else {
                self.async_transfers.commit();
            }
        }
    }
}

fn release_borrow_scope(resources: &Arc<Mutex<ResourceTable>>, scope: &mut CallBorrowScope) {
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

fn drop_owned_handles_table_only(resources: &Arc<Mutex<ResourceTable>>, val: &ComponentVal) {
    let mut owned = Vec::new();
    collect_owned_handles(val, &mut owned);
    for h in owned {
        let pending = if let Ok(mut guard) = resources.lock() {
            guard.drop_handle(h.type_id, h.table_id).ok().flatten()
        } else {
            None
        };
        if let Some(dtor) = pending {
            let _ = dtor.invoke_host_or_into_guest();
        }
    }
}

/// Converts a core numeric [`wtime_types::FuncType`] into a [`wtime_aot_host::FuncType`].
pub fn core_func_type_to_aot(engine: &Engine, ft: &CoreFuncType) -> Result<AotFuncType> {
    let mut params = Vec::with_capacity(ft.params.len());
    for &p in &ft.params {
        params.push(core_val_type_to_aot(p)?);
    }
    let mut results = Vec::with_capacity(ft.results.len());
    for &r in &ft.results {
        results.push(core_val_type_to_aot(r)?);
    }
    Ok(AotFuncType::new(engine, params, results))
}

fn core_val_type_to_aot(vt: CoreValType) -> Result<AotValType> {
    match vt {
        CoreValType::I32 => Ok(AotValType::I32),
        CoreValType::I64 => Ok(AotValType::I64),
        CoreValType::F32 => Ok(AotValType::F32),
        CoreValType::F64 => Ok(AotValType::F64),
        CoreValType::V128 => Ok(AotValType::V128),
        other => Err(component_err(ComponentError::canon(format!(
            "unsupported core value type {other:?} in Canonical ABI signature"
        )))),
    }
}

fn default_aot_val(vt: AotValType) -> Val {
    match vt {
        AotValType::I32 => Val::I32(0),
        AotValType::I64 => Val::I64(0),
        AotValType::F32 => Val::F32(0),
        AotValType::F64 => Val::F64(0),
        AotValType::V128 => Val::V128(0),
        AotValType::Ref(_) => Val::AnyRef(None),
    }
}

fn call_core_func(mut store: impl AsContextMut, func: Func, args: &[Val]) -> Result<Vec<Val>> {
    let ft = func.ty(&store);
    let mut results: Vec<Val> = ft.results().map(default_aot_val).collect();
    func.call(&mut store, args, &mut results)
        .map_err(trap_uncaught_wasm_exception)?;
    Ok(results)
}

// -----------------------------------------------------------------------------
// High-level Function Call Entry Points (`invoke_lifted`, `lift_lowered_args`, `lower_lowered_result`)
// -----------------------------------------------------------------------------

/// Invokes a lifted guest core function (`canon lift`), lowering `args`, calling the native AOT
/// core export, lifting the result, invoking any `post-return`, and auto-releasing call-scoped
/// borrows.
///
/// If argument lowering fails before the callee executes, all `own<R>` ownership transfers and
/// borrows performed for earlier arguments are rolled back atomically so the caller's handles
/// remain intact.
pub fn invoke_lifted(
    mut store: impl AsContextMut,
    core_func: Func,
    func_ty: &ComponentFuncType,
    opts: &NativeCanonOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    args: &[ComponentVal],
) -> Result<Option<ComponentVal>> {
    let mut ctx = store.as_context_mut();
    invoke_lifted_core(&mut ctx, core_func, func_ty, opts, resources, None, args)
        .map_err(|(err, _)| err)
}

/// Internal entry point for [`crate::instance::NativeComponentFunc::Lifted`] that runs store-aware
/// destructors on failed post-return cleanup and reports whether an error occurred before invoking
/// the guest core function (`pre_call_failed == true`).
pub(crate) fn invoke_lifted_with_native_resources<T>(
    mut store: impl AsContextMut<Data = T>,
    core_func: Func,
    func_ty: &ComponentFuncType,
    opts: &NativeCanonOptions,
    resources: &NativeResources<T>,
    args: &[ComponentVal],
) -> std::result::Result<Option<ComponentVal>, (Error, bool)> {
    let mut ctx = store.as_context_mut();
    invoke_lifted_core(
        &mut ctx,
        core_func,
        func_ty,
        opts,
        resources.table(),
        Some(resources),
        args,
    )
}

fn invoke_lifted_core<T>(
    ctx: &mut StoreContextMut<'_, T>,
    core_func: Func,
    func_ty: &ComponentFuncType,
    opts: &NativeCanonOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    native_resources: Option<&NativeResources<T>>,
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

    let mut borrow_guard = ActiveCallScope::new(Arc::clone(resources));
    let mut arg_transfers = OwnTransferJournal::default();

    let flat_param_types: Vec<CoreValType> = func_ty
        .params
        .iter()
        .flat_map(|(_, t)| flat_types(t))
        .collect();

    let core_args_res: Result<Vec<Val>> = if flat_param_types.len() > MAX_FLAT_PARAMS {
        let param_tys: Vec<ValType> = func_ty.params.iter().map(|(_, t)| t.clone()).collect();
        let tuple_ty = ValType::Tuple(param_tys);
        let tuple_val = ComponentVal::Tuple(args.to_vec());
        (|| -> Result<Vec<Val>> {
            let size = byte_size(&tuple_ty).map_err(component_err)?;
            let align = alignment(&tuple_ty);
            let ptr = alloc_guest(&mut *ctx, opts, align, size)?;
            store_to_memory_inner(
                ctx,
                opts,
                resources,
                borrow_guard.scope_mut(),
                &mut arg_transfers,
                ptr,
                &tuple_ty,
                &tuple_val,
            )?;
            Ok(vec![Val::I32(ptr as i32)])
        })()
    } else {
        let mut out = Vec::with_capacity(flat_param_types.len());
        let mut res = Ok(());
        for ((_, ty), val) in func_ty.params.iter().zip(args.iter()) {
            if let Err(err) = lower_flat_inner(
                ctx,
                opts,
                resources,
                borrow_guard.scope_mut(),
                &mut arg_transfers,
                ty,
                val,
                &mut out,
            ) {
                res = Err(err);
                break;
            }
        }
        res.map(|()| out)
    };

    let core_args = match core_args_res {
        Ok(a) => a,
        Err(err) => {
            borrow_guard.release();
            arg_transfers.rollback(resources);
            return Err((err, true));
        }
    };

    let raw_results = call_core_func(&mut *ctx, core_func, &core_args).map_err(|e| (e, false))?;

    let lifted = if let Some(res_ty) = &func_ty.result {
        let flat_res_types = flat_types(res_ty);
        let mut result_borrow_scope = CallBorrowScope::new();
        let mut res_transfers = OwnTransferJournal::default();
        let val_res = if flat_res_types.len() > MAX_FLAT_RESULTS {
            if raw_results.len() != 1 {
                Err(component_err(ComponentError::canon(format!(
                    "expected 1 core return pointer, got {}",
                    raw_results.len()
                ))))
            } else {
                expect_i32(raw_results[0]).and_then(|raw| {
                    load_from_memory_inner(
                        ctx.as_context(),
                        opts,
                        resources,
                        &mut result_borrow_scope,
                        &mut res_transfers,
                        raw as u32,
                        res_ty,
                    )
                })
            }
        } else {
            let mut cursor = FlatCursor::new(&raw_results);
            lift_flat_inner(
                ctx.as_context(),
                opts,
                resources,
                &mut result_borrow_scope,
                &mut res_transfers,
                res_ty,
                &mut cursor,
            )
            .and_then(|v| {
                cursor.ensure_empty()?;
                Ok(v)
            })
        };
        release_borrow_scope(resources, &mut result_borrow_scope);
        match val_res {
            Ok(val) => Some(val),
            Err(err) => {
                res_transfers.rollback(resources);
                return Err((err, false));
            }
        }
    } else {
        if !raw_results.is_empty() {
            return Err((
                component_err(ComponentError::canon(format!(
                    "expected 0 core return values for void component function, got {}",
                    raw_results.len()
                ))),
                false,
            ));
        }
        None
    };

    if let Some(post_return) = opts.post_return {
        let pr_res = {
            let _may_leave = MayLeaveGuard::enter(opts.may_leave.as_ref());
            call_core_func(&mut *ctx, post_return, &raw_results).and_then(|pr_results| {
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
                if let Some(nr) = native_resources {
                    nr.drop_owned_handles_in_val(&mut *ctx, val);
                } else {
                    drop_owned_handles_table_only(resources, val);
                }
            }
            return Err((err, false));
        }
    }

    borrow_guard.release();
    Ok(lifted)
}

/// Prepares flattened core WebAssembly arguments for an asynchronous `canon lift` call,
/// returning `(core_args, borrow_guard, arg_transfers)` and rolling back any partial `own<R>`
/// transfers on error.
pub(crate) fn prepare_lifted_args<T>(
    ctx: &mut StoreContextMut<'_, T>,
    func_ty: &ComponentFuncType,
    opts: &NativeCanonOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    args: &[ComponentVal],
) -> Result<(Vec<Val>, ActiveCallScope, OwnTransferJournal)> {
    if args.len() != func_ty.params.len() {
        return Err(component_err(ComponentError::canon(format!(
            "argument count mismatch: expected {}, got {}",
            func_ty.params.len(),
            args.len()
        ))));
    }

    let mut borrow_guard = ActiveCallScope::new(Arc::clone(resources));
    let mut arg_transfers = OwnTransferJournal::default();

    let flat_param_types: Vec<CoreValType> = func_ty
        .params
        .iter()
        .flat_map(|(_, t)| flat_types(t))
        .collect();

    let core_args_res: Result<Vec<Val>> = if flat_param_types.len() > MAX_FLAT_PARAMS {
        let param_tys: Vec<ValType> = func_ty.params.iter().map(|(_, t)| t.clone()).collect();
        let tuple_ty = ValType::Tuple(param_tys);
        let tuple_val = ComponentVal::Tuple(args.to_vec());
        (|| -> Result<Vec<Val>> {
            let size = byte_size(&tuple_ty).map_err(component_err)?;
            let align = alignment(&tuple_ty);
            let ptr = alloc_guest(&mut *ctx, opts, align, size)?;
            store_to_memory_inner(
                ctx,
                opts,
                resources,
                borrow_guard.scope_mut(),
                &mut arg_transfers,
                ptr,
                &tuple_ty,
                &tuple_val,
            )?;
            Ok(vec![Val::I32(ptr as i32)])
        })()
    } else {
        let mut out = Vec::with_capacity(flat_param_types.len());
        let mut res = Ok(());
        for ((_, ty), val) in func_ty.params.iter().zip(args.iter()) {
            if let Err(err) = lower_flat_inner(
                ctx,
                opts,
                resources,
                borrow_guard.scope_mut(),
                &mut arg_transfers,
                ty,
                val,
                &mut out,
            ) {
                res = Err(err);
                break;
            }
        }
        res.map(|()| out)
    };

    match core_args_res {
        Ok(core_args) => Ok((core_args, borrow_guard, arg_transfers)),
        Err(err) => {
            borrow_guard.release();
            arg_transfers.rollback(resources);
            Err(err)
        }
    }
}

/// Lifts the raw core return values of an asynchronous `canon lift` call before any asynchronous
/// `post-return` cleanup executes.
pub(crate) fn lift_lifted_results<T>(
    ctx: &StoreContextMut<'_, T>,
    func_ty: &ComponentFuncType,
    opts: &NativeCanonOptions,
    resources: &NativeResources<T>,
    raw_results: &[Val],
) -> Result<Option<ComponentVal>> {
    let table = resources.table();
    if let Some(res_ty) = &func_ty.result {
        let flat_res_types = flat_types(res_ty);
        let mut result_borrow_scope = CallBorrowScope::new();
        let mut res_transfers = OwnTransferJournal::default();
        let val_res = if flat_res_types.len() > MAX_FLAT_RESULTS {
            if raw_results.len() != 1 {
                Err(component_err(ComponentError::canon(format!(
                    "expected 1 core return pointer, got {}",
                    raw_results.len()
                ))))
            } else {
                expect_i32(raw_results[0]).and_then(|raw| {
                    load_from_memory_inner(
                        ctx.as_context(),
                        opts,
                        table,
                        &mut result_borrow_scope,
                        &mut res_transfers,
                        raw as u32,
                        res_ty,
                    )
                })
            }
        } else {
            let mut cursor = FlatCursor::new(raw_results);
            lift_flat_inner(
                ctx.as_context(),
                opts,
                table,
                &mut result_borrow_scope,
                &mut res_transfers,
                res_ty,
                &mut cursor,
            )
            .and_then(|v| {
                cursor.ensure_empty()?;
                Ok(v)
            })
        };
        release_borrow_scope(table, &mut result_borrow_scope);
        match val_res {
            Ok(val) => Ok(Some(val)),
            Err(err) => {
                res_transfers.rollback(table);
                Err(err)
            }
        }
    } else {
        if !raw_results.is_empty() {
            return Err(component_err(ComponentError::canon(format!(
                "expected 0 core return values for void component function, got {}",
                raw_results.len()
            ))));
        }
        Ok(None)
    }
}

/// Lifts core arguments for a `canon lower` call from a guest into a component or host function,
/// returning `(lifted_args, optional_retptr)`.
///
/// If lifting any argument fails, every `own<R>` transfer and borrow created for earlier arguments
/// is rolled back atomically before returning `Err`.
pub fn lift_lowered_args(
    store: impl AsContext,
    func_ty: &ComponentFuncType,
    opts: &NativeCanonOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    core_args: &[Val],
) -> Result<(Vec<ComponentVal>, Option<u32>)> {
    let (args, retptr, _journal) =
        lift_lowered_args_journaled(store, func_ty, opts, resources, borrow_scope, core_args)?;
    Ok((args, retptr))
}

/// Internal variant of [`lift_lowered_args`] also returning the [`OwnTransferJournal`] so a
/// `canon lower` trampoline forwarding to a nested component can roll back ownership transfers if
/// the nested callee fails before entering its core function.
pub(crate) fn lift_lowered_args_journaled(
    store: impl AsContext,
    func_ty: &ComponentFuncType,
    opts: &NativeCanonOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    core_args: &[Val],
) -> Result<(Vec<ComponentVal>, Option<u32>, OwnTransferJournal)> {
    lift_lowered_args_with_limit(
        store,
        func_ty,
        opts,
        resources,
        borrow_scope,
        core_args,
        MAX_FLAT_PARAMS,
        false,
    )
}

/// Lifts core arguments for an async `canon lower` call using [`MAX_FLAT_ASYNC_PARAMS`] (`4`) and
/// a trailing `retptr` iff `func_ty.result` flattens to one or more core slots, recording every
/// resource and async handle transfer in a single [`OwnTransferJournal`].
pub(crate) fn lift_async_lowered_args_journaled(
    store: impl AsContext,
    func_ty: &ComponentFuncType,
    opts: &NativeCanonOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    core_args: &[Val],
) -> Result<(Vec<ComponentVal>, Option<u32>, OwnTransferJournal)> {
    lift_lowered_args_with_limit(
        store,
        func_ty,
        opts,
        resources,
        borrow_scope,
        core_args,
        MAX_FLAT_ASYNC_PARAMS,
        true,
    )
}

/// Associates `resources` with `async_state` via a per-instance weak reference stored directly
/// on [`ResourceTable`] (O(1), zero global lock contention).
pub(crate) fn register_resource_async_state(
    resources: &Arc<Mutex<ResourceTable>>,
    async_state: &Arc<Mutex<AsyncStateTable>>,
) {
    if let Ok(mut guard) = resources.lock() {
        guard.set_async_state(Arc::downgrade(async_state));
    }
}

/// Looks up the [`AsyncStateTable`] associated with `resources` in O(1) via its per-instance slot.
pub(crate) fn async_state_for_resources(
    resources: &Arc<Mutex<ResourceTable>>,
) -> Option<Arc<Mutex<AsyncStateTable>>> {
    resources.lock().ok()?.async_state()
}

#[allow(clippy::too_many_arguments)]
fn lift_lowered_args_with_limit(
    store: impl AsContext,
    func_ty: &ComponentFuncType,
    opts: &NativeCanonOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    core_args: &[Val],
    max_flat_params: usize,
    is_async_lower: bool,
) -> Result<(Vec<ComponentVal>, Option<u32>, OwnTransferJournal)> {
    let ctx = store.as_context();
    let flat_param_types: Vec<CoreValType> = func_ty
        .params
        .iter()
        .flat_map(|(_, t)| flat_types(t))
        .collect();
    let flat_res_types = func_ty.result.as_ref().map_or_else(Vec::new, flat_types);
    let has_retptr = if is_async_lower {
        !flat_res_types.is_empty()
    } else {
        flat_res_types.len() > MAX_FLAT_RESULTS
    };

    let mut transfers = OwnTransferJournal::default();
    let lifted = (|| -> Result<(Vec<ComponentVal>, Option<u32>)> {
        let mut cursor = FlatCursor::new(core_args);
        let args = if flat_param_types.len() > max_flat_params {
            let ptr = expect_i32(cursor.next_val()?)? as u32;
            let param_tys: Vec<ValType> = func_ty.params.iter().map(|(_, t)| t.clone()).collect();
            let tuple_ty = ValType::Tuple(param_tys);
            let ComponentVal::Tuple(elems) = load_from_memory_inner(
                ctx,
                opts,
                resources,
                borrow_scope,
                &mut transfers,
                ptr,
                &tuple_ty,
            )?
            else {
                unreachable!()
            };
            elems
        } else {
            let mut out = Vec::with_capacity(func_ty.params.len());
            for (_, ty) in &func_ty.params {
                out.push(lift_flat_inner(
                    ctx,
                    opts,
                    resources,
                    borrow_scope,
                    &mut transfers,
                    ty,
                    &mut cursor,
                )?);
            }
            out
        };

        let retptr = if has_retptr {
            Some(expect_i32(cursor.next_val()?)? as u32)
        } else {
            None
        };
        cursor.ensure_empty()?;
        Ok((args, retptr))
    })();

    match lifted {
        Ok((args, retptr)) => Ok((args, retptr, transfers)),
        Err(err) => {
            release_borrow_scope(resources, borrow_scope);
            transfers.rollback(resources);
            Err(err)
        }
    }
}

/// Lowers the result of an async `canon lower` call into `retptr` (when `func_ty.result` has at
/// least one flat slot), exhaustively checking declared vs actual result shape and rolling back
/// transfers / dropping returned owned handles on failure.
pub(crate) fn lower_async_lowered_result_with_native_resources<T>(
    mut store: impl AsContextMut<Data = T>,
    func_ty: &ComponentFuncType,
    opts: &NativeCanonOptions,
    resources: &NativeResources<T>,
    retptr: Option<u32>,
    result: Option<ComponentVal>,
) -> Result<()> {
    let mut ctx = store.as_context_mut();
    let table = resources.table();
    let mut temp_scope = CallBorrowScope::new();
    let mut transfers = OwnTransferJournal::default();
    let out = match (&func_ty.result, retptr, result.as_ref()) {
        (None, None, None) => Ok(()),
        (None, Some(_), None) => Err(component_err(ComponentError::canon(
            "unexpected return pointer for void async canon lower",
        ))),
        (None, _, Some(_)) => Err(component_err(ComponentError::canon(
            "void component function returned a value",
        ))),
        (Some(_), _, None) => Err(component_err(ComponentError::canon(
            "non-void component function returned no value",
        ))),
        (Some(res_ty), Some(ptr), Some(val)) => store_to_memory_inner(
            &mut ctx,
            opts,
            table,
            &mut temp_scope,
            &mut transfers,
            ptr,
            res_ty,
            val,
        ),
        (Some(res_ty), None, Some(val)) => {
            if flat_types(res_ty).is_empty() {
                let mut core_out = Vec::new();
                lower_flat_inner(
                    &mut ctx,
                    opts,
                    table,
                    &mut temp_scope,
                    &mut transfers,
                    res_ty,
                    val,
                    &mut core_out,
                )
            } else {
                Err(component_err(ComponentError::canon(
                    "async canon lower missing return pointer for non-void result",
                )))
            }
        }
    };
    release_borrow_scope(table, &mut temp_scope);
    if out.is_err() {
        transfers.rollback(table);
        if let Some(val) = result.as_ref() {
            resources.drop_owned_handles_in_val(&mut ctx, val);
        }
    }
    out
}

/// Lowers the result of a `canon lower` call back into guest core return values or `retptr`.
///
/// If lowering fails (for example, writing the return area traps out-of-bounds or `cabi_realloc`
/// traps), any partial `own<R>` transfers are rolled back and any returned `ComponentVal::Own`
/// handles are dropped cleanly so host resources are not leaked.
pub fn lower_lowered_result(
    mut store: impl AsContextMut,
    func_ty: &ComponentFuncType,
    opts: &NativeCanonOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    retptr: Option<u32>,
    result: Option<ComponentVal>,
) -> Result<Vec<Val>> {
    let mut ctx = store.as_context_mut();
    lower_lowered_result_core(&mut ctx, func_ty, opts, resources, None, retptr, result)
}

/// Internal variant of [`lower_lowered_result`] with full [`NativeResources`] access so store-aware
/// host destructors (e.g. WASI `fd_close`) and guest destructors run if lowering the return value
/// fails.
pub(crate) fn lower_lowered_result_with_native_resources<T>(
    mut store: impl AsContextMut<Data = T>,
    func_ty: &ComponentFuncType,
    opts: &NativeCanonOptions,
    resources: &NativeResources<T>,
    retptr: Option<u32>,
    result: Option<ComponentVal>,
) -> Result<Vec<Val>> {
    let mut ctx = store.as_context_mut();
    lower_lowered_result_core(
        &mut ctx,
        func_ty,
        opts,
        resources.table(),
        Some(resources),
        retptr,
        result,
    )
}

fn lower_lowered_result_core<T>(
    ctx: &mut StoreContextMut<'_, T>,
    func_ty: &ComponentFuncType,
    opts: &NativeCanonOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    native_resources: Option<&NativeResources<T>>,
    retptr: Option<u32>,
    result: Option<ComponentVal>,
) -> Result<Vec<Val>> {
    let mut temp_scope = CallBorrowScope::new();
    let mut transfers = OwnTransferJournal::default();
    let out = match (&func_ty.result, result.as_ref()) {
        (None, None) => Ok(Vec::new()),
        (None, Some(_)) => Err(component_err(ComponentError::canon(
            "void component function returned a value",
        ))),
        (Some(_), None) => Err(component_err(ComponentError::canon(
            "non-void component function returned no value",
        ))),
        (Some(res_ty), Some(val)) => {
            if let Some(ptr) = retptr {
                store_to_memory_inner(
                    ctx,
                    opts,
                    resources,
                    &mut temp_scope,
                    &mut transfers,
                    ptr,
                    res_ty,
                    val,
                )
                .map(|()| Vec::new())
            } else {
                let mut core_out = Vec::new();
                lower_flat_inner(
                    ctx,
                    opts,
                    resources,
                    &mut temp_scope,
                    &mut transfers,
                    res_ty,
                    val,
                    &mut core_out,
                )
                .map(|()| core_out)
            }
        }
    };
    release_borrow_scope(resources, &mut temp_scope);
    if out.is_err() {
        transfers.rollback(resources);
        if let Some(val) = result.as_ref() {
            if let Some(nr) = native_resources {
                nr.drop_owned_handles_in_val(&mut *ctx, val);
            } else {
                drop_owned_handles_table_only(resources, val);
            }
        }
    }
    out
}

// -----------------------------------------------------------------------------
// Flat Value Lifting & Lowering
// -----------------------------------------------------------------------------

/// Cursor iterating over flattened core WebAssembly [`Val`]s during lifting.
pub struct FlatCursor<'a> {
    slice: &'a [Val],
    pos: usize,
}

impl<'a> FlatCursor<'a> {
    /// Creates a new cursor at offset 0 of `slice`.
    pub fn new(slice: &'a [Val]) -> Self {
        Self { slice, pos: 0 }
    }

    /// Reads the next core value or returns a Canonical ABI error if exhausted.
    pub fn next_val(&mut self) -> Result<Val> {
        let v = *self.slice.get(self.pos).ok_or_else(|| {
            component_err(ComponentError::canon("unexpected end of flat core values"))
        })?;
        self.pos += 1;
        Ok(v)
    }

    #[inline]
    fn skip(&mut self, count: usize) -> Result<()> {
        let end = self.pos.checked_add(count).ok_or_else(|| {
            component_err(ComponentError::canon("flat core value cursor overflow"))
        })?;
        if end > self.slice.len() {
            return Err(component_err(ComponentError::canon(
                "unexpected end of flat core values",
            )));
        }
        self.pos = end;
        Ok(())
    }

    /// Verifies that all core values were consumed.
    pub fn ensure_empty(&self) -> Result<()> {
        if self.pos != self.slice.len() {
            return Err(component_err(ComponentError::canon(format!(
                "unconsumed {} flat core value(s)",
                self.slice.len() - self.pos
            ))));
        }
        Ok(())
    }
}

/// Lifts a single [`ComponentVal`] of type `ty` from flattened core WebAssembly values.
pub fn lift_flat(
    store: impl AsContext,
    opts: &NativeCanonOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    ty: &ValType,
    cursor: &mut FlatCursor<'_>,
) -> Result<ComponentVal> {
    let mut transfers = OwnTransferJournal::default();
    let res = lift_flat_inner(
        store.as_context(),
        opts,
        resources,
        borrow_scope,
        &mut transfers,
        ty,
        cursor,
    );
    if res.is_err() {
        transfers.rollback(resources);
    }
    res
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn lift_flat_journaled(
    store: impl AsContext,
    opts: &NativeCanonOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    transfers: &mut OwnTransferJournal,
    ty: &ValType,
    cursor: &mut FlatCursor<'_>,
) -> Result<ComponentVal> {
    lift_flat_inner(
        store.as_context(),
        opts,
        resources,
        borrow_scope,
        transfers,
        ty,
        cursor,
    )
}

fn flat_type_count(ty: &ValType) -> usize {
    match ty {
        ValType::Bool
        | ValType::S8
        | ValType::U8
        | ValType::S16
        | ValType::U16
        | ValType::S32
        | ValType::U32
        | ValType::S64
        | ValType::U64
        | ValType::F32
        | ValType::F64
        | ValType::Char
        | ValType::Enum(_)
        | ValType::Own(_)
        | ValType::Borrow(_)
        | ValType::Future(_)
        | ValType::Stream(_)
        | ValType::ErrorContext => 1,
        ValType::String | ValType::List(_) => 2,
        ValType::Flags(labels) => flags_u32_count(labels.len()),
        ValType::Record(fields) => fields.iter().map(|(_, t)| flat_type_count(t)).sum(),
        ValType::Tuple(elems) => elems.iter().map(flat_type_count).sum(),
        ValType::Option(inner) => 1 + flat_type_count(inner),
        ValType::Result { ok, err } => {
            1 + ok
                .as_deref()
                .map_or(0, flat_type_count)
                .max(err.as_deref().map_or(0, flat_type_count))
        }
        ValType::Variant(cases) => {
            1 + cases
                .iter()
                .map(|c| c.ty.as_ref().map_or(0, flat_type_count))
                .max()
                .unwrap_or(0)
        }
    }
}

#[inline]
fn is_single_i32_flat_type(ty: &ValType) -> bool {
    matches!(
        ty,
        ValType::Bool
            | ValType::S8
            | ValType::U8
            | ValType::S16
            | ValType::U16
            | ValType::S32
            | ValType::U32
            | ValType::Char
            | ValType::Own(_)
            | ValType::Borrow(_)
            | ValType::Future(_)
            | ValType::Stream(_)
            | ValType::ErrorContext
    )
}

#[inline]
fn coerce_joined_i32_val(v: Val) -> Result<Val> {
    match v {
        Val::I32(x) => Ok(Val::I32(x)),
        Val::I64(x) => Ok(Val::I32(x as i32)),
        other => Err(component_err(ComponentError::canon(format!(
            "expected i32-compatible joined flat value, got {other:?}"
        )))),
    }
}

fn lift_flat_inner<T>(
    ctx: StoreContext<'_, T>,
    opts: &NativeCanonOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    transfers: &mut OwnTransferJournal,
    ty: &ValType,
    cursor: &mut FlatCursor<'_>,
) -> Result<ComponentVal> {
    match ty {
        ValType::Bool => Ok(ComponentVal::Bool(expect_i32(cursor.next_val()?)? != 0)),
        ValType::S8 => Ok(ComponentVal::S8(expect_i32(cursor.next_val()?)? as i8)),
        ValType::U8 => Ok(ComponentVal::U8(expect_i32(cursor.next_val()?)? as u8)),
        ValType::S16 => Ok(ComponentVal::S16(expect_i32(cursor.next_val()?)? as i16)),
        ValType::U16 => Ok(ComponentVal::U16(expect_i32(cursor.next_val()?)? as u16)),
        ValType::S32 => Ok(ComponentVal::S32(expect_i32(cursor.next_val()?)?)),
        ValType::U32 => Ok(ComponentVal::U32(expect_i32(cursor.next_val()?)? as u32)),
        ValType::S64 => Ok(ComponentVal::S64(expect_i64(cursor.next_val()?)?)),
        ValType::U64 => Ok(ComponentVal::U64(expect_i64(cursor.next_val()?)? as u64)),
        ValType::F32 => Ok(ComponentVal::F32(canonicalize_f32(expect_f32(
            cursor.next_val()?,
        )?))),
        ValType::F64 => Ok(ComponentVal::F64(canonicalize_f64(expect_f64(
            cursor.next_val()?,
        )?))),
        ValType::Char => {
            let code = expect_i32(cursor.next_val()?)? as u32;
            let ch = char::from_u32(code).ok_or_else(|| {
                component_err(ComponentError::canon(format!(
                    "invalid Unicode scalar value 0x{code:x} for char"
                )))
            })?;
            Ok(ComponentVal::Char(ch))
        }
        ValType::Future(elem) => {
            let raw_handle = expect_i32(cursor.next_val()?)? as u32;
            let moved = lift_future_handle(opts, transfers, elem.as_deref(), raw_handle)?;
            Ok(ComponentVal::Future(moved))
        }
        ValType::Stream(elem) => {
            let raw_handle = expect_i32(cursor.next_val()?)? as u32;
            let moved = lift_stream_handle(opts, transfers, elem.as_deref(), raw_handle)?;
            Ok(ComponentVal::Stream(moved))
        }
        ValType::ErrorContext => {
            let raw_handle = expect_i32(cursor.next_val()?)? as u32;
            let cloned = lift_error_context_handle(opts, transfers, raw_handle)?;
            Ok(ComponentVal::ErrorContext(cloned))
        }
        ValType::String => {
            let ptr = expect_i32(cursor.next_val()?)? as u32;
            let len = expect_i32(cursor.next_val()?)? as u32;
            let s = load_string(ctx, opts, ptr, len)?;
            Ok(ComponentVal::String(s))
        }
        ValType::List(elem_ty) => {
            let ptr = expect_i32(cursor.next_val()?)? as u32;
            let len = expect_i32(cursor.next_val()?)? as u32;
            let items = load_list(
                ctx,
                opts,
                resources,
                borrow_scope,
                transfers,
                ptr,
                len,
                elem_ty,
            )?;
            Ok(ComponentVal::List(items))
        }
        ValType::Record(fields) => {
            let mut out = Vec::with_capacity(fields.len());
            for (name, fty) in fields {
                let v =
                    lift_flat_inner(ctx, opts, resources, borrow_scope, transfers, fty, cursor)?;
                out.push((name.clone(), v));
            }
            Ok(ComponentVal::Record(out))
        }
        ValType::Tuple(elems) => {
            let mut out = Vec::with_capacity(elems.len());
            for ety in elems {
                out.push(lift_flat_inner(
                    ctx,
                    opts,
                    resources,
                    borrow_scope,
                    transfers,
                    ety,
                    cursor,
                )?);
            }
            Ok(ComponentVal::Tuple(out))
        }
        ValType::Flags(labels) => {
            let count = flags_u32_count(labels.len());
            let mut words = Vec::with_capacity(count);
            for i in 0..count {
                let mut w = expect_i32(cursor.next_val()?)? as u32;
                if i + 1 == count {
                    let rem = labels.len() % 32;
                    if rem != 0 {
                        w &= (1u32 << rem) - 1;
                    }
                }
                words.push(w);
            }
            Ok(ComponentVal::Flags(words))
        }
        ValType::Enum(cases) => {
            let disc = expect_i32(cursor.next_val()?)? as u32;
            let name = cases.get(disc as usize).ok_or_else(|| {
                component_err(ComponentError::canon(format!(
                    "enum discriminant {disc} out of bounds (have {} cases)",
                    cases.len()
                )))
            })?;
            Ok(ComponentVal::Enum {
                discriminant: disc,
                name: name.clone(),
            })
        }
        ValType::Variant(cases) => {
            let disc = expect_i32(cursor.next_val()?)? as u32;
            let joined = flatten_variant_payload(cases.iter().map(|c| c.ty.as_ref()));
            let mut raw = Vec::with_capacity(joined.len());
            for _ in 0..joined.len() {
                raw.push(cursor.next_val()?);
            }
            let case = cases.get(disc as usize).ok_or_else(|| {
                component_err(ComponentError::canon(format!(
                    "variant discriminant {disc} out of bounds (have {} cases)",
                    cases.len()
                )))
            })?;
            let payload = lift_variant_flat_payload(
                ctx,
                opts,
                resources,
                borrow_scope,
                transfers,
                case.ty.as_ref(),
                &joined,
                &raw,
            )?;
            Ok(ComponentVal::Variant {
                discriminant: disc,
                name: case.name.clone(),
                payload: payload.map(Box::new),
            })
        }
        ValType::Option(inner) => {
            let disc = expect_i32(cursor.next_val()?)? as u32;
            match disc {
                0 => {
                    cursor.skip(flat_type_count(inner))?;
                    Ok(ComponentVal::Option(None))
                }
                1 => {
                    let v = lift_flat_inner(
                        ctx,
                        opts,
                        resources,
                        borrow_scope,
                        transfers,
                        inner,
                        cursor,
                    )?;
                    Ok(ComponentVal::Option(Some(Box::new(v))))
                }
                _ => Err(component_err(ComponentError::canon(format!(
                    "option discriminant {disc} out of bounds (expected 0 or 1)"
                )))),
            }
        }
        ValType::Result { ok, err } => {
            let disc = expect_i32(cursor.next_val()?)? as u32;
            match disc {
                0 => {
                    let ok_len = ok.as_deref().map_or(0, flat_type_count);
                    let err_len = err.as_deref().map_or(0, flat_type_count);
                    let total_len = ok_len.max(err_len);
                    match ok.as_deref() {
                        None => {
                            cursor.skip(total_len)?;
                            Ok(ComponentVal::Result(Ok(None)))
                        }
                        Some(ok_ty) if is_single_i32_flat_type(ok_ty) => {
                            let raw0 = coerce_joined_i32_val(cursor.next_val()?)?;
                            cursor.skip(total_len - 1)?;
                            let one = [raw0];
                            let mut sub = FlatCursor::new(&one);
                            let v = lift_flat_inner(
                                ctx,
                                opts,
                                resources,
                                borrow_scope,
                                transfers,
                                ok_ty,
                                &mut sub,
                            )?;
                            Ok(ComponentVal::Result(Ok(Some(Box::new(v)))))
                        }
                        Some(ok_ty) => {
                            let joined = flatten_variant_payload([Some(ok_ty), err.as_deref()]);
                            let mut raw = Vec::with_capacity(joined.len());
                            for _ in 0..joined.len() {
                                raw.push(cursor.next_val()?);
                            }
                            let payload = lift_variant_flat_payload(
                                ctx,
                                opts,
                                resources,
                                borrow_scope,
                                transfers,
                                Some(ok_ty),
                                &joined,
                                &raw,
                            )?;
                            Ok(ComponentVal::Result(Ok(payload.map(Box::new))))
                        }
                    }
                }
                1 => {
                    let joined = flatten_variant_payload([ok.as_deref(), err.as_deref()]);
                    let mut raw = Vec::with_capacity(joined.len());
                    for _ in 0..joined.len() {
                        raw.push(cursor.next_val()?);
                    }
                    let payload = lift_variant_flat_payload(
                        ctx,
                        opts,
                        resources,
                        borrow_scope,
                        transfers,
                        err.as_deref(),
                        &joined,
                        &raw,
                    )?;
                    Ok(ComponentVal::Result(Err(payload.map(Box::new))))
                }
                _ => Err(component_err(ComponentError::canon(format!(
                    "result discriminant {disc} out of bounds (expected 0 or 1)"
                )))),
            }
        }
        ValType::Own(type_id) => {
            let raw_handle = expect_i32(cursor.next_val()?)? as u32;
            let handle = resources
                .lock()
                .map_err(|_| {
                    component_err(ComponentError::resource("resource table lock poisoned"))
                })?
                .transfer_own(*type_id, raw_handle)
                .map_err(component_err)?;
            transfers.record(*type_id, raw_handle, handle.table_id);
            Ok(ComponentVal::Own(handle))
        }
        ValType::Borrow(type_id) => {
            let raw_handle = expect_i32(cursor.next_val()?)? as u32;
            let (owner_id, handle) = resources
                .lock()
                .map_err(|_| {
                    component_err(ComponentError::resource("resource table lock poisoned"))
                })?
                .lend(*type_id, raw_handle)
                .map_err(component_err)?;
            borrow_scope.record_direct_lend(owner_id);
            Ok(ComponentVal::Borrow(handle))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn lift_variant_flat_payload<T>(
    ctx: StoreContext<'_, T>,
    opts: &NativeCanonOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    transfers: &mut OwnTransferJournal,
    payload_ty: Option<&ValType>,
    joined: &[CoreValType],
    raw: &[Val],
) -> Result<Option<ComponentVal>> {
    let Some(ty) = payload_ty else {
        return Ok(None);
    };
    let wanted = flat_types(ty);
    let mut coerced = Vec::with_capacity(wanted.len());
    for (i, &dst_ty) in wanted.iter().enumerate() {
        coerced.push(coerce_flat_from_joined(raw[i], joined[i], dst_ty)?);
    }
    let mut sub = FlatCursor::new(&coerced);
    let v = lift_flat_inner(ctx, opts, resources, borrow_scope, transfers, ty, &mut sub)?;
    sub.ensure_empty()?;
    Ok(Some(v))
}

/// Lowers a single [`ComponentVal`] of type `ty` into flattened core WebAssembly [`Val`]s.
pub fn lower_flat(
    mut store: impl AsContextMut,
    opts: &NativeCanonOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    ty: &ValType,
    val: &ComponentVal,
    out: &mut Vec<Val>,
) -> Result<()> {
    let mut ctx = store.as_context_mut();
    let mut transfers = OwnTransferJournal::default();
    let res = lower_flat_inner(
        &mut ctx,
        opts,
        resources,
        borrow_scope,
        &mut transfers,
        ty,
        val,
        out,
    );
    if res.is_err() {
        transfers.rollback(resources);
    }
    res
}

#[allow(clippy::too_many_arguments)]
fn lower_flat_inner<T>(
    store: &mut StoreContextMut<'_, T>,
    opts: &NativeCanonOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    transfers: &mut OwnTransferJournal,
    ty: &ValType,
    val: &ComponentVal,
    out: &mut Vec<Val>,
) -> Result<()> {
    match (ty, val) {
        (ValType::Bool, ComponentVal::Bool(b)) => out.push(Val::I32(i32::from(*b))),
        (ValType::S8, ComponentVal::S8(v)) => out.push(Val::I32(i32::from(*v))),
        (ValType::U8, ComponentVal::U8(v)) => out.push(Val::I32(i32::from(*v))),
        (ValType::S16, ComponentVal::S16(v)) => out.push(Val::I32(i32::from(*v))),
        (ValType::U16, ComponentVal::U16(v)) => out.push(Val::I32(i32::from(*v))),
        (ValType::S32, ComponentVal::S32(v)) => out.push(Val::I32(*v)),
        (ValType::U32, ComponentVal::U32(v)) => out.push(Val::I32(*v as i32)),
        (ValType::S64, ComponentVal::S64(v)) => out.push(Val::I64(*v)),
        (ValType::U64, ComponentVal::U64(v)) => out.push(Val::I64(*v as i64)),
        (ValType::F32, ComponentVal::F32(v)) => out.push(Val::F32(v.to_bits())),
        (ValType::F64, ComponentVal::F64(v)) => out.push(Val::F64(v.to_bits())),
        (ValType::Char, ComponentVal::Char(c)) => out.push(Val::I32(*c as u32 as i32)),
        (ValType::String, ComponentVal::String(s)) => {
            let (ptr, len) = store_string(&mut *store, opts, s)?;
            out.push(Val::I32(ptr as i32));
            out.push(Val::I32(len as i32));
        }
        (ValType::List(elem_ty), ComponentVal::List(items)) => {
            let (ptr, len) = store_list(
                store,
                opts,
                resources,
                borrow_scope,
                transfers,
                elem_ty,
                items,
            )?;
            out.push(Val::I32(ptr as i32));
            out.push(Val::I32(len as i32));
        }
        (ValType::Record(fields), ComponentVal::Record(vals)) => {
            if fields.len() != vals.len() {
                return Err(component_err(ComponentError::canon(
                    "record field count mismatch",
                )));
            }
            for ((expected_name, fty), (got_name, fval)) in fields.iter().zip(vals.iter()) {
                if expected_name != got_name {
                    return Err(component_err(ComponentError::canon(format!(
                        "record field name mismatch: expected '{expected_name}', got '{got_name}'"
                    ))));
                }
                lower_flat_inner(
                    store,
                    opts,
                    resources,
                    borrow_scope,
                    transfers,
                    fty,
                    fval,
                    out,
                )?;
            }
        }
        (ValType::Tuple(elems), ComponentVal::Tuple(vals)) => {
            if elems.len() != vals.len() {
                return Err(component_err(ComponentError::canon(
                    "tuple element count mismatch",
                )));
            }
            for (ety, eval) in elems.iter().zip(vals.iter()) {
                lower_flat_inner(
                    store,
                    opts,
                    resources,
                    borrow_scope,
                    transfers,
                    ety,
                    eval,
                    out,
                )?;
            }
        }
        (ValType::Flags(labels), ComponentVal::Flags(words)) => {
            let count = flags_u32_count(labels.len());
            for i in 0..count {
                let mut w = words.get(i).copied().unwrap_or(0);
                if i + 1 == count {
                    let rem = labels.len() % 32;
                    if rem != 0 {
                        w &= (1u32 << rem) - 1;
                    }
                }
                out.push(Val::I32(w as i32));
            }
        }
        (ValType::Enum(cases), ComponentVal::Enum { discriminant, .. }) => {
            if (*discriminant as usize) >= cases.len() {
                return Err(component_err(ComponentError::canon(format!(
                    "enum discriminant {discriminant} out of bounds"
                ))));
            }
            out.push(Val::I32(*discriminant as i32));
        }
        (
            ValType::Variant(cases),
            ComponentVal::Variant {
                discriminant,
                payload,
                ..
            },
        ) => {
            let case = cases.get(*discriminant as usize).ok_or_else(|| {
                component_err(ComponentError::canon(format!(
                    "variant discriminant {discriminant} out of bounds"
                )))
            })?;
            let joined = flatten_variant_payload(cases.iter().map(|c| c.ty.as_ref()));
            out.push(Val::I32(*discriminant as i32));
            lower_variant_flat_payload(
                store,
                opts,
                resources,
                borrow_scope,
                transfers,
                case.ty.as_ref(),
                payload.as_deref(),
                &joined,
                out,
            )?;
        }
        (ValType::Option(inner), ComponentVal::Option(opt)) => {
            let joined = flatten_variant_payload([None, Some(inner.as_ref())]);
            match opt {
                None => {
                    out.push(Val::I32(0));
                    for &ct in &joined {
                        out.push(zero_core_value(ct));
                    }
                }
                Some(v) => {
                    out.push(Val::I32(1));
                    lower_variant_flat_payload(
                        store,
                        opts,
                        resources,
                        borrow_scope,
                        transfers,
                        Some(inner.as_ref()),
                        Some(v.as_ref()),
                        &joined,
                        out,
                    )?;
                }
            }
        }
        (ValType::Result { ok, err }, ComponentVal::Result(res)) => {
            let joined = flatten_variant_payload([ok.as_deref(), err.as_deref()]);
            match res {
                Ok(v) => {
                    out.push(Val::I32(0));
                    lower_variant_flat_payload(
                        store,
                        opts,
                        resources,
                        borrow_scope,
                        transfers,
                        ok.as_deref(),
                        v.as_deref(),
                        &joined,
                        out,
                    )?;
                }
                Err(v) => {
                    out.push(Val::I32(1));
                    lower_variant_flat_payload(
                        store,
                        opts,
                        resources,
                        borrow_scope,
                        transfers,
                        err.as_deref(),
                        v.as_deref(),
                        &joined,
                        out,
                    )?;
                }
            }
        }
        (ValType::Own(type_id), ComponentVal::Own(h)) => {
            if !h.owned || h.type_id != *type_id {
                return Err(component_err(ComponentError::resource(
                    "own<R> value resource type or ownership mismatch",
                )));
            }
            let transferred = resources
                .lock()
                .map_err(|_| {
                    component_err(ComponentError::resource("resource table lock poisoned"))
                })?
                .transfer_own(*type_id, h.table_id)
                .map_err(component_err)?;
            transfers.record(*type_id, h.table_id, transferred.table_id);
            out.push(Val::I32(transferred.table_id as i32));
        }
        (ValType::Future(elem), ComponentVal::Future(h)) => {
            let moved = lower_future_handle(opts, transfers, elem.as_deref(), *h)?;
            out.push(Val::I32(moved as i32));
        }
        (ValType::Stream(elem), ComponentVal::Stream(h)) => {
            let moved = lower_stream_handle(opts, transfers, elem.as_deref(), *h)?;
            out.push(Val::I32(moved as i32));
        }
        (ValType::ErrorContext, ComponentVal::ErrorContext(h)) => {
            let cloned = lower_error_context_handle(opts, transfers, *h)?;
            out.push(Val::I32(cloned as i32));
        }
        (ValType::Borrow(type_id), ComponentVal::Borrow(h) | ComponentVal::Own(h)) => {
            if h.type_id != *type_id {
                return Err(component_err(ComponentError::resource(
                    "borrow<R> value resource type mismatch",
                )));
            }
            let core_val =
                lower_borrow_handle(opts, resources, borrow_scope, *type_id, h.table_id)?;
            out.push(Val::I32(core_val as i32));
        }
        _ => {
            return Err(component_err(ComponentError::canon(format!(
                "value/type mismatch during Canonical ABI lowering for type {ty:?}"
            ))));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn lower_variant_flat_payload<T>(
    store: &mut StoreContextMut<'_, T>,
    opts: &NativeCanonOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    transfers: &mut OwnTransferJournal,
    payload_ty: Option<&ValType>,
    payload_val: Option<&ComponentVal>,
    joined: &[CoreValType],
    out: &mut Vec<Val>,
) -> Result<()> {
    let mut lowered = Vec::new();
    let src_types = match (payload_ty, payload_val) {
        (None, None) => Vec::new(),
        (Some(ty), Some(val)) => {
            lower_flat_inner(
                store,
                opts,
                resources,
                borrow_scope,
                transfers,
                ty,
                val,
                &mut lowered,
            )?;
            flat_types(ty)
        }
        _ => {
            return Err(component_err(ComponentError::canon(
                "variant/result payload presence mismatch",
            )));
        }
    };
    for (i, &dst_ty) in joined.iter().enumerate() {
        if i < lowered.len() {
            out.push(coerce_flat_to_joined(lowered[i], src_types[i], dst_ty)?);
        } else {
            out.push(zero_core_value(dst_ty));
        }
    }
    Ok(())
}

fn lower_borrow_handle(
    opts: &NativeCanonOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    type_id: ResourceTypeId,
    source_handle: u32,
) -> Result<u32> {
    let owner_match = match (opts.target_instance_id, &opts.resource_owners) {
        (Some(target_id), Some(owners)) => {
            let owners_guard = owners.lock().map_err(|_| {
                component_err(ComponentError::resource("resource owner map poisoned"))
            })?;
            Some(owners_guard.get(&type_id).copied() == Some(target_id))
        }
        _ => None,
    };
    let mut guard = resources
        .lock()
        .map_err(|_| component_err(ComponentError::resource("resource table lock poisoned")))?;
    let pass_raw_rep = owner_match.unwrap_or_else(|| guard.is_locally_defined(type_id));
    if pass_raw_rep {
        let (owner_id, borrowed) = guard.lend(type_id, source_handle).map_err(component_err)?;
        borrow_scope.record_direct_lend(owner_id);
        Ok(borrowed.rep)
    } else {
        let borrowed = guard
            .create_borrow(type_id, source_handle)
            .map_err(component_err)?;
        borrow_scope.record_borrow_handle(type_id, borrowed.table_id);
        Ok(borrowed.table_id)
    }
}

// -----------------------------------------------------------------------------
// Linear Memory Loading & Storing (CanonicalABI.md)
// -----------------------------------------------------------------------------

/// Loads and lifts a [`ComponentVal`] of type `ty` from guest 32-bit linear memory at `ptr`.
pub fn load_from_memory(
    store: impl AsContext,
    opts: &NativeCanonOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    ptr: u32,
    ty: &ValType,
) -> Result<ComponentVal> {
    let mut transfers = OwnTransferJournal::default();
    let res = load_from_memory_inner(
        store.as_context(),
        opts,
        resources,
        borrow_scope,
        &mut transfers,
        ptr,
        ty,
    );
    if res.is_err() {
        transfers.rollback(resources);
    }
    res
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn load_from_memory_journaled(
    store: impl AsContext,
    opts: &NativeCanonOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    transfers: &mut OwnTransferJournal,
    ptr: u32,
    ty: &ValType,
) -> Result<ComponentVal> {
    load_from_memory_inner(
        store.as_context(),
        opts,
        resources,
        borrow_scope,
        transfers,
        ptr,
        ty,
    )
}

fn load_from_memory_inner<T>(
    ctx: StoreContext<'_, T>,
    opts: &NativeCanonOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    transfers: &mut OwnTransferJournal,
    ptr: u32,
    ty: &ValType,
) -> Result<ComponentVal> {
    let mem = require_memory(ctx, opts)?;
    let align = alignment(ty);
    let size = byte_size(ty).map_err(component_err)?;
    check_aligned_range(ctx, mem, ptr, align, size)?;

    match ty {
        ValType::Bool => Ok(ComponentVal::Bool(read_u8(ctx, mem, ptr)? != 0)),
        ValType::S8 => Ok(ComponentVal::S8(read_u8(ctx, mem, ptr)? as i8)),
        ValType::U8 => Ok(ComponentVal::U8(read_u8(ctx, mem, ptr)?)),
        ValType::S16 => Ok(ComponentVal::S16(read_u16(ctx, mem, ptr)? as i16)),
        ValType::U16 => Ok(ComponentVal::U16(read_u16(ctx, mem, ptr)?)),
        ValType::S32 => Ok(ComponentVal::S32(read_u32(ctx, mem, ptr)? as i32)),
        ValType::U32 => Ok(ComponentVal::U32(read_u32(ctx, mem, ptr)?)),
        ValType::S64 => Ok(ComponentVal::S64(read_u64(ctx, mem, ptr)? as i64)),
        ValType::U64 => Ok(ComponentVal::U64(read_u64(ctx, mem, ptr)?)),
        ValType::F32 => Ok(ComponentVal::F32(canonicalize_f32(read_u32(
            ctx, mem, ptr,
        )?))),
        ValType::F64 => Ok(ComponentVal::F64(canonicalize_f64(read_u64(
            ctx, mem, ptr,
        )?))),
        ValType::Char => {
            let code = read_u32(ctx, mem, ptr)?;
            let ch = char::from_u32(code).ok_or_else(|| {
                component_err(ComponentError::canon(format!(
                    "invalid Unicode scalar value 0x{code:x} for char"
                )))
            })?;
            Ok(ComponentVal::Char(ch))
        }
        ValType::Future(elem) => {
            let raw_handle = read_u32(ctx, mem, ptr)?;
            let moved = lift_future_handle(opts, transfers, elem.as_deref(), raw_handle)?;
            Ok(ComponentVal::Future(moved))
        }
        ValType::Stream(elem) => {
            let raw_handle = read_u32(ctx, mem, ptr)?;
            let moved = lift_stream_handle(opts, transfers, elem.as_deref(), raw_handle)?;
            Ok(ComponentVal::Stream(moved))
        }
        ValType::ErrorContext => {
            let raw_handle = read_u32(ctx, mem, ptr)?;
            let cloned = lift_error_context_handle(opts, transfers, raw_handle)?;
            Ok(ComponentVal::ErrorContext(cloned))
        }
        ValType::String => {
            let data_ptr = read_u32(ctx, mem, ptr)?;
            let data_len = read_u32(ctx, mem, checked_ptr_add(ptr, 4)?)?;
            Ok(ComponentVal::String(load_string(
                ctx, opts, data_ptr, data_len,
            )?))
        }
        ValType::List(elem_ty) => {
            let data_ptr = read_u32(ctx, mem, ptr)?;
            let data_len = read_u32(ctx, mem, checked_ptr_add(ptr, 4)?)?;
            let items = load_list(
                ctx,
                opts,
                resources,
                borrow_scope,
                transfers,
                data_ptr,
                data_len,
                elem_ty,
            )?;
            Ok(ComponentVal::List(items))
        }
        ValType::Record(fields) => {
            let (offsets, _, _) =
                elem_offsets(fields.iter().map(|(_, t)| t)).map_err(component_err)?;
            let mut out = Vec::with_capacity(fields.len());
            for ((name, fty), off) in fields.iter().zip(offsets) {
                let field_ptr = checked_ptr_add(ptr, off)?;
                let v = load_from_memory_inner(
                    ctx,
                    opts,
                    resources,
                    borrow_scope,
                    transfers,
                    field_ptr,
                    fty,
                )?;
                out.push((name.clone(), v));
            }
            Ok(ComponentVal::Record(out))
        }
        ValType::Tuple(elems) => {
            let (offsets, _, _) = elem_offsets(elems.iter()).map_err(component_err)?;
            let mut out = Vec::with_capacity(elems.len());
            for (ety, off) in elems.iter().zip(offsets) {
                let elem_ptr = checked_ptr_add(ptr, off)?;
                out.push(load_from_memory_inner(
                    ctx,
                    opts,
                    resources,
                    borrow_scope,
                    transfers,
                    elem_ptr,
                    ety,
                )?);
            }
            Ok(ComponentVal::Tuple(out))
        }
        ValType::Flags(labels) => {
            let words = load_flags_mem(ctx, mem, ptr, labels.len())?;
            Ok(ComponentVal::Flags(words))
        }
        ValType::Enum(cases) => {
            let disc = load_discriminant(ctx, mem, ptr, cases.len())?;
            let name = cases.get(disc as usize).ok_or_else(|| {
                component_err(ComponentError::canon(format!(
                    "enum discriminant {disc} out of bounds (have {} cases)",
                    cases.len()
                )))
            })?;
            Ok(ComponentVal::Enum {
                discriminant: disc,
                name: name.clone(),
            })
        }
        ValType::Variant(cases) => {
            let disc = load_discriminant(ctx, mem, ptr, cases.len())?;
            let case = cases.get(disc as usize).ok_or_else(|| {
                component_err(ComponentError::canon(format!(
                    "variant discriminant {disc} out of bounds (have {} cases)",
                    cases.len()
                )))
            })?;
            let payload_off =
                variant_payload_offset(cases.len(), cases.iter().map(|c| c.ty.as_ref()))
                    .map_err(component_err)?;
            let payload = match &case.ty {
                None => None,
                Some(pty) => Some(Box::new(load_from_memory_inner(
                    ctx,
                    opts,
                    resources,
                    borrow_scope,
                    transfers,
                    checked_ptr_add(ptr, payload_off)?,
                    pty,
                )?)),
            };
            Ok(ComponentVal::Variant {
                discriminant: disc,
                name: case.name.clone(),
                payload,
            })
        }
        ValType::Option(inner) => {
            let disc = load_discriminant(ctx, mem, ptr, 2)?;
            match disc {
                0 => Ok(ComponentVal::Option(None)),
                1 => {
                    let payload_off = variant_payload_offset(2, [None, Some(inner.as_ref())])
                        .map_err(component_err)?;
                    let v = load_from_memory_inner(
                        ctx,
                        opts,
                        resources,
                        borrow_scope,
                        transfers,
                        checked_ptr_add(ptr, payload_off)?,
                        inner,
                    )?;
                    Ok(ComponentVal::Option(Some(Box::new(v))))
                }
                _ => Err(component_err(ComponentError::canon(format!(
                    "option discriminant {disc} out of bounds (expected 0 or 1)"
                )))),
            }
        }
        ValType::Result { ok, err } => {
            let disc = load_discriminant(ctx, mem, ptr, 2)?;
            let payload_off = variant_payload_offset(2, [ok.as_deref(), err.as_deref()])
                .map_err(component_err)?;
            match disc {
                0 => {
                    let payload = match ok.as_deref() {
                        None => None,
                        Some(ty) => Some(Box::new(load_from_memory_inner(
                            ctx,
                            opts,
                            resources,
                            borrow_scope,
                            transfers,
                            checked_ptr_add(ptr, payload_off)?,
                            ty,
                        )?)),
                    };
                    Ok(ComponentVal::Result(Ok(payload)))
                }
                1 => {
                    let payload = match err.as_deref() {
                        None => None,
                        Some(ty) => Some(Box::new(load_from_memory_inner(
                            ctx,
                            opts,
                            resources,
                            borrow_scope,
                            transfers,
                            checked_ptr_add(ptr, payload_off)?,
                            ty,
                        )?)),
                    };
                    Ok(ComponentVal::Result(Err(payload)))
                }
                _ => Err(component_err(ComponentError::canon(format!(
                    "result discriminant {disc} out of bounds (expected 0 or 1)"
                )))),
            }
        }
        ValType::Own(type_id) => {
            let raw_handle = read_u32(ctx, mem, ptr)?;
            let handle = resources
                .lock()
                .map_err(|_| {
                    component_err(ComponentError::resource("resource table lock poisoned"))
                })?
                .transfer_own(*type_id, raw_handle)
                .map_err(component_err)?;
            transfers.record(*type_id, raw_handle, handle.table_id);
            Ok(ComponentVal::Own(handle))
        }
        ValType::Borrow(type_id) => {
            let raw_handle = read_u32(ctx, mem, ptr)?;
            let (owner_id, handle) = resources
                .lock()
                .map_err(|_| {
                    component_err(ComponentError::resource("resource table lock poisoned"))
                })?
                .lend(*type_id, raw_handle)
                .map_err(component_err)?;
            borrow_scope.record_direct_lend(owner_id);
            Ok(ComponentVal::Borrow(handle))
        }
    }
}

/// Lowers and stores a [`ComponentVal`] of type `ty` into guest 32-bit linear memory at `ptr`.
pub fn store_to_memory(
    mut store: impl AsContextMut,
    opts: &NativeCanonOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    ptr: u32,
    ty: &ValType,
    val: &ComponentVal,
) -> Result<()> {
    let mut ctx = store.as_context_mut();
    let mut transfers = OwnTransferJournal::default();
    let res = store_to_memory_inner(
        &mut ctx,
        opts,
        resources,
        borrow_scope,
        &mut transfers,
        ptr,
        ty,
        val,
    );
    if res.is_err() {
        transfers.rollback(resources);
    }
    res
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn store_to_memory_journaled(
    mut store: impl AsContextMut,
    opts: &NativeCanonOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    transfers: &mut OwnTransferJournal,
    ptr: u32,
    ty: &ValType,
    val: &ComponentVal,
) -> Result<()> {
    let mut ctx = store.as_context_mut();
    store_to_memory_inner(
        &mut ctx,
        opts,
        resources,
        borrow_scope,
        transfers,
        ptr,
        ty,
        val,
    )
}

#[allow(clippy::too_many_arguments)]
fn store_to_memory_inner<T>(
    store: &mut StoreContextMut<'_, T>,
    opts: &NativeCanonOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    transfers: &mut OwnTransferJournal,
    ptr: u32,
    ty: &ValType,
    val: &ComponentVal,
) -> Result<()> {
    let mem = require_memory(&*store, opts)?;
    let align = alignment(ty);
    let size = byte_size(ty).map_err(component_err)?;
    check_aligned_range(&*store, mem, ptr, align, size)?;

    match (ty, val) {
        (ValType::Bool, ComponentVal::Bool(b)) => {
            write_bytes(&mut *store, mem, ptr, &[u8::from(*b)])
        }
        (ValType::S8, ComponentVal::S8(v)) => write_bytes(&mut *store, mem, ptr, &[*v as u8]),
        (ValType::U8, ComponentVal::U8(v)) => write_bytes(&mut *store, mem, ptr, &[*v]),
        (ValType::S16, ComponentVal::S16(v)) => {
            write_bytes(&mut *store, mem, ptr, &v.to_le_bytes())
        }
        (ValType::U16, ComponentVal::U16(v)) => {
            write_bytes(&mut *store, mem, ptr, &v.to_le_bytes())
        }
        (ValType::S32, ComponentVal::S32(v)) => {
            write_bytes(&mut *store, mem, ptr, &v.to_le_bytes())
        }
        (ValType::U32, ComponentVal::U32(v)) => {
            write_bytes(&mut *store, mem, ptr, &v.to_le_bytes())
        }
        (ValType::S64, ComponentVal::S64(v)) => {
            write_bytes(&mut *store, mem, ptr, &v.to_le_bytes())
        }
        (ValType::U64, ComponentVal::U64(v)) => {
            write_bytes(&mut *store, mem, ptr, &v.to_le_bytes())
        }
        (ValType::F32, ComponentVal::F32(v)) => {
            write_bytes(&mut *store, mem, ptr, &v.to_bits().to_le_bytes())
        }
        (ValType::F64, ComponentVal::F64(v)) => {
            write_bytes(&mut *store, mem, ptr, &v.to_bits().to_le_bytes())
        }
        (ValType::Char, ComponentVal::Char(c)) => {
            write_bytes(&mut *store, mem, ptr, &(*c as u32).to_le_bytes())
        }
        (ValType::String, ComponentVal::String(s)) => {
            let (data_ptr, data_len) = store_string(&mut *store, opts, s)?;
            write_bytes(&mut *store, mem, ptr, &data_ptr.to_le_bytes())?;
            write_bytes(
                &mut *store,
                mem,
                checked_ptr_add(ptr, 4)?,
                &data_len.to_le_bytes(),
            )
        }
        (ValType::List(elem_ty), ComponentVal::List(items)) => {
            let (data_ptr, data_len) = store_list(
                store,
                opts,
                resources,
                borrow_scope,
                transfers,
                elem_ty,
                items,
            )?;
            write_bytes(&mut *store, mem, ptr, &data_ptr.to_le_bytes())?;
            write_bytes(
                &mut *store,
                mem,
                checked_ptr_add(ptr, 4)?,
                &data_len.to_le_bytes(),
            )
        }
        (ValType::Record(fields), ComponentVal::Record(vals)) => {
            if fields.len() != vals.len() {
                return Err(component_err(ComponentError::canon(
                    "record field count mismatch",
                )));
            }
            let (offsets, _, _) =
                elem_offsets(fields.iter().map(|(_, t)| t)).map_err(component_err)?;
            for (((expected_name, fty), (got_name, fval)), off) in
                fields.iter().zip(vals.iter()).zip(offsets)
            {
                if expected_name != got_name {
                    return Err(component_err(ComponentError::canon(format!(
                        "record field name mismatch: expected '{expected_name}', got '{got_name}'"
                    ))));
                }
                let field_ptr = checked_ptr_add(ptr, off)?;
                store_to_memory_inner(
                    store,
                    opts,
                    resources,
                    borrow_scope,
                    transfers,
                    field_ptr,
                    fty,
                    fval,
                )?;
            }
            Ok(())
        }
        (ValType::Tuple(elems), ComponentVal::Tuple(vals)) => {
            if elems.len() != vals.len() {
                return Err(component_err(ComponentError::canon(
                    "tuple element count mismatch",
                )));
            }
            let (offsets, _, _) = elem_offsets(elems.iter()).map_err(component_err)?;
            for ((ety, eval), off) in elems.iter().zip(vals.iter()).zip(offsets) {
                let elem_ptr = checked_ptr_add(ptr, off)?;
                store_to_memory_inner(
                    store,
                    opts,
                    resources,
                    borrow_scope,
                    transfers,
                    elem_ptr,
                    ety,
                    eval,
                )?;
            }
            Ok(())
        }
        (ValType::Flags(labels), ComponentVal::Flags(words)) => {
            store_flags_mem(&mut *store, mem, ptr, labels.len(), words)
        }
        (ValType::Enum(cases), ComponentVal::Enum { discriminant, .. }) => {
            if (*discriminant as usize) >= cases.len() {
                return Err(component_err(ComponentError::canon(format!(
                    "enum discriminant {discriminant} out of bounds"
                ))));
            }
            store_discriminant(&mut *store, mem, ptr, cases.len(), *discriminant)
        }
        (
            ValType::Variant(cases),
            ComponentVal::Variant {
                discriminant,
                payload,
                ..
            },
        ) => {
            let case = cases.get(*discriminant as usize).ok_or_else(|| {
                component_err(ComponentError::canon(format!(
                    "variant discriminant {discriminant} out of bounds"
                )))
            })?;
            store_discriminant(&mut *store, mem, ptr, cases.len(), *discriminant)?;
            let payload_off =
                variant_payload_offset(cases.len(), cases.iter().map(|c| c.ty.as_ref()))
                    .map_err(component_err)?;
            match (&case.ty, payload.as_deref()) {
                (None, None) => Ok(()),
                (Some(pty), Some(pval)) => store_to_memory_inner(
                    store,
                    opts,
                    resources,
                    borrow_scope,
                    transfers,
                    checked_ptr_add(ptr, payload_off)?,
                    pty,
                    pval,
                ),
                _ => Err(component_err(ComponentError::canon(
                    "variant payload presence mismatch",
                ))),
            }
        }
        (ValType::Option(inner), ComponentVal::Option(opt)) => match opt {
            None => store_discriminant(&mut *store, mem, ptr, 2, 0),
            Some(v) => {
                store_discriminant(&mut *store, mem, ptr, 2, 1)?;
                let payload_off = variant_payload_offset(2, [None, Some(inner.as_ref())])
                    .map_err(component_err)?;
                store_to_memory_inner(
                    store,
                    opts,
                    resources,
                    borrow_scope,
                    transfers,
                    checked_ptr_add(ptr, payload_off)?,
                    inner,
                    v,
                )
            }
        },
        (ValType::Result { ok, err }, ComponentVal::Result(res)) => {
            let payload_off = variant_payload_offset(2, [ok.as_deref(), err.as_deref()])
                .map_err(component_err)?;
            match res {
                Ok(v) => {
                    store_discriminant(&mut *store, mem, ptr, 2, 0)?;
                    match (ok.as_deref(), v.as_deref()) {
                        (None, None) => Ok(()),
                        (Some(pty), Some(pval)) => store_to_memory_inner(
                            store,
                            opts,
                            resources,
                            borrow_scope,
                            transfers,
                            checked_ptr_add(ptr, payload_off)?,
                            pty,
                            pval,
                        ),
                        _ => Err(component_err(ComponentError::canon(
                            "result ok payload presence mismatch",
                        ))),
                    }
                }
                Err(v) => {
                    store_discriminant(&mut *store, mem, ptr, 2, 1)?;
                    match (err.as_deref(), v.as_deref()) {
                        (None, None) => Ok(()),
                        (Some(pty), Some(pval)) => store_to_memory_inner(
                            store,
                            opts,
                            resources,
                            borrow_scope,
                            transfers,
                            checked_ptr_add(ptr, payload_off)?,
                            pty,
                            pval,
                        ),
                        _ => Err(component_err(ComponentError::canon(
                            "result err payload presence mismatch",
                        ))),
                    }
                }
            }
        }
        (ValType::Own(type_id), ComponentVal::Own(h)) => {
            if !h.owned || h.type_id != *type_id {
                return Err(component_err(ComponentError::resource(
                    "own<R> value resource type or ownership mismatch",
                )));
            }
            let transferred = resources
                .lock()
                .map_err(|_| {
                    component_err(ComponentError::resource("resource table lock poisoned"))
                })?
                .transfer_own(*type_id, h.table_id)
                .map_err(component_err)?;
            transfers.record(*type_id, h.table_id, transferred.table_id);
            write_bytes(&mut *store, mem, ptr, &transferred.table_id.to_le_bytes())
        }
        (ValType::Future(elem), ComponentVal::Future(h)) => {
            let moved = lower_future_handle(opts, transfers, elem.as_deref(), *h)?;
            write_bytes(&mut *store, mem, ptr, &moved.to_le_bytes())
        }
        (ValType::Stream(elem), ComponentVal::Stream(h)) => {
            let moved = lower_stream_handle(opts, transfers, elem.as_deref(), *h)?;
            write_bytes(&mut *store, mem, ptr, &moved.to_le_bytes())
        }
        (ValType::ErrorContext, ComponentVal::ErrorContext(h)) => {
            let cloned = lower_error_context_handle(opts, transfers, *h)?;
            write_bytes(&mut *store, mem, ptr, &cloned.to_le_bytes())
        }
        (ValType::Borrow(type_id), ComponentVal::Borrow(h) | ComponentVal::Own(h)) => {
            if h.type_id != *type_id {
                return Err(component_err(ComponentError::resource(
                    "borrow<R> value resource type mismatch",
                )));
            }
            let core_val =
                lower_borrow_handle(opts, resources, borrow_scope, *type_id, h.table_id)?;
            write_bytes(&mut *store, mem, ptr, &core_val.to_le_bytes())
        }
        _ => Err(component_err(ComponentError::canon(format!(
            "value/type mismatch storing {ty:?} to linear memory"
        )))),
    }
}

// -----------------------------------------------------------------------------
// String & List Memory Helpers
// -----------------------------------------------------------------------------

pub(crate) fn load_string(
    store: impl AsContext,
    opts: &NativeCanonOptions,
    ptr: u32,
    len: u32,
) -> Result<String> {
    let ctx = store.as_context();
    let mem = require_memory(ctx, opts)?;
    match opts.encoding {
        StringEncoding::Utf8 => {
            let byte_len = len as usize;
            if byte_len > opts.limits.max_string_bytes {
                return Err(component_err(ComponentError::limit(format!(
                    "UTF-8 string length {byte_len} exceeds limit {}",
                    opts.limits.max_string_bytes
                ))));
            }
            check_aligned_range(ctx, mem, ptr, 1, len)?;
            let raw = read_bytes(ctx, mem, ptr, byte_len)?;
            String::from_utf8(raw).map_err(|_| {
                component_err(ComponentError::canon(
                    "invalid UTF-8 string in guest linear memory",
                ))
            })
        }
        StringEncoding::Utf16 => load_utf16_string(ctx, mem, opts, ptr, len),
        StringEncoding::Latin1Utf16 => {
            if (len & LATIN1_UTF16_FLAG) != 0 {
                let code_units = len & !LATIN1_UTF16_FLAG;
                load_utf16_string(ctx, mem, opts, ptr, code_units)
            } else {
                let byte_len = len as usize;
                if byte_len > opts.limits.max_string_bytes {
                    return Err(component_err(ComponentError::limit(format!(
                        "Latin-1 string length {byte_len} exceeds limit {}",
                        opts.limits.max_string_bytes
                    ))));
                }
                check_aligned_range(ctx, mem, ptr, 2, len)?;
                let raw = read_bytes(ctx, mem, ptr, byte_len)?;
                Ok(raw.into_iter().map(char::from).collect())
            }
        }
    }
}

fn load_utf16_string(
    store: impl AsContext,
    mem: Memory,
    opts: &NativeCanonOptions,
    ptr: u32,
    code_units: u32,
) -> Result<String> {
    if !ptr.is_multiple_of(2) {
        return Err(component_err(ComponentError::canon(format!(
            "UTF-16 string pointer 0x{ptr:x} is not 2-byte aligned"
        ))));
    }
    let byte_len_u32 = code_units.checked_mul(2).ok_or_else(|| {
        component_err(ComponentError::canon("UTF-16 string byte length overflow"))
    })?;
    let byte_len = byte_len_u32 as usize;
    if byte_len > opts.limits.max_string_bytes {
        return Err(component_err(ComponentError::limit(format!(
            "UTF-16 string byte length {byte_len} exceeds limit {}",
            opts.limits.max_string_bytes
        ))));
    }
    let ctx = store.as_context();
    check_aligned_range(ctx, mem, ptr, 2, byte_len_u32)?;
    let raw = read_bytes(ctx, mem, ptr, byte_len)?;
    let mut units = Vec::with_capacity(code_units as usize);
    let (chunks, _) = raw.as_chunks::<2>();
    for chunk in chunks {
        units.push(u16::from_le_bytes(*chunk));
    }
    String::from_utf16(&units).map_err(|_| {
        component_err(ComponentError::canon(
            "invalid UTF-16 string in guest linear memory",
        ))
    })
}

pub(crate) fn store_string(
    mut store: impl AsContextMut,
    opts: &NativeCanonOptions,
    s: &str,
) -> Result<(u32, u32)> {
    let mem = require_memory(&store, opts)?;
    match opts.encoding {
        StringEncoding::Utf8 => {
            let bytes = s.as_bytes();
            if bytes.len() > opts.limits.max_string_bytes {
                return Err(component_err(ComponentError::limit(
                    "string exceeds max_string_bytes",
                )));
            }
            let len = u32::try_from(bytes.len())
                .map_err(|_| component_err(ComponentError::canon("string length exceeds u32")))?;
            if len == 0 {
                return Ok((0, 0));
            }
            let ptr = alloc_guest(&mut store, opts, 1, len)?;
            write_bytes(&mut store, mem, ptr, bytes)?;
            Ok((ptr, len))
        }
        StringEncoding::Utf16 => store_utf16_string(&mut store, mem, opts, s, false),
        StringEncoding::Latin1Utf16 => {
            if s.chars().all(|c| (c as u32) <= 0xff) {
                let bytes: Vec<u8> = s.chars().map(|c| c as u8).collect();
                if bytes.len() > opts.limits.max_string_bytes {
                    return Err(component_err(ComponentError::limit(
                        "string exceeds max_string_bytes",
                    )));
                }
                let len = u32::try_from(bytes.len()).map_err(|_| {
                    component_err(ComponentError::canon("Latin-1 string length exceeds u32"))
                })?;
                if (len & LATIN1_UTF16_FLAG) != 0 {
                    return Err(component_err(ComponentError::canon(
                        "Latin-1 string length collides with tag",
                    )));
                }
                if len == 0 {
                    return Ok((0, 0));
                }
                let ptr = alloc_guest(&mut store, opts, 2, len)?;
                write_bytes(&mut store, mem, ptr, &bytes)?;
                Ok((ptr, len))
            } else {
                store_utf16_string(&mut store, mem, opts, s, true)
            }
        }
    }
}

fn store_utf16_string(
    mut store: impl AsContextMut,
    mem: Memory,
    opts: &NativeCanonOptions,
    s: &str,
    tag_high_bit: bool,
) -> Result<(u32, u32)> {
    let units: Vec<u16> = s.encode_utf16().collect();
    let unit_len = u32::try_from(units.len())
        .map_err(|_| component_err(ComponentError::canon("UTF-16 string length exceeds u32")))?;
    let byte_len = unit_len
        .checked_mul(2)
        .ok_or_else(|| component_err(ComponentError::canon("UTF-16 byte length overflow")))?;
    if (byte_len as usize) > opts.limits.max_string_bytes {
        return Err(component_err(ComponentError::limit(
            "UTF-16 string exceeds max_string_bytes",
        )));
    }
    if tag_high_bit && (unit_len & LATIN1_UTF16_FLAG) != 0 {
        return Err(component_err(ComponentError::canon(
            "UTF-16 string length collides with tag",
        )));
    }
    let tagged_len = if tag_high_bit {
        unit_len | LATIN1_UTF16_FLAG
    } else {
        unit_len
    };
    if unit_len == 0 {
        return Ok((0, tagged_len));
    }
    let ptr = alloc_guest(&mut store, opts, 2, byte_len)?;
    let mut raw = Vec::with_capacity(byte_len as usize);
    for u in units {
        raw.extend_from_slice(&u.to_le_bytes());
    }
    write_bytes(&mut store, mem, ptr, &raw)?;
    Ok((ptr, tagged_len))
}

#[allow(clippy::too_many_arguments)]
fn load_list<T>(
    ctx: StoreContext<'_, T>,
    opts: &NativeCanonOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    transfers: &mut OwnTransferJournal,
    ptr: u32,
    len: u32,
    elem_ty: &ValType,
) -> Result<Vec<ComponentVal>> {
    let mem = require_memory(ctx, opts)?;
    let count = len as usize;
    if count > opts.limits.max_list_elements {
        return Err(component_err(ComponentError::limit(format!(
            "list length {count} exceeds limit {}",
            opts.limits.max_list_elements
        ))));
    }
    let elem_align = alignment(elem_ty);
    let elem_size = byte_size(elem_ty).map_err(component_err)?;
    let total_bytes = len
        .checked_mul(elem_size)
        .ok_or_else(|| component_err(ComponentError::canon("list byte length overflow")))?;
    check_aligned_range(ctx, mem, ptr, elem_align, total_bytes)?;

    if *elem_ty == ValType::U8 {
        let raw = read_bytes(ctx, mem, ptr, count)?;
        return Ok(raw.into_iter().map(ComponentVal::U8).collect());
    }

    let mut out = Vec::with_capacity(count);
    for i in 0..len {
        let elem_ptr = checked_elem_ptr(ptr, i, elem_size)?;
        out.push(load_from_memory_inner(
            ctx,
            opts,
            resources,
            borrow_scope,
            transfers,
            elem_ptr,
            elem_ty,
        )?);
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn store_list<T>(
    store: &mut StoreContextMut<'_, T>,
    opts: &NativeCanonOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    transfers: &mut OwnTransferJournal,
    elem_ty: &ValType,
    items: &[ComponentVal],
) -> Result<(u32, u32)> {
    let mem = require_memory(&*store, opts)?;
    if items.len() > opts.limits.max_list_elements {
        return Err(component_err(ComponentError::limit(format!(
            "list length {} exceeds limit {}",
            items.len(),
            opts.limits.max_list_elements
        ))));
    }
    let len = u32::try_from(items.len())
        .map_err(|_| component_err(ComponentError::canon("list length exceeds u32")))?;
    if len == 0 {
        return Ok((0, 0));
    }
    let elem_align = alignment(elem_ty);
    let elem_size = byte_size(elem_ty).map_err(component_err)?;
    let total_bytes = len
        .checked_mul(elem_size)
        .ok_or_else(|| component_err(ComponentError::canon("list byte length overflow")))?;
    let ptr = alloc_guest(&mut *store, opts, elem_align, total_bytes)?;

    if *elem_ty == ValType::U8 {
        let mut raw = Vec::with_capacity(items.len());
        for item in items {
            let ComponentVal::U8(b) = item else {
                return Err(component_err(ComponentError::canon(
                    "expected u8 element in list<u8>",
                )));
            };
            raw.push(*b);
        }
        write_bytes(&mut *store, mem, ptr, &raw)?;
        return Ok((ptr, len));
    }

    for (i, item) in items.iter().enumerate() {
        let idx = u32::try_from(i)
            .map_err(|_| component_err(ComponentError::canon("list index exceeds u32")))?;
        let elem_ptr = checked_elem_ptr(ptr, idx, elem_size)?;
        store_to_memory_inner(
            store,
            opts,
            resources,
            borrow_scope,
            transfers,
            elem_ptr,
            elem_ty,
            item,
        )?;
    }
    Ok((ptr, len))
}

pub(crate) fn alloc_guest(
    mut store: impl AsContextMut,
    opts: &NativeCanonOptions,
    align: u32,
    size: u32,
) -> Result<u32> {
    let mem = require_memory(&store, opts)?;
    if size == 0 {
        return Ok(0);
    }
    if let Some(ptr) = take_prealloc_guest_ptr(align, size) {
        check_aligned_range(&store, mem, ptr, align, size)?;
        return Ok(ptr);
    }
    let realloc = opts.realloc.ok_or_else(|| {
        component_err(ComponentError::canon(
            "canonical realloc function is required to allocate guest memory",
        ))
    })?;
    let vals = {
        let _may_leave = MayLeaveGuard::enter(opts.may_leave.as_ref());
        call_core_func(
            &mut store,
            realloc,
            &[
                Val::I32(0),
                Val::I32(0),
                Val::I32(align as i32),
                Val::I32(size as i32),
            ],
        )?
    };
    if vals.len() != 1 {
        return Err(component_err(ComponentError::canon(
            "cabi_realloc must return exactly one i32 pointer",
        )));
    }
    let ptr = expect_i32(vals[0])? as u32;
    check_aligned_range(&store, mem, ptr, align, size)?;
    Ok(ptr)
}

/// Allocates guest memory using a pre-resolved [`wtime_aot_host::TypedFunc`] for `cabi_realloc`,
/// avoiding per-call dynamic argument/result `Vec` allocations.
pub(crate) fn alloc_guest_typed(
    mut store: impl AsContextMut,
    opts: &NativeCanonOptions,
    realloc: Option<wtime_aot_host::TypedFunc<(i32, i32, i32, i32), i32>>,
    align: u32,
    size: u32,
) -> Result<u32> {
    let mem = require_memory(&store, opts)?;
    if size == 0 {
        return Ok(0);
    }
    if let Some(ptr) = take_prealloc_guest_ptr(align, size) {
        check_aligned_range(&store, mem, ptr, align, size)?;
        return Ok(ptr);
    }
    let realloc = realloc.ok_or_else(|| {
        component_err(ComponentError::canon(
            "canonical realloc function is required to allocate guest memory",
        ))
    })?;
    let ptr = {
        let _may_leave = MayLeaveGuard::enter(opts.may_leave.as_ref());
        realloc
            .call(&mut store, (0, 0, align as i32, size as i32))
            .map_err(trap_uncaught_wasm_exception)? as u32
    };
    check_aligned_range(&store, mem, ptr, align, size)?;
    Ok(ptr)
}

/// Lowers `&str` directly into guest linear memory using a cached `cabi_realloc` [`TypedFunc`],
/// avoiding any intermediate [`ComponentVal`].
pub(crate) fn store_string_typed(
    mut store: impl AsContextMut,
    opts: &NativeCanonOptions,
    realloc: Option<wtime_aot_host::TypedFunc<(i32, i32, i32, i32), i32>>,
    s: &str,
) -> Result<(u32, u32)> {
    let mem = require_memory(&store, opts)?;
    match opts.encoding {
        StringEncoding::Utf8 => {
            let bytes = s.as_bytes();
            if bytes.len() > opts.limits.max_string_bytes {
                return Err(component_err(ComponentError::limit(
                    "string exceeds max_string_bytes",
                )));
            }
            let len = u32::try_from(bytes.len())
                .map_err(|_| component_err(ComponentError::canon("string length exceeds u32")))?;
            if len == 0 {
                return Ok((0, 0));
            }
            let ptr = alloc_guest_typed(&mut store, opts, realloc, 1, len)?;
            write_bytes(&mut store, mem, ptr, bytes)?;
            Ok((ptr, len))
        }
        StringEncoding::Utf16 | StringEncoding::Latin1Utf16 => store_string(store, opts, s),
    }
}

/// Lowers `&[u8]` directly into guest linear memory via `cabi_realloc` + `Memory::write`,
/// avoiding any intermediate `Vec<ComponentVal>`.
pub(crate) fn store_bytes_list_typed(
    mut store: impl AsContextMut,
    opts: &NativeCanonOptions,
    realloc: Option<wtime_aot_host::TypedFunc<(i32, i32, i32, i32), i32>>,
    bytes: &[u8],
) -> Result<(u32, u32)> {
    let mem = require_memory(&store, opts)?;
    if bytes.len() > opts.limits.max_list_elements {
        return Err(component_err(ComponentError::limit(format!(
            "list length {} exceeds limit {}",
            bytes.len(),
            opts.limits.max_list_elements
        ))));
    }
    let len = u32::try_from(bytes.len())
        .map_err(|_| component_err(ComponentError::canon("list length exceeds u32")))?;
    if len == 0 {
        return Ok((0, 0));
    }
    let ptr = alloc_guest_typed(&mut store, opts, realloc, 1, len)?;
    write_bytes(&mut store, mem, ptr, bytes)?;
    Ok((ptr, len))
}

/// Lifts `list<u8>` directly from guest linear memory into `Vec<u8>` via `Memory::read`,
/// avoiding any intermediate `Vec<ComponentVal>`.
pub(crate) fn load_bytes_list(
    store: impl AsContext,
    opts: &NativeCanonOptions,
    ptr: u32,
    len: u32,
) -> Result<Vec<u8>> {
    let ctx = store.as_context();
    let mem = require_memory(ctx, opts)?;
    let count = len as usize;
    if count > opts.limits.max_list_elements {
        return Err(component_err(ComponentError::limit(format!(
            "list length {count} exceeds limit {}",
            opts.limits.max_list_elements
        ))));
    }
    check_aligned_range(ctx, mem, ptr, 1, len)?;
    read_bytes(ctx, mem, ptr, count)
}

// -----------------------------------------------------------------------------
// Low-level Memory, Discriminant, Flags, and Checked Pointer Helpers
// -----------------------------------------------------------------------------

/// Ensures `mem` is a 32-bit linear memory (`!MemoryType::is_64()`), as required by Canonical ABI.
pub fn ensure_memory32(store: impl AsContext, mem: Memory) -> Result<()> {
    if mem.ty(store).is_64() {
        return Err(component_err(ComponentError::canon(
            "canonical linear memory uses i64 addressing (memory64); Canonical ABI requires 32-bit memory",
        )));
    }
    Ok(())
}

/// Checked non-wrapping 32-bit pointer addition.
#[inline]
pub fn checked_ptr_add(ptr: u32, offset: u32) -> Result<u32> {
    ptr.checked_add(offset).ok_or_else(|| {
        component_err(ComponentError::canon(
            "Canonical ABI pointer address overflow",
        ))
    })
}

/// Checked non-wrapping `base + index * elem_size` computation strictly bounded to 32-bit memory.
#[inline]
pub fn checked_elem_ptr(base: u32, index: u32, elem_size: u32) -> Result<u32> {
    let byte_offset = u64::from(index)
        .checked_mul(u64::from(elem_size))
        .ok_or_else(|| {
            component_err(ComponentError::canon(
                "Canonical ABI element offset overflow",
            ))
        })?;
    let addr = u64::from(base).checked_add(byte_offset).ok_or_else(|| {
        component_err(ComponentError::canon(
            "Canonical ABI element address overflow",
        ))
    })?;
    u32::try_from(addr).map_err(|_| {
        component_err(ComponentError::canon(
            "Canonical ABI element address exceeds 32-bit memory",
        ))
    })
}

/// Checked 32-bit address range end computation rejecting any overflow beyond `1 << 32`.
#[inline]
pub fn checked_range_end(ptr: u32, len: u64) -> Result<u64> {
    let end = u64::from(ptr)
        .checked_add(len)
        .ok_or_else(|| component_err(ComponentError::canon("pointer + size overflow")))?;
    if end > (1u64 << 32) {
        return Err(component_err(ComponentError::canon(format!(
            "memory range [0x{ptr:x}, 0x{end:x}) exceeds 32-bit address space"
        ))));
    }
    Ok(end)
}

pub(crate) fn require_memory(store: impl AsContext, opts: &NativeCanonOptions) -> Result<Memory> {
    let mem = opts.memory.ok_or_else(|| {
        component_err(ComponentError::canon(
            "canonical linear memory option is required for this operation",
        ))
    })?;
    ensure_memory32(store, mem)?;
    Ok(mem)
}

pub(crate) fn check_aligned_range_opts(
    store: impl AsContext,
    opts: &NativeCanonOptions,
    ptr: u32,
    align: u32,
    size: u32,
) -> Result<Memory> {
    let ctx = store.as_context();
    let mem = require_memory(ctx, opts)?;
    check_aligned_range(ctx, mem, ptr, align, size)?;
    Ok(mem)
}

fn require_async_state(opts: &NativeCanonOptions) -> Result<&Arc<Mutex<AsyncStateTable>>> {
    opts.async_state.as_ref().ok_or_else(|| {
        component_err(ComponentError::resource(
            "async state table is required for future, stream, and error-context handles",
        ))
    })
}

fn lift_future_handle(
    opts: &NativeCanonOptions,
    transfers: &mut OwnTransferJournal,
    elem_ty: Option<&ValType>,
    raw_handle: u32,
) -> Result<u32> {
    let table = require_async_state(opts)?;
    let new_handle = table
        .lock()
        .map_err(|_| component_err(ComponentError::resource("async state lock poisoned")))?
        .transfer_future_readable(
            opts.async_instance_id,
            HOST_ASYNC_INSTANCE_ID,
            raw_handle,
            elem_ty,
        )
        .map_err(component_err)?;
    transfers.async_mut(table).record_future(
        opts.async_instance_id,
        HOST_ASYNC_INSTANCE_ID,
        raw_handle,
        new_handle,
    );
    Ok(new_handle)
}

fn lower_future_handle(
    opts: &NativeCanonOptions,
    transfers: &mut OwnTransferJournal,
    elem_ty: Option<&ValType>,
    raw_handle: u32,
) -> Result<u32> {
    let table = require_async_state(opts)?;
    let new_handle = table
        .lock()
        .map_err(|_| component_err(ComponentError::resource("async state lock poisoned")))?
        .transfer_future_readable(
            HOST_ASYNC_INSTANCE_ID,
            opts.async_instance_id,
            raw_handle,
            elem_ty,
        )
        .map_err(component_err)?;
    transfers.async_mut(table).record_future(
        HOST_ASYNC_INSTANCE_ID,
        opts.async_instance_id,
        raw_handle,
        new_handle,
    );
    Ok(new_handle)
}

fn lift_stream_handle(
    opts: &NativeCanonOptions,
    transfers: &mut OwnTransferJournal,
    elem_ty: Option<&ValType>,
    raw_handle: u32,
) -> Result<u32> {
    let table = require_async_state(opts)?;
    let new_handle = table
        .lock()
        .map_err(|_| component_err(ComponentError::resource("async state lock poisoned")))?
        .transfer_stream_readable(
            opts.async_instance_id,
            HOST_ASYNC_INSTANCE_ID,
            raw_handle,
            elem_ty,
        )
        .map_err(component_err)?;
    transfers.async_mut(table).record_stream(
        opts.async_instance_id,
        HOST_ASYNC_INSTANCE_ID,
        raw_handle,
        new_handle,
    );
    Ok(new_handle)
}

fn lower_stream_handle(
    opts: &NativeCanonOptions,
    transfers: &mut OwnTransferJournal,
    elem_ty: Option<&ValType>,
    raw_handle: u32,
) -> Result<u32> {
    let table = require_async_state(opts)?;
    let new_handle = table
        .lock()
        .map_err(|_| component_err(ComponentError::resource("async state lock poisoned")))?
        .transfer_stream_readable(
            HOST_ASYNC_INSTANCE_ID,
            opts.async_instance_id,
            raw_handle,
            elem_ty,
        )
        .map_err(component_err)?;
    transfers.async_mut(table).record_stream(
        HOST_ASYNC_INSTANCE_ID,
        opts.async_instance_id,
        raw_handle,
        new_handle,
    );
    Ok(new_handle)
}

fn lift_error_context_handle(
    opts: &NativeCanonOptions,
    transfers: &mut OwnTransferJournal,
    raw_handle: u32,
) -> Result<u32> {
    let table = require_async_state(opts)?;
    let new_handle = table
        .lock()
        .map_err(|_| component_err(ComponentError::resource("async state lock poisoned")))?
        .clone_error_context(opts.async_instance_id, HOST_ASYNC_INSTANCE_ID, raw_handle)
        .map_err(component_err)?;
    transfers
        .async_mut(table)
        .record_error_context(HOST_ASYNC_INSTANCE_ID, new_handle);
    Ok(new_handle)
}

fn lower_error_context_handle(
    opts: &NativeCanonOptions,
    transfers: &mut OwnTransferJournal,
    raw_handle: u32,
) -> Result<u32> {
    let table = require_async_state(opts)?;
    let new_handle = table
        .lock()
        .map_err(|_| component_err(ComponentError::resource("async state lock poisoned")))?
        .clone_error_context(HOST_ASYNC_INSTANCE_ID, opts.async_instance_id, raw_handle)
        .map_err(component_err)?;
    transfers
        .async_mut(table)
        .record_error_context(opts.async_instance_id, new_handle);
    Ok(new_handle)
}

pub(crate) fn check_aligned_range(
    store: impl AsContext,
    mem: Memory,
    ptr: u32,
    align: u32,
    size: u32,
) -> Result<()> {
    let ctx = store.as_context();
    ensure_memory32(ctx, mem)?;
    let align = align.max(1);
    if !ptr.is_multiple_of(align) {
        return Err(component_err(ComponentError::canon(format!(
            "unaligned Canonical ABI pointer 0x{ptr:x} (required alignment {align})"
        ))));
    }
    let end = checked_range_end(ptr, u64::from(size))?;
    let mem_bytes = mem.data_size(ctx) as u64;
    if end > mem_bytes {
        return Err(component_err(ComponentError::canon(format!(
            "memory range [0x{ptr:x}, 0x{end:x}) out of bounds (memory size 0x{mem_bytes:x})"
        ))));
    }
    Ok(())
}

pub(crate) fn read_bytes(
    store: impl AsContext,
    mem: Memory,
    ptr: u32,
    len: usize,
) -> Result<Vec<u8>> {
    checked_range_end(ptr, len as u64)?;
    let start = usize::try_from(ptr)
        .map_err(|_| component_err(ComponentError::canon("memory pointer exceeds host usize")))?;
    let mut buf = vec![0u8; len];
    mem.read(store, start, &mut buf)
        .map_err(|e| component_err(ComponentError::canon(format!("memory read failed: {e}"))))?;
    Ok(buf)
}

pub(crate) fn read_exact_stack<const N: usize>(
    store: impl AsContext,
    mem: Memory,
    ptr: u32,
) -> Result<[u8; N]> {
    checked_range_end(ptr, N as u64)?;
    let start = usize::try_from(ptr)
        .map_err(|_| component_err(ComponentError::canon("memory pointer exceeds host usize")))?;
    let mut buf = [0u8; N];
    mem.read(store, start, &mut buf)
        .map_err(|e| component_err(ComponentError::canon(format!("memory read failed: {e}"))))?;
    Ok(buf)
}

pub(crate) fn read_u8(store: impl AsContext, mem: Memory, ptr: u32) -> Result<u8> {
    Ok(read_exact_stack::<1>(store, mem, ptr)?[0])
}

pub(crate) fn read_u16(store: impl AsContext, mem: Memory, ptr: u32) -> Result<u16> {
    Ok(u16::from_le_bytes(read_exact_stack::<2>(store, mem, ptr)?))
}

pub(crate) fn read_u32(store: impl AsContext, mem: Memory, ptr: u32) -> Result<u32> {
    Ok(u32::from_le_bytes(read_exact_stack::<4>(store, mem, ptr)?))
}

pub(crate) fn read_u64(store: impl AsContext, mem: Memory, ptr: u32) -> Result<u64> {
    Ok(u64::from_le_bytes(read_exact_stack::<8>(store, mem, ptr)?))
}

pub(crate) fn write_bytes(
    mut store: impl AsContextMut,
    mem: Memory,
    ptr: u32,
    data: &[u8],
) -> Result<()> {
    checked_range_end(ptr, data.len() as u64)?;
    let start = usize::try_from(ptr)
        .map_err(|_| component_err(ComponentError::canon("memory pointer exceeds host usize")))?;
    mem.write(&mut store, start, data)
        .map_err(|e| component_err(ComponentError::canon(format!("memory write failed: {e}"))))
}

pub(crate) fn load_discriminant(
    store: impl AsContext,
    mem: Memory,
    ptr: u32,
    num_cases: usize,
) -> Result<u32> {
    match discriminant_size(num_cases) {
        1 => Ok(u32::from(read_u8(store, mem, ptr)?)),
        2 => Ok(u32::from(read_u16(store, mem, ptr)?)),
        _ => read_u32(store, mem, ptr),
    }
}

pub(crate) fn store_discriminant(
    mut store: impl AsContextMut,
    mem: Memory,
    ptr: u32,
    num_cases: usize,
    disc: u32,
) -> Result<()> {
    match discriminant_size(num_cases) {
        1 => write_bytes(&mut store, mem, ptr, &[disc as u8]),
        2 => write_bytes(&mut store, mem, ptr, &(disc as u16).to_le_bytes()),
        _ => write_bytes(&mut store, mem, ptr, &disc.to_le_bytes()),
    }
}

fn load_flags_mem(
    store: impl AsContext,
    mem: Memory,
    ptr: u32,
    num_flags: usize,
) -> Result<Vec<u32>> {
    if num_flags == 0 {
        return Ok(Vec::new());
    }
    if num_flags <= 8 {
        let mask = if num_flags == 8 {
            0xff
        } else {
            (1u32 << num_flags) - 1
        };
        return Ok(vec![u32::from(read_u8(store, mem, ptr)?) & mask]);
    }
    if num_flags <= 16 {
        let mask = if num_flags == 16 {
            0xffff
        } else {
            (1u32 << num_flags) - 1
        };
        return Ok(vec![u32::from(read_u16(store, mem, ptr)?) & mask]);
    }
    let ctx = store.as_context();
    let count = flags_u32_count(num_flags);
    let mut words = Vec::with_capacity(count);
    for i in 0..count {
        let idx = u32::try_from(i)
            .map_err(|_| component_err(ComponentError::canon("flags word index overflow")))?;
        let word_ptr = checked_elem_ptr(ptr, idx, 4)?;
        let mut w = read_u32(ctx, mem, word_ptr)?;
        if i + 1 == count {
            let rem = num_flags % 32;
            if rem != 0 {
                w &= (1u32 << rem) - 1;
            }
        }
        words.push(w);
    }
    Ok(words)
}

fn store_flags_mem(
    mut store: impl AsContextMut,
    mem: Memory,
    ptr: u32,
    num_flags: usize,
    words: &[u32],
) -> Result<()> {
    if num_flags == 0 {
        return Ok(());
    }
    if num_flags <= 8 {
        let mask = if num_flags == 8 {
            0xff
        } else {
            (1u32 << num_flags) - 1
        };
        let b = (words.first().copied().unwrap_or(0) & mask) as u8;
        return write_bytes(&mut store, mem, ptr, &[b]);
    }
    if num_flags <= 16 {
        let mask = if num_flags == 16 {
            0xffff
        } else {
            (1u32 << num_flags) - 1
        };
        let v = (words.first().copied().unwrap_or(0) & mask) as u16;
        return write_bytes(&mut store, mem, ptr, &v.to_le_bytes());
    }
    let count = flags_u32_count(num_flags);
    for i in 0..count {
        let idx = u32::try_from(i)
            .map_err(|_| component_err(ComponentError::canon("flags word index overflow")))?;
        let word_ptr = checked_elem_ptr(ptr, idx, 4)?;
        let mut w = words.get(i).copied().unwrap_or(0);
        if i + 1 == count {
            let rem = num_flags % 32;
            if rem != 0 {
                w &= (1u32 << rem) - 1;
            }
        }
        write_bytes(&mut store, mem, word_ptr, &w.to_le_bytes())?;
    }
    Ok(())
}

pub(crate) fn canonicalize_f32(bits: u32) -> f32 {
    let f = f32::from_bits(bits);
    if f.is_nan() {
        f32::from_bits(CANON_F32_NAN)
    } else {
        f
    }
}

pub(crate) fn canonicalize_f64(bits: u64) -> f64 {
    let f = f64::from_bits(bits);
    if f.is_nan() {
        f64::from_bits(CANON_F64_NAN)
    } else {
        f
    }
}

pub(crate) fn expect_i32(v: Val) -> Result<i32> {
    match v {
        Val::I32(n) => Ok(n),
        other => Err(component_err(ComponentError::canon(format!(
            "expected core i32 value, got {other:?}"
        )))),
    }
}

pub(crate) fn expect_i64(v: Val) -> Result<i64> {
    match v {
        Val::I64(n) => Ok(n),
        other => Err(component_err(ComponentError::canon(format!(
            "expected core i64 value, got {other:?}"
        )))),
    }
}

pub(crate) fn expect_f32(v: Val) -> Result<u32> {
    match v {
        Val::F32(bits) => Ok(bits),
        other => Err(component_err(ComponentError::canon(format!(
            "expected core f32 value, got {other:?}"
        )))),
    }
}

pub(crate) fn expect_f64(v: Val) -> Result<u64> {
    match v {
        Val::F64(bits) => Ok(bits),
        other => Err(component_err(ComponentError::canon(format!(
            "expected core f64 value, got {other:?}"
        )))),
    }
}

pub(crate) fn zero_core_value(ty: CoreValType) -> Val {
    match ty {
        CoreValType::I32 => Val::I32(0),
        CoreValType::I64 => Val::I64(0),
        CoreValType::F32 => Val::F32(0),
        CoreValType::F64 => Val::F64(0),
        _ => Val::I32(0),
    }
}

pub(crate) fn coerce_flat_from_joined(
    val: Val,
    src_ty: CoreValType,
    dst_ty: CoreValType,
) -> Result<Val> {
    if src_ty == dst_ty {
        return Ok(val);
    }
    match (src_ty, dst_ty) {
        (CoreValType::I32, CoreValType::F32) => Ok(Val::F32(expect_i32(val)? as u32)),
        (CoreValType::I64, CoreValType::I32) => Ok(Val::I32(expect_i64(val)? as i32)),
        (CoreValType::I64, CoreValType::F32) => Ok(Val::F32(expect_i64(val)? as u32)),
        (CoreValType::I64, CoreValType::F64) => Ok(Val::F64(expect_i64(val)? as u64)),
        _ => Err(component_err(ComponentError::canon(format!(
            "invalid variant flat coercion from {src_ty:?} to {dst_ty:?}"
        )))),
    }
}

pub(crate) fn coerce_flat_to_joined(
    val: Val,
    src_ty: CoreValType,
    dst_ty: CoreValType,
) -> Result<Val> {
    if src_ty == dst_ty {
        return Ok(val);
    }
    match (src_ty, dst_ty) {
        (CoreValType::F32, CoreValType::I32) => Ok(Val::I32(expect_f32(val)? as i32)),
        (CoreValType::I32, CoreValType::I64) => Ok(Val::I64(i64::from(expect_i32(val)? as u32))),
        (CoreValType::F32, CoreValType::I64) => Ok(Val::I64(i64::from(expect_f32(val)?))),
        (CoreValType::F64, CoreValType::I64) => Ok(Val::I64(expect_f64(val)? as i64)),
        _ => Err(component_err(ComponentError::canon(format!(
            "invalid variant flat coercion from {src_ty:?} to {dst_ty:?}"
        )))),
    }
}

#[cfg(test)]
mod tests {
    use super::{checked_elem_ptr, checked_ptr_add, checked_range_end};
    use crate::resource::component_error_kind;
    use wtime_component::ComponentErrorKind;

    #[test]
    fn checked_pointer_helpers_reject_32bit_wraparound() {
        assert_eq!(checked_ptr_add(u32::MAX - 4, 4).unwrap(), u32::MAX);
        assert_eq!(
            component_error_kind(&checked_ptr_add(u32::MAX - 3, 4).unwrap_err()),
            Some(ComponentErrorKind::CanonicalAbi)
        );

        assert_eq!(checked_elem_ptr(0xFFFF_FFF0, 3, 4).unwrap(), 0xFFFF_FFFC);
        assert_eq!(
            component_error_kind(&checked_elem_ptr(0xFFFF_FFF0, 4, 4).unwrap_err()),
            Some(ComponentErrorKind::CanonicalAbi)
        );
        assert_eq!(
            component_error_kind(&checked_elem_ptr(0x1000, u32::MAX, 4).unwrap_err()),
            Some(ComponentErrorKind::CanonicalAbi)
        );

        assert_eq!(checked_range_end(0xFFFF_FFF8, 8).unwrap(), 1u64 << 32);
        assert_eq!(
            component_error_kind(&checked_range_end(0xFFFF_FFF8, 9).unwrap_err()),
            Some(ComponentErrorKind::CanonicalAbi)
        );
        assert_eq!(
            component_error_kind(&checked_range_end(u32::MAX, 2).unwrap_err()),
            Some(ComponentErrorKind::CanonicalAbi)
        );
    }
}
