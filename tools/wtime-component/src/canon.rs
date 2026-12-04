//! WebAssembly Component Model Canonical ABI engine.
//!
//! Computes spec-accurate sizes, alignments, record/tuple/variant layouts, and flat core
//! WebAssembly signatures (`MAX_FLAT_PARAMS = 16`, `MAX_FLAT_RESULTS = 1`), and performs
//! full bidirectional lifting (`core Wasm -> ComponentVal`) and lowering
//! (`ComponentVal -> core Wasm + linear memory via cabi_realloc + post-return`).

use std::sync::{Arc, Mutex};

use wtime_runtime::{External, ExternalType, Func, Memory, RunOutcome, Store, Value};
use wtime_types::{FuncType as CoreFuncType, IndexType, ValType as CoreValType};

use crate::async_abi::{AsyncStateTable, AsyncTransferJournal, HOST_ASYNC_INSTANCE_ID};
use crate::resource::{CallBorrowScope, ResourceTable};
use crate::types::{
    ComponentError, ComponentFuncType, ComponentLimits, ComponentResult, ResourceTypeId,
    StringEncoding, ValType, VariantCase,
};
use crate::value::ComponentVal;

/// Maximum number of flat core WebAssembly parameters before spilling to a linear-memory tuple.
pub const MAX_FLAT_PARAMS: usize = 16;

/// Maximum number of flat core WebAssembly parameters for async `canon lower` before spilling to a
/// linear-memory tuple (`4` per Component Model Async `CanonicalABI.md`).
pub const MAX_FLAT_ASYNC_PARAMS: usize = 4;

/// Maximum number of flat core WebAssembly results before spilling to a linear-memory return area.
pub const MAX_FLAT_RESULTS: usize = 1;

const LATIN1_UTF16_FLAG: u32 = 1 << 31;
const CANON_F32_NAN: u32 = 0x7fc0_0000;
const CANON_F64_NAN: u64 = 0x7ff8_0000_0000_0000;

/// Rollback journal for owned resources (`own<R>`) and async handles (`future`, `stream`,
/// `error-context`) transferred during a single lifting or lowering operation.
#[derive(Clone, Debug, Default)]
pub struct TransferJournal {
    own_transfers: Vec<(ResourceTypeId, u32, u32)>,
    async_transfers: AsyncTransferJournal,
}

impl TransferJournal {
    /// Creates an empty rollback journal.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if no transfers have been recorded.
    pub fn is_empty(&self) -> bool {
        self.own_transfers.is_empty() && self.async_transfers.is_empty()
    }

    /// Records an `own<R>` handle transfer so it can be restored on failure.
    pub fn record_own(&mut self, type_id: ResourceTypeId, old_table_id: u32, new_table_id: u32) {
        self.own_transfers
            .push((type_id, old_table_id, new_table_id));
    }

    /// Mutable access to the nested async-handle transfer journal.
    pub fn async_mut(&mut self) -> &mut AsyncTransferJournal {
        &mut self.async_transfers
    }

    /// Appends all entries from `other` into this journal.
    pub fn extend_from(&mut self, mut other: Self) {
        self.own_transfers.append(&mut other.own_transfers);
        self.async_transfers.extend_from(other.async_transfers);
    }

    /// Commits all recorded transfers, clearing the journal without rolling back.
    pub fn commit(&mut self) {
        self.own_transfers.clear();
        self.async_transfers.commit();
    }

    /// Rolls back all recorded resource and async handle transfers in reverse order.
    pub fn rollback(
        &mut self,
        resources: &Arc<Mutex<ResourceTable>>,
        async_state: Option<&Arc<Mutex<AsyncStateTable>>>,
    ) {
        if let Ok(mut guard) = resources.lock() {
            while let Some((type_id, old_id, new_id)) = self.own_transfers.pop() {
                guard.rollback_transfer_own(type_id, old_id, new_id);
            }
        }
        if let Some(table) = async_state
            && let Ok(mut guard) = table.lock()
        {
            self.async_transfers.rollback(&mut guard);
        }
    }
}

/// Runtime binding of Canonical ABI options resolved to store handles.
#[derive(Clone)]
pub struct CanonRuntimeOptions {
    /// Selected string encoding (`utf8`, `utf16`, or `latin1+utf16`).
    pub encoding: StringEncoding,
    /// Guest linear memory used for strings, lists, and spilled params/results.
    pub memory: Option<Memory>,
    /// Guest `cabi_realloc(old_ptr, old_size, align, new_size) -> new_ptr` function.
    pub realloc: Option<Func>,
    /// Guest `post-return` cleanup function invoked after lifting a `canon lift` result.
    pub post_return: Option<Func>,
    /// Safety limits enforced on string/list allocations.
    pub limits: ComponentLimits,
    /// Optional shared Component Model Async handle table for validating/transferring `future`,
    /// `stream`, and `error-context` handles during lifting and lowering.
    pub async_state: Option<Arc<Mutex<AsyncStateTable>>>,
    /// Per-instance async handle namespace ID for the guest instance associated with these options.
    pub async_instance_id: u64,
}

impl Default for CanonRuntimeOptions {
    fn default() -> Self {
        Self {
            encoding: StringEncoding::Utf8,
            memory: None,
            realloc: None,
            post_return: None,
            limits: ComponentLimits::default(),
            async_state: None,
            async_instance_id: HOST_ASYNC_INSTANCE_ID,
        }
    }
}

// -----------------------------------------------------------------------------
// Layout & Flattening Calculations (CanonicalABI.md)
// -----------------------------------------------------------------------------

/// Rounds `offset` up to the next multiple of power-of-two `align`.
#[inline]
pub fn align_to(offset: u32, align: u32) -> ComponentResult<u32> {
    let align = align.max(1);
    let rem = offset % align;
    if rem == 0 {
        Ok(offset)
    } else {
        offset
            .checked_add(align - rem)
            .ok_or_else(|| ComponentError::canon("Canonical ABI layout offset overflow"))
    }
}

/// Returns the byte width (and alignment) of a variant/enum discriminant with `num_cases` cases.
#[inline]
pub const fn discriminant_size(num_cases: usize) -> u32 {
    if num_cases <= 256 {
        1
    } else if num_cases <= 65_536 {
        2
    } else {
        4
    }
}

/// Returns the number of 32-bit flat words required to represent a `flags` type with `num_flags` flags.
#[inline]
pub const fn flags_u32_count(num_flags: usize) -> usize {
    if num_flags == 0 {
        0
    } else {
        num_flags.div_ceil(32)
    }
}

/// Returns the linear-memory byte size of a `flags` type with `num_flags` flags.
#[inline]
pub const fn flags_byte_size(num_flags: usize) -> u32 {
    if num_flags == 0 {
        0
    } else if num_flags <= 8 {
        1
    } else if num_flags <= 16 {
        2
    } else if num_flags <= 32 {
        4
    } else {
        (flags_u32_count(num_flags) as u32) * 4
    }
}

/// Returns the linear-memory alignment in bytes of `ty`.
pub fn alignment(ty: &ValType) -> u32 {
    match ty {
        ValType::Bool | ValType::S8 | ValType::U8 => 1,
        ValType::S16 | ValType::U16 => 2,
        ValType::S32
        | ValType::U32
        | ValType::F32
        | ValType::Char
        | ValType::String
        | ValType::List(_)
        | ValType::Own(_)
        | ValType::Borrow(_)
        | ValType::Future(_)
        | ValType::Stream(_)
        | ValType::ErrorContext => 4,
        ValType::S64 | ValType::U64 | ValType::F64 => 8,
        ValType::Record(fields) => fields.iter().map(|(_, t)| alignment(t)).max().unwrap_or(1),
        ValType::Tuple(elems) => elems.iter().map(alignment).max().unwrap_or(1),
        ValType::Flags(labels) => {
            if labels.len() <= 8 {
                1
            } else if labels.len() <= 16 {
                2
            } else {
                4
            }
        }
        ValType::Enum(cases) => discriminant_size(cases.len()),
        ValType::Variant(cases) => {
            let disc = discriminant_size(cases.len());
            let max_case = cases
                .iter()
                .filter_map(|c| c.ty.as_ref().map(alignment))
                .max()
                .unwrap_or(1);
            disc.max(max_case)
        }
        ValType::Option(inner) => 1u32.max(alignment(inner)),
        ValType::Result { ok, err } => {
            let a_ok = ok.as_deref().map_or(1, alignment);
            let a_err = err.as_deref().map_or(1, alignment);
            1u32.max(a_ok).max(a_err)
        }
    }
}

/// Computes field byte offsets, total aligned size, and alignment for a sequence of types.
pub fn elem_offsets<'a>(
    tys: impl IntoIterator<Item = &'a ValType>,
) -> ComponentResult<(Vec<u32>, u32, u32)> {
    let mut offsets = Vec::new();
    let mut cur = 0u32;
    let mut max_align = 1u32;
    for ty in tys {
        let a = alignment(ty);
        max_align = max_align.max(a);
        cur = align_to(cur, a)?;
        offsets.push(cur);
        cur = cur
            .checked_add(byte_size(ty)?)
            .ok_or_else(|| ComponentError::canon("Canonical ABI record/tuple size overflow"))?;
    }
    let total = align_to(cur, max_align)?;
    Ok((offsets, total, max_align))
}

/// Returns the byte offset of the payload inside a variant-like type with `num_cases` and case types.
pub fn variant_payload_offset<'a>(
    num_cases: usize,
    payloads: impl IntoIterator<Item = Option<&'a ValType>>,
) -> ComponentResult<u32> {
    let disc = discriminant_size(num_cases);
    let max_payload_align = payloads
        .into_iter()
        .flatten()
        .map(alignment)
        .max()
        .unwrap_or(1);
    align_to(disc, max_payload_align)
}

/// Returns the linear-memory byte size of `ty`.
pub fn byte_size(ty: &ValType) -> ComponentResult<u32> {
    match ty {
        ValType::Bool | ValType::S8 | ValType::U8 => Ok(1),
        ValType::S16 | ValType::U16 => Ok(2),
        ValType::S32
        | ValType::U32
        | ValType::F32
        | ValType::Char
        | ValType::Own(_)
        | ValType::Borrow(_)
        | ValType::Future(_)
        | ValType::Stream(_)
        | ValType::ErrorContext => Ok(4),
        ValType::S64 | ValType::U64 | ValType::F64 | ValType::String | ValType::List(_) => Ok(8),
        ValType::Record(fields) => Ok(elem_offsets(fields.iter().map(|(_, t)| t))?.1),
        ValType::Tuple(elems) => Ok(elem_offsets(elems.iter())?.1),
        ValType::Flags(labels) => Ok(flags_byte_size(labels.len())),
        ValType::Enum(cases) => Ok(discriminant_size(cases.len())),
        ValType::Variant(cases) => {
            variant_layout_size(cases.len(), cases.iter().map(|c| c.ty.as_ref()))
        }
        ValType::Option(inner) => variant_layout_size(2, [None, Some(inner.as_ref())]),
        ValType::Result { ok, err } => variant_layout_size(2, [ok.as_deref(), err.as_deref()]),
    }
}

fn variant_layout_size<'a>(
    num_cases: usize,
    payloads: impl IntoIterator<Item = Option<&'a ValType>>,
) -> ComponentResult<u32> {
    let collected: Vec<Option<&'a ValType>> = payloads.into_iter().collect();
    let disc = discriminant_size(num_cases);
    let max_case_align = collected
        .iter()
        .flatten()
        .map(|t| alignment(t))
        .max()
        .unwrap_or(1);
    let total_align = disc.max(max_case_align);
    let payload_off = align_to(disc, max_case_align)?;
    let mut max_case_size = 0u32;
    for t in collected.into_iter().flatten() {
        max_case_size = max_case_size.max(byte_size(t)?);
    }
    let end = payload_off
        .checked_add(max_case_size)
        .ok_or_else(|| ComponentError::canon("variant byte size overflow"))?;
    align_to(end, total_align)
}

/// Joins two flat core WebAssembly types across variant cases per `CanonicalABI.md`.
#[inline]
pub const fn join_flat(a: CoreValType, b: CoreValType) -> CoreValType {
    match (a, b) {
        (CoreValType::I32, CoreValType::I32) => CoreValType::I32,
        (CoreValType::I64, CoreValType::I64) => CoreValType::I64,
        (CoreValType::F32, CoreValType::F32) => CoreValType::F32,
        (CoreValType::F64, CoreValType::F64) => CoreValType::F64,
        (CoreValType::I32, CoreValType::F32) | (CoreValType::F32, CoreValType::I32) => {
            CoreValType::I32
        }
        _ => CoreValType::I64,
    }
}

/// Returns the joined flat payload types (excluding the leading discriminant `i32`) for variant cases.
pub fn flatten_variant_payload<'a>(
    payloads: impl IntoIterator<Item = Option<&'a ValType>>,
) -> Vec<CoreValType> {
    let mut joined: Vec<CoreValType> = Vec::new();
    for ty in payloads.into_iter().flatten() {
        let flat = flat_types(ty);
        for (i, ct) in flat.into_iter().enumerate() {
            if i < joined.len() {
                joined[i] = join_flat(joined[i], ct);
            } else {
                joined.push(ct);
            }
        }
    }
    joined
}

/// Returns the flat core WebAssembly value types representing `ty`.
pub fn flat_types(ty: &ValType) -> Vec<CoreValType> {
    match ty {
        ValType::Bool
        | ValType::S8
        | ValType::U8
        | ValType::S16
        | ValType::U16
        | ValType::S32
        | ValType::U32
        | ValType::Char
        | ValType::Enum(_)
        | ValType::Own(_)
        | ValType::Borrow(_)
        | ValType::Future(_)
        | ValType::Stream(_)
        | ValType::ErrorContext => vec![CoreValType::I32],
        ValType::S64 | ValType::U64 => vec![CoreValType::I64],
        ValType::F32 => vec![CoreValType::F32],
        ValType::F64 => vec![CoreValType::F64],
        ValType::String | ValType::List(_) => vec![CoreValType::I32, CoreValType::I32],
        ValType::Flags(labels) => vec![CoreValType::I32; flags_u32_count(labels.len())],
        ValType::Record(fields) => fields.iter().flat_map(|(_, t)| flat_types(t)).collect(),
        ValType::Tuple(elems) => elems.iter().flat_map(flat_types).collect(),
        ValType::Variant(cases) => {
            let mut out = vec![CoreValType::I32];
            out.extend(flatten_variant_payload(cases.iter().map(|c| c.ty.as_ref())));
            out
        }
        ValType::Option(inner) => {
            let mut out = vec![CoreValType::I32];
            out.extend(flatten_variant_payload([None, Some(inner.as_ref())]));
            out
        }
        ValType::Result { ok, err } => {
            let mut out = vec![CoreValType::I32];
            out.extend(flatten_variant_payload([ok.as_deref(), err.as_deref()]));
            out
        }
    }
}

/// Computes the core WebAssembly function signature expected for `canon lift` of `func_ty`.
pub fn core_func_type_for_lift(func_ty: &ComponentFuncType) -> CoreFuncType {
    let flat_params: Vec<CoreValType> = func_ty
        .params
        .iter()
        .flat_map(|(_, t)| flat_types(t))
        .collect();
    let params = if flat_params.len() > MAX_FLAT_PARAMS {
        vec![CoreValType::I32]
    } else {
        flat_params
    };
    let flat_results = func_ty.result.as_ref().map_or_else(Vec::new, flat_types);
    let results = if flat_results.len() > MAX_FLAT_RESULTS {
        vec![CoreValType::I32]
    } else {
        flat_results
    };
    CoreFuncType::new(params, results)
}

/// Computes the core WebAssembly function signature exposed by `canon lower` of `func_ty`.
pub fn core_func_type_for_lower(func_ty: &ComponentFuncType) -> CoreFuncType {
    let flat_params: Vec<CoreValType> = func_ty
        .params
        .iter()
        .flat_map(|(_, t)| flat_types(t))
        .collect();
    let mut params = if flat_params.len() > MAX_FLAT_PARAMS {
        vec![CoreValType::I32]
    } else {
        flat_params
    };
    let flat_results = func_ty.result.as_ref().map_or_else(Vec::new, flat_types);
    let results = if flat_results.len() > MAX_FLAT_RESULTS {
        params.push(CoreValType::I32); // caller-allocated retptr
        Vec::new()
    } else {
        flat_results
    };
    CoreFuncType::new(params, results)
}

/// Computes the core WebAssembly function signature required for a `post-return` function.
pub fn core_func_type_for_post_return(func_ty: &ComponentFuncType) -> CoreFuncType {
    let lift_sig = core_func_type_for_lift(func_ty);
    CoreFuncType::new(lift_sig.results, Vec::new())
}

/// Computes the core WebAssembly function signature expected for an async `canon lift` of `func_ty`.
///
/// With a `callback` function, the lifted entry point returns a single `i32` callback status code;
/// without a callback (stackful async), it returns no core values and delivers results via `task.return`.
pub fn core_func_type_for_async_lift(
    func_ty: &ComponentFuncType,
    has_callback: bool,
) -> CoreFuncType {
    let flat_params: Vec<CoreValType> = func_ty
        .params
        .iter()
        .flat_map(|(_, t)| flat_types(t))
        .collect();
    let params = if flat_params.len() > MAX_FLAT_PARAMS {
        vec![CoreValType::I32]
    } else {
        flat_params
    };
    let results = if has_callback {
        vec![CoreValType::I32]
    } else {
        Vec::new()
    };
    CoreFuncType::new(params, results)
}

/// Computes the core WebAssembly function signature exposed by an async `canon lower` of `func_ty`.
///
/// Flattened parameters (at most [`MAX_FLAT_ASYNC_PARAMS`], or a single spilled `i32` pointer) are
/// followed by an optional `i32` return pointer whenever `func_ty.result` flattens to one or more
/// core slots, and the call returns a packed `i32` subtask status/handle code.
pub fn core_func_type_for_async_lower(func_ty: &ComponentFuncType) -> CoreFuncType {
    let flat_params: Vec<CoreValType> = func_ty
        .params
        .iter()
        .flat_map(|(_, t)| flat_types(t))
        .collect();
    let mut params = if flat_params.len() > MAX_FLAT_ASYNC_PARAMS {
        vec![CoreValType::I32]
    } else {
        flat_params
    };
    let flat_results = func_ty.result.as_ref().map_or_else(Vec::new, flat_types);
    if !flat_results.is_empty() {
        params.push(CoreValType::I32);
    }
    CoreFuncType::new(params, vec![CoreValType::I32])
}

/// Computes the core WebAssembly function signature of `canon task.return` for `result_ty`.
pub fn core_func_type_for_task_return(result_ty: Option<&ValType>) -> CoreFuncType {
    let flat_params = result_ty.map_or_else(Vec::new, flat_types);
    let params = if flat_params.len() > MAX_FLAT_PARAMS {
        vec![CoreValType::I32]
    } else {
        flat_params
    };
    CoreFuncType::new(params, Vec::new())
}

// -----------------------------------------------------------------------------
// High-level Function Call Entry Points (`lift_call` & `lower_call`)
// -----------------------------------------------------------------------------

/// Invokes a lifted guest core function (`canon lift`), lowering `args`, calling the core export,
/// lifting the result, invoking any `post-return`, and auto-releasing call-scoped borrows.
pub fn invoke_lifted(
    store: &mut Store,
    core_func: Func,
    func_ty: &ComponentFuncType,
    opts: &CanonRuntimeOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    args: &[ComponentVal],
) -> ComponentResult<Option<ComponentVal>> {
    if args.len() != func_ty.params.len() {
        return Err(ComponentError::canon(format!(
            "argument count mismatch: expected {}, got {}",
            func_ty.params.len(),
            args.len()
        )));
    }

    let mut borrow_guard = crate::resource::ActiveCallScope::new(Arc::clone(resources));
    let mut lower_journal = TransferJournal::new();

    let flat_param_types: Vec<CoreValType> = func_ty
        .params
        .iter()
        .flat_map(|(_, t)| flat_types(t))
        .collect();

    let core_args = if flat_param_types.len() > MAX_FLAT_PARAMS {
        let param_tys: Vec<ValType> = func_ty.params.iter().map(|(_, t)| t.clone()).collect();
        let tuple_ty = ValType::Tuple(param_tys);
        let tuple_val = ComponentVal::Tuple(args.to_vec());
        let size = byte_size(&tuple_ty)?;
        let align = alignment(&tuple_ty);
        let ptr = match alloc_guest(store, opts, align, size) {
            Ok(p) => p,
            Err(e) => {
                lower_journal.rollback(resources, opts.async_state.as_ref());
                return Err(e);
            }
        };
        if let Err(e) = store_to_memory_journaled(
            store,
            opts,
            resources,
            borrow_guard.scope_mut(),
            &mut lower_journal,
            ptr,
            &tuple_ty,
            &tuple_val,
        ) {
            lower_journal.rollback(resources, opts.async_state.as_ref());
            return Err(e);
        }
        vec![Value::I32(ptr as i32)]
    } else {
        let mut out = Vec::with_capacity(flat_param_types.len());
        for ((_, ty), val) in func_ty.params.iter().zip(args.iter()) {
            if let Err(e) = lower_flat_journaled(
                store,
                opts,
                resources,
                borrow_guard.scope_mut(),
                &mut lower_journal,
                ty,
                val,
                &mut out,
            ) {
                lower_journal.rollback(resources, opts.async_state.as_ref());
                return Err(e);
            }
        }
        out
    };
    lower_journal.commit();

    let outcome = store.invoke(core_func, &core_args)?;
    let raw_results = match outcome {
        RunOutcome::Returned(vals) => vals,
        RunOutcome::Exception(exn) => {
            return Err(ComponentError::canon(format!(
                "uncaught WebAssembly exception: {exn:?}"
            )));
        }
        RunOutcome::Suspended { tag, .. } => {
            return Err(ComponentError::canon(format!(
                "component call suspended on unhandled tag {tag:?}"
            )));
        }
    };

    let lifted = if let Some(res_ty) = &func_ty.result {
        let flat_res_types = flat_types(res_ty);
        let mut result_borrow_scope = CallBorrowScope::new();
        let val = if flat_res_types.len() > MAX_FLAT_RESULTS {
            if raw_results.len() != 1 {
                return Err(ComponentError::canon(format!(
                    "expected 1 core return pointer, got {}",
                    raw_results.len()
                )));
            }
            let retptr = expect_i32(raw_results[0])? as u32;
            load_from_memory(
                store,
                opts,
                resources,
                &mut result_borrow_scope,
                retptr,
                res_ty,
            )?
        } else {
            let mut cursor = FlatCursor::new(&raw_results);
            let v = lift_flat(
                store,
                opts,
                resources,
                &mut result_borrow_scope,
                res_ty,
                &mut cursor,
            )?;
            cursor.ensure_empty()?;
            v
        };
        let pending_dtors = if let Ok(mut guard) = resources.lock() {
            result_borrow_scope.release_all(&mut guard)
        } else {
            Vec::new()
        };
        for dtor in pending_dtors {
            dtor.invoke(store)?;
        }
        Some(val)
    } else {
        if !raw_results.is_empty() {
            return Err(ComponentError::canon(format!(
                "expected 0 core return values for void component function, got {}",
                raw_results.len()
            )));
        }
        None
    };

    if let Some(post_return) = opts.post_return {
        match store.invoke(post_return, &raw_results)? {
            RunOutcome::Returned(_) => {}
            RunOutcome::Exception(exn) => {
                return Err(ComponentError::canon(format!(
                    "post-return threw uncaught exception: {exn:?}"
                )));
            }
            RunOutcome::Suspended { tag, .. } => {
                return Err(ComponentError::canon(format!(
                    "post-return suspended on unhandled tag {tag:?}"
                )));
            }
        }
    }

    borrow_guard.release();
    Ok(lifted)
}

/// Lifts core arguments for a `canon lower` call from a guest into a component/host function,
/// returning `(lifted_args, optional_retptr)`.
pub fn lift_lowered_args(
    store: &Store,
    func_ty: &ComponentFuncType,
    opts: &CanonRuntimeOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    core_args: &[Value],
) -> ComponentResult<(Vec<ComponentVal>, Option<u32>)> {
    let mut journal = TransferJournal::new();
    match lift_lowered_args_with_limit(
        store,
        func_ty,
        opts,
        resources,
        borrow_scope,
        &mut journal,
        core_args,
        MAX_FLAT_PARAMS,
        false,
    ) {
        Ok(res) => {
            journal.commit();
            Ok(res)
        }
        Err(e) => {
            journal.rollback(resources, opts.async_state.as_ref());
            Err(e)
        }
    }
}

/// Lifts core arguments for an async `canon lower` call using [`MAX_FLAT_ASYNC_PARAMS`] and a
/// trailing `retptr` iff `func_ty.result` flattens to one or more core slots, recording all
/// handle transfers in `journal` so the caller can roll back on pre-call failure.
#[allow(clippy::too_many_arguments)]
pub(crate) fn lift_async_lowered_args_journaled(
    store: &Store,
    func_ty: &ComponentFuncType,
    opts: &CanonRuntimeOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    journal: &mut TransferJournal,
    core_args: &[Value],
) -> ComponentResult<(Vec<ComponentVal>, Option<u32>)> {
    lift_lowered_args_with_limit(
        store,
        func_ty,
        opts,
        resources,
        borrow_scope,
        journal,
        core_args,
        MAX_FLAT_ASYNC_PARAMS,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn lift_lowered_args_with_limit(
    store: &Store,
    func_ty: &ComponentFuncType,
    opts: &CanonRuntimeOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    journal: &mut TransferJournal,
    core_args: &[Value],
    max_flat_params: usize,
    is_async_lower: bool,
) -> ComponentResult<(Vec<ComponentVal>, Option<u32>)> {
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

    let mut cursor = FlatCursor::new(core_args);
    let args = if flat_param_types.len() > max_flat_params {
        let ptr = expect_i32(cursor.next_val()?)? as u32;
        let param_tys: Vec<ValType> = func_ty.params.iter().map(|(_, t)| t.clone()).collect();
        let tuple_ty = ValType::Tuple(param_tys);
        let ComponentVal::Tuple(elems) = load_from_memory_journaled(
            store,
            opts,
            resources,
            borrow_scope,
            journal,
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
            out.push(lift_flat_journaled(
                store,
                opts,
                resources,
                borrow_scope,
                journal,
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
}

/// Validates guest buffer alignment and bounds against `opts.memory` before mutating async state.
pub(crate) fn check_aligned_range_opts(
    store: &Store,
    opts: &CanonRuntimeOptions,
    ptr: u32,
    align: u32,
    size: u32,
) -> ComponentResult<Memory> {
    let mem = require_memory(store, opts)?;
    check_aligned_range(store, mem, ptr, align, size)?;
    Ok(mem)
}

/// Lowers the result of a `canon lower` call back into guest core return values or `retptr`.
pub fn lower_lowered_result(
    store: &mut Store,
    func_ty: &ComponentFuncType,
    opts: &CanonRuntimeOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    retptr: Option<u32>,
    result: Option<ComponentVal>,
) -> ComponentResult<Vec<Value>> {
    let mut temp_scope = CallBorrowScope::new();
    let out = match (&func_ty.result, result) {
        (None, None) => Ok(Vec::new()),
        (None, Some(_)) => Err(ComponentError::canon(
            "void component function returned a value",
        )),
        (Some(_), None) => Err(ComponentError::canon(
            "non-void component function returned no value",
        )),
        (Some(res_ty), Some(val)) => {
            if let Some(ptr) = retptr {
                store_to_memory(store, opts, resources, &mut temp_scope, ptr, res_ty, &val)?;
                Ok(Vec::new())
            } else {
                let mut core_out = Vec::new();
                lower_flat(
                    store,
                    opts,
                    resources,
                    &mut temp_scope,
                    res_ty,
                    &val,
                    &mut core_out,
                )?;
                Ok(core_out)
            }
        }
    };
    let pending_dtors = if let Ok(mut guard) = resources.lock() {
        temp_scope.release_all(&mut guard)
    } else {
        Vec::new()
    };
    for dtor in pending_dtors {
        let _ = dtor.invoke(store);
    }
    out
}

// -----------------------------------------------------------------------------
// Flat Value Lifting & Lowering
// -----------------------------------------------------------------------------

/// Cursor iterating over flattened core WebAssembly [`Value`]s during lifting.
pub struct FlatCursor<'a> {
    slice: &'a [Value],
    pos: usize,
}

impl<'a> FlatCursor<'a> {
    /// Creates a new cursor at offset 0 of `slice`.
    pub fn new(slice: &'a [Value]) -> Self {
        Self { slice, pos: 0 }
    }

    /// Reads the next core value or returns a Canonical ABI error if exhausted.
    pub fn next_val(&mut self) -> ComponentResult<Value> {
        let v = *self
            .slice
            .get(self.pos)
            .ok_or_else(|| ComponentError::canon("unexpected end of flat core values"))?;
        self.pos += 1;
        Ok(v)
    }

    /// Verifies that all core values were consumed.
    pub fn ensure_empty(&self) -> ComponentResult<()> {
        if self.pos != self.slice.len() {
            return Err(ComponentError::canon(format!(
                "unconsumed {} flat core value(s)",
                self.slice.len() - self.pos
            )));
        }
        Ok(())
    }
}

/// Lifts a single [`ComponentVal`] of type `ty` from flattened core WebAssembly values.
pub fn lift_flat(
    store: &Store,
    opts: &CanonRuntimeOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    ty: &ValType,
    cursor: &mut FlatCursor<'_>,
) -> ComponentResult<ComponentVal> {
    let mut journal = TransferJournal::new();
    match lift_flat_journaled(
        store,
        opts,
        resources,
        borrow_scope,
        &mut journal,
        ty,
        cursor,
    ) {
        Ok(v) => {
            journal.commit();
            Ok(v)
        }
        Err(e) => {
            journal.rollback(resources, opts.async_state.as_ref());
            Err(e)
        }
    }
}

pub(crate) fn lift_flat_journaled(
    store: &Store,
    opts: &CanonRuntimeOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    journal: &mut TransferJournal,
    ty: &ValType,
    cursor: &mut FlatCursor<'_>,
) -> ComponentResult<ComponentVal> {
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
                ComponentError::canon(format!("invalid Unicode scalar value 0x{code:x} for char"))
            })?;
            Ok(ComponentVal::Char(ch))
        }
        ValType::String => {
            let ptr = expect_i32(cursor.next_val()?)? as u32;
            let len = expect_i32(cursor.next_val()?)? as u32;
            let s = load_string(store, opts, ptr, len)?;
            Ok(ComponentVal::String(s))
        }
        ValType::List(elem_ty) => {
            let ptr = expect_i32(cursor.next_val()?)? as u32;
            let len = expect_i32(cursor.next_val()?)? as u32;
            let items = load_list_journaled(
                store,
                opts,
                resources,
                borrow_scope,
                journal,
                ptr,
                len,
                elem_ty,
            )?;
            Ok(ComponentVal::List(items))
        }
        ValType::Record(fields) => {
            let mut out = Vec::with_capacity(fields.len());
            for (name, fty) in fields {
                let v = lift_flat_journaled(
                    store,
                    opts,
                    resources,
                    borrow_scope,
                    journal,
                    fty,
                    cursor,
                )?;
                out.push((name.clone(), v));
            }
            Ok(ComponentVal::Record(out))
        }
        ValType::Tuple(elems) => {
            let mut out = Vec::with_capacity(elems.len());
            for ety in elems {
                out.push(lift_flat_journaled(
                    store,
                    opts,
                    resources,
                    borrow_scope,
                    journal,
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
                ComponentError::canon(format!(
                    "enum discriminant {disc} out of bounds (have {} cases)",
                    cases.len()
                ))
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
                ComponentError::canon(format!(
                    "variant discriminant {disc} out of bounds (have {} cases)",
                    cases.len()
                ))
            })?;
            let payload = lift_variant_flat_payload(
                store,
                opts,
                resources,
                borrow_scope,
                journal,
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
            let joined = flatten_variant_payload([None, Some(inner.as_ref())]);
            let mut raw = Vec::with_capacity(joined.len());
            for _ in 0..joined.len() {
                raw.push(cursor.next_val()?);
            }
            match disc {
                0 => Ok(ComponentVal::Option(None)),
                1 => {
                    let payload = lift_variant_flat_payload(
                        store,
                        opts,
                        resources,
                        borrow_scope,
                        journal,
                        Some(inner.as_ref()),
                        &joined,
                        &raw,
                    )?;
                    Ok(ComponentVal::Option(payload.map(Box::new)))
                }
                _ => Err(ComponentError::canon(format!(
                    "option discriminant {disc} out of bounds (expected 0 or 1)"
                ))),
            }
        }
        ValType::Result { ok, err } => {
            let disc = expect_i32(cursor.next_val()?)? as u32;
            let joined = flatten_variant_payload([ok.as_deref(), err.as_deref()]);
            let mut raw = Vec::with_capacity(joined.len());
            for _ in 0..joined.len() {
                raw.push(cursor.next_val()?);
            }
            match disc {
                0 => {
                    let payload = lift_variant_flat_payload(
                        store,
                        opts,
                        resources,
                        borrow_scope,
                        journal,
                        ok.as_deref(),
                        &joined,
                        &raw,
                    )?;
                    Ok(ComponentVal::Result(Ok(payload.map(Box::new))))
                }
                1 => {
                    let payload = lift_variant_flat_payload(
                        store,
                        opts,
                        resources,
                        borrow_scope,
                        journal,
                        err.as_deref(),
                        &joined,
                        &raw,
                    )?;
                    Ok(ComponentVal::Result(Err(payload.map(Box::new))))
                }
                _ => Err(ComponentError::canon(format!(
                    "result discriminant {disc} out of bounds (expected 0 or 1)"
                ))),
            }
        }
        ValType::Own(type_id) => {
            let raw_handle = expect_i32(cursor.next_val()?)? as u32;
            let handle = resources
                .lock()
                .map_err(|_| ComponentError::resource("resource table lock poisoned"))?
                .transfer_own(*type_id, raw_handle)?;
            journal.record_own(*type_id, raw_handle, handle.table_id);
            Ok(ComponentVal::Own(handle))
        }
        ValType::Borrow(type_id) => {
            let raw_handle = expect_i32(cursor.next_val()?)? as u32;
            let (owner_id, handle) = resources
                .lock()
                .map_err(|_| ComponentError::resource("resource table lock poisoned"))?
                .lend(*type_id, raw_handle)?;
            borrow_scope.record_direct_lend(owner_id);
            Ok(ComponentVal::Borrow(handle))
        }
        ValType::Future(elem) => {
            let raw_handle = expect_i32(cursor.next_val()?)? as u32;
            let moved = lift_future_handle(opts, journal, elem.as_deref(), raw_handle)?;
            Ok(ComponentVal::Future(moved))
        }
        ValType::Stream(elem) => {
            let raw_handle = expect_i32(cursor.next_val()?)? as u32;
            let moved = lift_stream_handle(opts, journal, elem.as_deref(), raw_handle)?;
            Ok(ComponentVal::Stream(moved))
        }
        ValType::ErrorContext => {
            let raw_handle = expect_i32(cursor.next_val()?)? as u32;
            let cloned = lift_error_context_handle(opts, journal, raw_handle)?;
            Ok(ComponentVal::ErrorContext(cloned))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn lift_variant_flat_payload(
    store: &Store,
    opts: &CanonRuntimeOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    journal: &mut TransferJournal,
    payload_ty: Option<&ValType>,
    joined: &[CoreValType],
    raw: &[Value],
) -> ComponentResult<Option<ComponentVal>> {
    let Some(ty) = payload_ty else {
        return Ok(None);
    };
    let wanted = flat_types(ty);
    let mut coerced = Vec::with_capacity(wanted.len());
    for (i, &dst_ty) in wanted.iter().enumerate() {
        coerced.push(coerce_flat_from_joined(raw[i], joined[i], dst_ty)?);
    }
    let mut sub = FlatCursor::new(&coerced);
    let v = lift_flat_journaled(store, opts, resources, borrow_scope, journal, ty, &mut sub)?;
    sub.ensure_empty()?;
    Ok(Some(v))
}

/// Lowers a single [`ComponentVal`] of type `ty` into flattened core WebAssembly [`Value`]s.
pub fn lower_flat(
    store: &mut Store,
    opts: &CanonRuntimeOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    ty: &ValType,
    val: &ComponentVal,
    out: &mut Vec<Value>,
) -> ComponentResult<()> {
    let mut journal = TransferJournal::new();
    match lower_flat_journaled(
        store,
        opts,
        resources,
        borrow_scope,
        &mut journal,
        ty,
        val,
        out,
    ) {
        Ok(()) => {
            journal.commit();
            Ok(())
        }
        Err(e) => {
            journal.rollback(resources, opts.async_state.as_ref());
            Err(e)
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn lower_flat_journaled(
    store: &mut Store,
    opts: &CanonRuntimeOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    journal: &mut TransferJournal,
    ty: &ValType,
    val: &ComponentVal,
    out: &mut Vec<Value>,
) -> ComponentResult<()> {
    match (ty, val) {
        (ValType::Bool, ComponentVal::Bool(b)) => out.push(Value::I32(i32::from(*b))),
        (ValType::S8, ComponentVal::S8(v)) => out.push(Value::I32(i32::from(*v))),
        (ValType::U8, ComponentVal::U8(v)) => out.push(Value::I32(i32::from(*v))),
        (ValType::S16, ComponentVal::S16(v)) => out.push(Value::I32(i32::from(*v))),
        (ValType::U16, ComponentVal::U16(v)) => out.push(Value::I32(i32::from(*v))),
        (ValType::S32, ComponentVal::S32(v)) => out.push(Value::I32(*v)),
        (ValType::U32, ComponentVal::U32(v)) => out.push(Value::I32(*v as i32)),
        (ValType::S64, ComponentVal::S64(v)) => out.push(Value::I64(*v)),
        (ValType::U64, ComponentVal::U64(v)) => out.push(Value::I64(*v as i64)),
        (ValType::F32, ComponentVal::F32(v)) => out.push(Value::F32(v.to_bits())),
        (ValType::F64, ComponentVal::F64(v)) => out.push(Value::F64(v.to_bits())),
        (ValType::Char, ComponentVal::Char(c)) => out.push(Value::I32(*c as u32 as i32)),
        (ValType::String, ComponentVal::String(s)) => {
            let (ptr, len) = store_string(store, opts, s)?;
            out.push(Value::I32(ptr as i32));
            out.push(Value::I32(len as i32));
        }
        (ValType::List(elem_ty), ComponentVal::List(items)) => {
            let (ptr, len) = store_list_journaled(
                store,
                opts,
                resources,
                borrow_scope,
                journal,
                elem_ty,
                items,
            )?;
            out.push(Value::I32(ptr as i32));
            out.push(Value::I32(len as i32));
        }
        (ValType::Record(fields), ComponentVal::Record(vals)) => {
            if fields.len() != vals.len() {
                return Err(ComponentError::canon("record field count mismatch"));
            }
            for ((expected_name, fty), (got_name, fval)) in fields.iter().zip(vals.iter()) {
                if expected_name != got_name {
                    return Err(ComponentError::canon(format!(
                        "record field name mismatch: expected '{expected_name}', got '{got_name}'"
                    )));
                }
                lower_flat_journaled(
                    store,
                    opts,
                    resources,
                    borrow_scope,
                    journal,
                    fty,
                    fval,
                    out,
                )?;
            }
        }
        (ValType::Tuple(elems), ComponentVal::Tuple(vals)) => {
            if elems.len() != vals.len() {
                return Err(ComponentError::canon("tuple element count mismatch"));
            }
            for (ety, eval) in elems.iter().zip(vals.iter()) {
                lower_flat_journaled(
                    store,
                    opts,
                    resources,
                    borrow_scope,
                    journal,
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
                out.push(Value::I32(w as i32));
            }
        }
        (ValType::Enum(cases), ComponentVal::Enum { discriminant, .. }) => {
            if (*discriminant as usize) >= cases.len() {
                return Err(ComponentError::canon(format!(
                    "enum discriminant {discriminant} out of bounds"
                )));
            }
            out.push(Value::I32(*discriminant as i32));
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
                ComponentError::canon(format!("variant discriminant {discriminant} out of bounds"))
            })?;
            let joined = flatten_variant_payload(cases.iter().map(|c| c.ty.as_ref()));
            out.push(Value::I32(*discriminant as i32));
            lower_variant_flat_payload(
                store,
                opts,
                resources,
                borrow_scope,
                journal,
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
                    out.push(Value::I32(0));
                    for &ct in &joined {
                        out.push(zero_core_value(ct));
                    }
                }
                Some(v) => {
                    out.push(Value::I32(1));
                    lower_variant_flat_payload(
                        store,
                        opts,
                        resources,
                        borrow_scope,
                        journal,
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
                    out.push(Value::I32(0));
                    lower_variant_flat_payload(
                        store,
                        opts,
                        resources,
                        borrow_scope,
                        journal,
                        ok.as_deref(),
                        v.as_deref(),
                        &joined,
                        out,
                    )?;
                }
                Err(v) => {
                    out.push(Value::I32(1));
                    lower_variant_flat_payload(
                        store,
                        opts,
                        resources,
                        borrow_scope,
                        journal,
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
                return Err(ComponentError::resource(
                    "own<R> value resource type or ownership mismatch",
                ));
            }
            let transferred = resources
                .lock()
                .map_err(|_| ComponentError::resource("resource table lock poisoned"))?
                .transfer_own(*type_id, h.table_id)?;
            journal.record_own(*type_id, h.table_id, transferred.table_id);
            out.push(Value::I32(transferred.table_id as i32));
        }
        (ValType::Borrow(type_id), ComponentVal::Borrow(h) | ComponentVal::Own(h)) => {
            if h.type_id != *type_id {
                return Err(ComponentError::resource(
                    "borrow<R> value resource type mismatch",
                ));
            }
            let core_val = lower_borrow_handle(resources, borrow_scope, *type_id, h.table_id)?;
            out.push(Value::I32(core_val as i32));
        }
        (ValType::Future(elem), ComponentVal::Future(h)) => {
            let moved = lower_future_handle(opts, journal, elem.as_deref(), *h)?;
            out.push(Value::I32(moved as i32));
        }
        (ValType::Stream(elem), ComponentVal::Stream(h)) => {
            let moved = lower_stream_handle(opts, journal, elem.as_deref(), *h)?;
            out.push(Value::I32(moved as i32));
        }
        (ValType::ErrorContext, ComponentVal::ErrorContext(h)) => {
            let cloned = lower_error_context_handle(opts, journal, *h)?;
            out.push(Value::I32(cloned as i32));
        }
        _ => {
            return Err(ComponentError::canon(format!(
                "value/type mismatch during Canonical ABI lowering for type {ty:?}"
            )));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn lower_variant_flat_payload(
    store: &mut Store,
    opts: &CanonRuntimeOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    journal: &mut TransferJournal,
    payload_ty: Option<&ValType>,
    payload_val: Option<&ComponentVal>,
    joined: &[CoreValType],
    out: &mut Vec<Value>,
) -> ComponentResult<()> {
    let mut lowered = Vec::new();
    let src_types = match (payload_ty, payload_val) {
        (None, None) => Vec::new(),
        (Some(ty), Some(val)) => {
            lower_flat_journaled(
                store,
                opts,
                resources,
                borrow_scope,
                journal,
                ty,
                val,
                &mut lowered,
            )?;
            flat_types(ty)
        }
        _ => {
            return Err(ComponentError::canon(
                "variant/result payload presence mismatch",
            ));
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
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    type_id: crate::types::ResourceTypeId,
    source_handle: u32,
) -> ComponentResult<u32> {
    let mut guard = resources
        .lock()
        .map_err(|_| ComponentError::resource("resource table lock poisoned"))?;
    if guard.is_locally_defined(type_id) {
        // Per Canonical ABI spec: when lowering borrow<R> to the defining instance, pass `rep`
        // directly while still incrementing `num_lends` for the duration of the call.
        let (owner_id, borrowed) = guard.lend(type_id, source_handle)?;
        borrow_scope.record_direct_lend(owner_id);
        Ok(borrowed.rep)
    } else {
        let borrowed = guard.create_borrow(type_id, source_handle)?;
        borrow_scope.record_borrow_handle(type_id, borrowed.table_id);
        Ok(borrowed.table_id)
    }
}

// -----------------------------------------------------------------------------
// Linear Memory Loading & Storing (CanonicalABI.md)
// -----------------------------------------------------------------------------

/// Loads and lifts a [`ComponentVal`] of type `ty` from guest linear memory at `ptr`.
pub fn load_from_memory(
    store: &Store,
    opts: &CanonRuntimeOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    ptr: u32,
    ty: &ValType,
) -> ComponentResult<ComponentVal> {
    let mut journal = TransferJournal::new();
    match load_from_memory_journaled(store, opts, resources, borrow_scope, &mut journal, ptr, ty) {
        Ok(v) => {
            journal.commit();
            Ok(v)
        }
        Err(e) => {
            journal.rollback(resources, opts.async_state.as_ref());
            Err(e)
        }
    }
}

pub(crate) fn load_from_memory_journaled(
    store: &Store,
    opts: &CanonRuntimeOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    journal: &mut TransferJournal,
    ptr: u32,
    ty: &ValType,
) -> ComponentResult<ComponentVal> {
    let mem = require_memory(store, opts)?;
    let align = alignment(ty);
    let size = byte_size(ty)?;
    check_aligned_range(store, mem, ptr, align, size)?;

    match ty {
        ValType::Bool => Ok(ComponentVal::Bool(read_u8(store, mem, ptr)? != 0)),
        ValType::S8 => Ok(ComponentVal::S8(read_u8(store, mem, ptr)? as i8)),
        ValType::U8 => Ok(ComponentVal::U8(read_u8(store, mem, ptr)?)),
        ValType::S16 => Ok(ComponentVal::S16(read_u16(store, mem, ptr)? as i16)),
        ValType::U16 => Ok(ComponentVal::U16(read_u16(store, mem, ptr)?)),
        ValType::S32 => Ok(ComponentVal::S32(read_u32(store, mem, ptr)? as i32)),
        ValType::U32 => Ok(ComponentVal::U32(read_u32(store, mem, ptr)?)),
        ValType::S64 => Ok(ComponentVal::S64(read_u64(store, mem, ptr)? as i64)),
        ValType::U64 => Ok(ComponentVal::U64(read_u64(store, mem, ptr)?)),
        ValType::F32 => Ok(ComponentVal::F32(canonicalize_f32(read_u32(
            store, mem, ptr,
        )?))),
        ValType::F64 => Ok(ComponentVal::F64(canonicalize_f64(read_u64(
            store, mem, ptr,
        )?))),
        ValType::Char => {
            let code = read_u32(store, mem, ptr)?;
            let ch = char::from_u32(code).ok_or_else(|| {
                ComponentError::canon(format!("invalid Unicode scalar value 0x{code:x} for char"))
            })?;
            Ok(ComponentVal::Char(ch))
        }
        ValType::String => {
            let data_ptr = read_u32(store, mem, ptr)?;
            let data_len = read_u32(store, mem, checked_ptr_add(ptr, 4)?)?;
            Ok(ComponentVal::String(load_string(
                store, opts, data_ptr, data_len,
            )?))
        }
        ValType::List(elem_ty) => {
            let data_ptr = read_u32(store, mem, ptr)?;
            let data_len = read_u32(store, mem, checked_ptr_add(ptr, 4)?)?;
            let items = load_list_journaled(
                store,
                opts,
                resources,
                borrow_scope,
                journal,
                data_ptr,
                data_len,
                elem_ty,
            )?;
            Ok(ComponentVal::List(items))
        }
        ValType::Record(fields) => {
            let (offsets, _, _) = elem_offsets(fields.iter().map(|(_, t)| t))?;
            let mut out = Vec::with_capacity(fields.len());
            for ((name, fty), off) in fields.iter().zip(offsets) {
                let field_ptr = checked_ptr_add(ptr, off)?;
                let v = load_from_memory_journaled(
                    store,
                    opts,
                    resources,
                    borrow_scope,
                    journal,
                    field_ptr,
                    fty,
                )?;
                out.push((name.clone(), v));
            }
            Ok(ComponentVal::Record(out))
        }
        ValType::Tuple(elems) => {
            let (offsets, _, _) = elem_offsets(elems.iter())?;
            let mut out = Vec::with_capacity(elems.len());
            for (ety, off) in elems.iter().zip(offsets) {
                let elem_ptr = checked_ptr_add(ptr, off)?;
                out.push(load_from_memory_journaled(
                    store,
                    opts,
                    resources,
                    borrow_scope,
                    journal,
                    elem_ptr,
                    ety,
                )?);
            }
            Ok(ComponentVal::Tuple(out))
        }
        ValType::Flags(labels) => {
            let words = load_flags_mem(store, mem, ptr, labels.len())?;
            Ok(ComponentVal::Flags(words))
        }
        ValType::Enum(cases) => {
            let disc = load_discriminant(store, mem, ptr, cases.len())?;
            let name = cases.get(disc as usize).ok_or_else(|| {
                ComponentError::canon(format!(
                    "enum discriminant {disc} out of bounds (have {} cases)",
                    cases.len()
                ))
            })?;
            Ok(ComponentVal::Enum {
                discriminant: disc,
                name: name.clone(),
            })
        }
        ValType::Variant(cases) => {
            let disc = load_discriminant(store, mem, ptr, cases.len())?;
            let case = cases.get(disc as usize).ok_or_else(|| {
                ComponentError::canon(format!(
                    "variant discriminant {disc} out of bounds (have {} cases)",
                    cases.len()
                ))
            })?;
            let payload_off =
                variant_payload_offset(cases.len(), cases.iter().map(|c| c.ty.as_ref()))?;
            let payload = match &case.ty {
                None => None,
                Some(pty) => Some(Box::new(load_from_memory_journaled(
                    store,
                    opts,
                    resources,
                    borrow_scope,
                    journal,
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
            let disc = load_discriminant(store, mem, ptr, 2)?;
            match disc {
                0 => Ok(ComponentVal::Option(None)),
                1 => {
                    let payload_off = variant_payload_offset(2, [None, Some(inner.as_ref())])?;
                    let v = load_from_memory_journaled(
                        store,
                        opts,
                        resources,
                        borrow_scope,
                        journal,
                        checked_ptr_add(ptr, payload_off)?,
                        inner,
                    )?;
                    Ok(ComponentVal::Option(Some(Box::new(v))))
                }
                _ => Err(ComponentError::canon(format!(
                    "option discriminant {disc} out of bounds (expected 0 or 1)"
                ))),
            }
        }
        ValType::Result { ok, err } => {
            let disc = load_discriminant(store, mem, ptr, 2)?;
            let payload_off = variant_payload_offset(2, [ok.as_deref(), err.as_deref()])?;
            match disc {
                0 => {
                    let payload = match ok.as_deref() {
                        None => None,
                        Some(ty) => Some(Box::new(load_from_memory_journaled(
                            store,
                            opts,
                            resources,
                            borrow_scope,
                            journal,
                            checked_ptr_add(ptr, payload_off)?,
                            ty,
                        )?)),
                    };
                    Ok(ComponentVal::Result(Ok(payload)))
                }
                1 => {
                    let payload = match err.as_deref() {
                        None => None,
                        Some(ty) => Some(Box::new(load_from_memory_journaled(
                            store,
                            opts,
                            resources,
                            borrow_scope,
                            journal,
                            checked_ptr_add(ptr, payload_off)?,
                            ty,
                        )?)),
                    };
                    Ok(ComponentVal::Result(Err(payload)))
                }
                _ => Err(ComponentError::canon(format!(
                    "result discriminant {disc} out of bounds (expected 0 or 1)"
                ))),
            }
        }
        ValType::Own(type_id) => {
            let raw_handle = read_u32(store, mem, ptr)?;
            let handle = resources
                .lock()
                .map_err(|_| ComponentError::resource("resource table lock poisoned"))?
                .transfer_own(*type_id, raw_handle)?;
            journal.record_own(*type_id, raw_handle, handle.table_id);
            Ok(ComponentVal::Own(handle))
        }
        ValType::Borrow(type_id) => {
            let raw_handle = read_u32(store, mem, ptr)?;
            let (owner_id, handle) = resources
                .lock()
                .map_err(|_| ComponentError::resource("resource table lock poisoned"))?
                .lend(*type_id, raw_handle)?;
            borrow_scope.record_direct_lend(owner_id);
            Ok(ComponentVal::Borrow(handle))
        }
        ValType::Future(elem) => {
            let raw_handle = read_u32(store, mem, ptr)?;
            let moved = lift_future_handle(opts, journal, elem.as_deref(), raw_handle)?;
            Ok(ComponentVal::Future(moved))
        }
        ValType::Stream(elem) => {
            let raw_handle = read_u32(store, mem, ptr)?;
            let moved = lift_stream_handle(opts, journal, elem.as_deref(), raw_handle)?;
            Ok(ComponentVal::Stream(moved))
        }
        ValType::ErrorContext => {
            let raw_handle = read_u32(store, mem, ptr)?;
            let cloned = lift_error_context_handle(opts, journal, raw_handle)?;
            Ok(ComponentVal::ErrorContext(cloned))
        }
    }
}

/// Lowers and stores a [`ComponentVal`] of type `ty` into guest linear memory at `ptr`.
pub fn store_to_memory(
    store: &mut Store,
    opts: &CanonRuntimeOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    ptr: u32,
    ty: &ValType,
    val: &ComponentVal,
) -> ComponentResult<()> {
    let mut journal = TransferJournal::new();
    match store_to_memory_journaled(
        store,
        opts,
        resources,
        borrow_scope,
        &mut journal,
        ptr,
        ty,
        val,
    ) {
        Ok(()) => {
            journal.commit();
            Ok(())
        }
        Err(e) => {
            journal.rollback(resources, opts.async_state.as_ref());
            Err(e)
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn store_to_memory_journaled(
    store: &mut Store,
    opts: &CanonRuntimeOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    journal: &mut TransferJournal,
    ptr: u32,
    ty: &ValType,
    val: &ComponentVal,
) -> ComponentResult<()> {
    let mem = require_memory(store, opts)?;
    let align = alignment(ty);
    let size = byte_size(ty)?;
    check_aligned_range(store, mem, ptr, align, size)?;

    match (ty, val) {
        (ValType::Bool, ComponentVal::Bool(b)) => write_bytes(store, mem, ptr, &[u8::from(*b)]),
        (ValType::S8, ComponentVal::S8(v)) => write_bytes(store, mem, ptr, &[*v as u8]),
        (ValType::U8, ComponentVal::U8(v)) => write_bytes(store, mem, ptr, &[*v]),
        (ValType::S16, ComponentVal::S16(v)) => write_bytes(store, mem, ptr, &v.to_le_bytes()),
        (ValType::U16, ComponentVal::U16(v)) => write_bytes(store, mem, ptr, &v.to_le_bytes()),
        (ValType::S32, ComponentVal::S32(v)) => write_bytes(store, mem, ptr, &v.to_le_bytes()),
        (ValType::U32, ComponentVal::U32(v)) => write_bytes(store, mem, ptr, &v.to_le_bytes()),
        (ValType::S64, ComponentVal::S64(v)) => write_bytes(store, mem, ptr, &v.to_le_bytes()),
        (ValType::U64, ComponentVal::U64(v)) => write_bytes(store, mem, ptr, &v.to_le_bytes()),
        (ValType::F32, ComponentVal::F32(v)) => {
            write_bytes(store, mem, ptr, &v.to_bits().to_le_bytes())
        }
        (ValType::F64, ComponentVal::F64(v)) => {
            write_bytes(store, mem, ptr, &v.to_bits().to_le_bytes())
        }
        (ValType::Char, ComponentVal::Char(c)) => {
            write_bytes(store, mem, ptr, &(*c as u32).to_le_bytes())
        }
        (ValType::String, ComponentVal::String(s)) => {
            let (data_ptr, data_len) = store_string(store, opts, s)?;
            write_bytes(store, mem, ptr, &data_ptr.to_le_bytes())?;
            write_bytes(
                store,
                mem,
                checked_ptr_add(ptr, 4)?,
                &data_len.to_le_bytes(),
            )
        }
        (ValType::List(elem_ty), ComponentVal::List(items)) => {
            let (data_ptr, data_len) = store_list_journaled(
                store,
                opts,
                resources,
                borrow_scope,
                journal,
                elem_ty,
                items,
            )?;
            write_bytes(store, mem, ptr, &data_ptr.to_le_bytes())?;
            write_bytes(
                store,
                mem,
                checked_ptr_add(ptr, 4)?,
                &data_len.to_le_bytes(),
            )
        }
        (ValType::Record(fields), ComponentVal::Record(vals)) => {
            if fields.len() != vals.len() {
                return Err(ComponentError::canon("record field count mismatch"));
            }
            let (offsets, _, _) = elem_offsets(fields.iter().map(|(_, t)| t))?;
            for (((expected_name, fty), (got_name, fval)), off) in
                fields.iter().zip(vals.iter()).zip(offsets)
            {
                if expected_name != got_name {
                    return Err(ComponentError::canon(format!(
                        "record field name mismatch: expected '{expected_name}', got '{got_name}'"
                    )));
                }
                let field_ptr = checked_ptr_add(ptr, off)?;
                store_to_memory_journaled(
                    store,
                    opts,
                    resources,
                    borrow_scope,
                    journal,
                    field_ptr,
                    fty,
                    fval,
                )?;
            }
            Ok(())
        }
        (ValType::Tuple(elems), ComponentVal::Tuple(vals)) => {
            if elems.len() != vals.len() {
                return Err(ComponentError::canon("tuple element count mismatch"));
            }
            let (offsets, _, _) = elem_offsets(elems.iter())?;
            for ((ety, eval), off) in elems.iter().zip(vals.iter()).zip(offsets) {
                let elem_ptr = checked_ptr_add(ptr, off)?;
                store_to_memory_journaled(
                    store,
                    opts,
                    resources,
                    borrow_scope,
                    journal,
                    elem_ptr,
                    ety,
                    eval,
                )?;
            }
            Ok(())
        }
        (ValType::Flags(labels), ComponentVal::Flags(words)) => {
            store_flags_mem(store, mem, ptr, labels.len(), words)
        }
        (ValType::Enum(cases), ComponentVal::Enum { discriminant, .. }) => {
            if (*discriminant as usize) >= cases.len() {
                return Err(ComponentError::canon(format!(
                    "enum discriminant {discriminant} out of bounds"
                )));
            }
            store_discriminant(store, mem, ptr, cases.len(), *discriminant)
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
                ComponentError::canon(format!("variant discriminant {discriminant} out of bounds"))
            })?;
            store_discriminant(store, mem, ptr, cases.len(), *discriminant)?;
            let payload_off =
                variant_payload_offset(cases.len(), cases.iter().map(|c| c.ty.as_ref()))?;
            match (&case.ty, payload.as_deref()) {
                (None, None) => Ok(()),
                (Some(pty), Some(pval)) => store_to_memory_journaled(
                    store,
                    opts,
                    resources,
                    borrow_scope,
                    journal,
                    checked_ptr_add(ptr, payload_off)?,
                    pty,
                    pval,
                ),
                _ => Err(ComponentError::canon("variant payload presence mismatch")),
            }
        }
        (ValType::Option(inner), ComponentVal::Option(opt)) => match opt {
            None => store_discriminant(store, mem, ptr, 2, 0),
            Some(v) => {
                store_discriminant(store, mem, ptr, 2, 1)?;
                let payload_off = variant_payload_offset(2, [None, Some(inner.as_ref())])?;
                store_to_memory_journaled(
                    store,
                    opts,
                    resources,
                    borrow_scope,
                    journal,
                    checked_ptr_add(ptr, payload_off)?,
                    inner,
                    v,
                )
            }
        },
        (ValType::Result { ok, err }, ComponentVal::Result(res)) => {
            let payload_off = variant_payload_offset(2, [ok.as_deref(), err.as_deref()])?;
            match res {
                Ok(v) => {
                    store_discriminant(store, mem, ptr, 2, 0)?;
                    match (ok.as_deref(), v.as_deref()) {
                        (None, None) => Ok(()),
                        (Some(pty), Some(pval)) => store_to_memory_journaled(
                            store,
                            opts,
                            resources,
                            borrow_scope,
                            journal,
                            checked_ptr_add(ptr, payload_off)?,
                            pty,
                            pval,
                        ),
                        _ => Err(ComponentError::canon("result ok payload presence mismatch")),
                    }
                }
                Err(v) => {
                    store_discriminant(store, mem, ptr, 2, 1)?;
                    match (err.as_deref(), v.as_deref()) {
                        (None, None) => Ok(()),
                        (Some(pty), Some(pval)) => store_to_memory_journaled(
                            store,
                            opts,
                            resources,
                            borrow_scope,
                            journal,
                            checked_ptr_add(ptr, payload_off)?,
                            pty,
                            pval,
                        ),
                        _ => Err(ComponentError::canon(
                            "result err payload presence mismatch",
                        )),
                    }
                }
            }
        }
        (ValType::Own(type_id), ComponentVal::Own(h)) => {
            if !h.owned || h.type_id != *type_id {
                return Err(ComponentError::resource(
                    "own<R> value resource type or ownership mismatch",
                ));
            }
            let transferred = resources
                .lock()
                .map_err(|_| ComponentError::resource("resource table lock poisoned"))?
                .transfer_own(*type_id, h.table_id)?;
            journal.record_own(*type_id, h.table_id, transferred.table_id);
            write_bytes(store, mem, ptr, &transferred.table_id.to_le_bytes())
        }
        (ValType::Borrow(type_id), ComponentVal::Borrow(h) | ComponentVal::Own(h)) => {
            if h.type_id != *type_id {
                return Err(ComponentError::resource(
                    "borrow<R> value resource type mismatch",
                ));
            }
            let core_val = lower_borrow_handle(resources, borrow_scope, *type_id, h.table_id)?;
            write_bytes(store, mem, ptr, &core_val.to_le_bytes())
        }
        (ValType::Future(elem), ComponentVal::Future(h)) => {
            let moved = lower_future_handle(opts, journal, elem.as_deref(), *h)?;
            write_bytes(store, mem, ptr, &moved.to_le_bytes())
        }
        (ValType::Stream(elem), ComponentVal::Stream(h)) => {
            let moved = lower_stream_handle(opts, journal, elem.as_deref(), *h)?;
            write_bytes(store, mem, ptr, &moved.to_le_bytes())
        }
        (ValType::ErrorContext, ComponentVal::ErrorContext(h)) => {
            let cloned = lower_error_context_handle(opts, journal, *h)?;
            write_bytes(store, mem, ptr, &cloned.to_le_bytes())
        }
        _ => Err(ComponentError::canon(format!(
            "value/type mismatch storing {ty:?} to linear memory"
        ))),
    }
}

fn require_async_state(
    opts: &CanonRuntimeOptions,
) -> ComponentResult<&Arc<Mutex<AsyncStateTable>>> {
    opts.async_state.as_ref().ok_or_else(|| {
        ComponentError::resource(
            "async state table is required for future, stream, and error-context handles",
        )
    })
}

fn lift_future_handle(
    opts: &CanonRuntimeOptions,
    journal: &mut TransferJournal,
    elem_ty: Option<&ValType>,
    raw_handle: u32,
) -> ComponentResult<u32> {
    let table = require_async_state(opts)?;
    let new_handle = table
        .lock()
        .map_err(|_| ComponentError::resource("async state lock poisoned"))?
        .transfer_future_readable(
            opts.async_instance_id,
            HOST_ASYNC_INSTANCE_ID,
            raw_handle,
            elem_ty,
        )?;
    journal.async_mut().record_future(
        opts.async_instance_id,
        HOST_ASYNC_INSTANCE_ID,
        raw_handle,
        new_handle,
    );
    Ok(new_handle)
}

fn lower_future_handle(
    opts: &CanonRuntimeOptions,
    journal: &mut TransferJournal,
    elem_ty: Option<&ValType>,
    raw_handle: u32,
) -> ComponentResult<u32> {
    let table = require_async_state(opts)?;
    let new_handle = table
        .lock()
        .map_err(|_| ComponentError::resource("async state lock poisoned"))?
        .transfer_future_readable(
            HOST_ASYNC_INSTANCE_ID,
            opts.async_instance_id,
            raw_handle,
            elem_ty,
        )?;
    journal.async_mut().record_future(
        HOST_ASYNC_INSTANCE_ID,
        opts.async_instance_id,
        raw_handle,
        new_handle,
    );
    Ok(new_handle)
}

fn lift_stream_handle(
    opts: &CanonRuntimeOptions,
    journal: &mut TransferJournal,
    elem_ty: Option<&ValType>,
    raw_handle: u32,
) -> ComponentResult<u32> {
    let table = require_async_state(opts)?;
    let new_handle = table
        .lock()
        .map_err(|_| ComponentError::resource("async state lock poisoned"))?
        .transfer_stream_readable(
            opts.async_instance_id,
            HOST_ASYNC_INSTANCE_ID,
            raw_handle,
            elem_ty,
        )?;
    journal.async_mut().record_stream(
        opts.async_instance_id,
        HOST_ASYNC_INSTANCE_ID,
        raw_handle,
        new_handle,
    );
    Ok(new_handle)
}

fn lower_stream_handle(
    opts: &CanonRuntimeOptions,
    journal: &mut TransferJournal,
    elem_ty: Option<&ValType>,
    raw_handle: u32,
) -> ComponentResult<u32> {
    let table = require_async_state(opts)?;
    let new_handle = table
        .lock()
        .map_err(|_| ComponentError::resource("async state lock poisoned"))?
        .transfer_stream_readable(
            HOST_ASYNC_INSTANCE_ID,
            opts.async_instance_id,
            raw_handle,
            elem_ty,
        )?;
    journal.async_mut().record_stream(
        HOST_ASYNC_INSTANCE_ID,
        opts.async_instance_id,
        raw_handle,
        new_handle,
    );
    Ok(new_handle)
}

fn lift_error_context_handle(
    opts: &CanonRuntimeOptions,
    journal: &mut TransferJournal,
    raw_handle: u32,
) -> ComponentResult<u32> {
    let table = require_async_state(opts)?;
    let new_handle = table
        .lock()
        .map_err(|_| ComponentError::resource("async state lock poisoned"))?
        .clone_error_context(opts.async_instance_id, HOST_ASYNC_INSTANCE_ID, raw_handle)?;
    journal
        .async_mut()
        .record_error_context(HOST_ASYNC_INSTANCE_ID, new_handle);
    Ok(new_handle)
}

fn lower_error_context_handle(
    opts: &CanonRuntimeOptions,
    journal: &mut TransferJournal,
    raw_handle: u32,
) -> ComponentResult<u32> {
    let table = require_async_state(opts)?;
    let new_handle = table
        .lock()
        .map_err(|_| ComponentError::resource("async state lock poisoned"))?
        .clone_error_context(HOST_ASYNC_INSTANCE_ID, opts.async_instance_id, raw_handle)?;
    journal
        .async_mut()
        .record_error_context(opts.async_instance_id, new_handle);
    Ok(new_handle)
}

// -----------------------------------------------------------------------------
// String & List Memory Helpers
// -----------------------------------------------------------------------------

pub(crate) fn load_string(
    store: &Store,
    opts: &CanonRuntimeOptions,
    ptr: u32,
    len: u32,
) -> ComponentResult<String> {
    let mem = require_memory(store, opts)?;
    match opts.encoding {
        StringEncoding::Utf8 => {
            let byte_len = len as usize;
            if byte_len > opts.limits.max_string_bytes {
                return Err(ComponentError::limit(format!(
                    "UTF-8 string length {byte_len} exceeds limit {}",
                    opts.limits.max_string_bytes
                )));
            }
            check_aligned_range(store, mem, ptr, 1, len)?;
            let raw = store
                .read_memory(mem, u64::from(ptr), byte_len)
                .map_err(|e| ComponentError::canon(format!("string memory read failed: {e}")))?;
            String::from_utf8(raw)
                .map_err(|_| ComponentError::canon("invalid UTF-8 string in guest linear memory"))
        }
        StringEncoding::Utf16 => load_utf16_string(store, mem, opts, ptr, len),
        StringEncoding::Latin1Utf16 => {
            if (len & LATIN1_UTF16_FLAG) != 0 {
                let code_units = len & !LATIN1_UTF16_FLAG;
                load_utf16_string(store, mem, opts, ptr, code_units)
            } else {
                let byte_len = len as usize;
                if byte_len > opts.limits.max_string_bytes {
                    return Err(ComponentError::limit(format!(
                        "Latin-1 string length {byte_len} exceeds limit {}",
                        opts.limits.max_string_bytes
                    )));
                }
                check_aligned_range(store, mem, ptr, 1, len)?;
                let raw = store
                    .read_memory(mem, u64::from(ptr), byte_len)
                    .map_err(|e| {
                        ComponentError::canon(format!("Latin-1 string memory read failed: {e}"))
                    })?;
                Ok(raw.into_iter().map(char::from).collect())
            }
        }
    }
}

fn load_utf16_string(
    store: &Store,
    mem: Memory,
    opts: &CanonRuntimeOptions,
    ptr: u32,
    code_units: u32,
) -> ComponentResult<String> {
    if !ptr.is_multiple_of(2) {
        return Err(ComponentError::canon(format!(
            "UTF-16 string pointer 0x{ptr:x} is not 2-byte aligned"
        )));
    }
    let byte_len_u32 = code_units
        .checked_mul(2)
        .ok_or_else(|| ComponentError::canon("UTF-16 string byte length overflow"))?;
    let byte_len = byte_len_u32 as usize;
    if byte_len > opts.limits.max_string_bytes {
        return Err(ComponentError::limit(format!(
            "UTF-16 string byte length {byte_len} exceeds limit {}",
            opts.limits.max_string_bytes
        )));
    }
    check_aligned_range(store, mem, ptr, 2, byte_len_u32)?;
    let raw = store
        .read_memory(mem, u64::from(ptr), byte_len)
        .map_err(|e| ComponentError::canon(format!("UTF-16 string memory read failed: {e}")))?;
    let mut units = Vec::with_capacity(code_units as usize);
    let (chunks, _) = raw.as_chunks::<2>();
    for chunk in chunks {
        units.push(u16::from_le_bytes(*chunk));
    }
    String::from_utf16(&units)
        .map_err(|_| ComponentError::canon("invalid UTF-16 string in guest linear memory"))
}

fn store_string(
    store: &mut Store,
    opts: &CanonRuntimeOptions,
    s: &str,
) -> ComponentResult<(u32, u32)> {
    let mem = require_memory(store, opts)?;
    match opts.encoding {
        StringEncoding::Utf8 => {
            let bytes = s.as_bytes();
            if bytes.len() > opts.limits.max_string_bytes {
                return Err(ComponentError::limit("string exceeds max_string_bytes"));
            }
            let len = u32::try_from(bytes.len())
                .map_err(|_| ComponentError::canon("string length exceeds u32"))?;
            if len == 0 {
                return Ok((0, 0));
            }
            let ptr = alloc_guest(store, opts, 1, len)?;
            write_bytes(store, mem, ptr, bytes)?;
            Ok((ptr, len))
        }
        StringEncoding::Utf16 => store_utf16_string(store, mem, opts, s, false),
        StringEncoding::Latin1Utf16 => {
            if s.chars().all(|c| (c as u32) <= 0xff) {
                let bytes: Vec<u8> = s.chars().map(|c| c as u8).collect();
                if bytes.len() > opts.limits.max_string_bytes {
                    return Err(ComponentError::limit("string exceeds max_string_bytes"));
                }
                let len = u32::try_from(bytes.len())
                    .map_err(|_| ComponentError::canon("Latin-1 string length exceeds u32"))?;
                if (len & LATIN1_UTF16_FLAG) != 0 {
                    return Err(ComponentError::canon(
                        "Latin-1 string length collides with tag",
                    ));
                }
                if len == 0 {
                    return Ok((0, 0));
                }
                let ptr = alloc_guest(store, opts, 1, len)?;
                write_bytes(store, mem, ptr, &bytes)?;
                Ok((ptr, len))
            } else {
                store_utf16_string(store, mem, opts, s, true)
            }
        }
    }
}

fn store_utf16_string(
    store: &mut Store,
    mem: Memory,
    opts: &CanonRuntimeOptions,
    s: &str,
    tag_high_bit: bool,
) -> ComponentResult<(u32, u32)> {
    let units: Vec<u16> = s.encode_utf16().collect();
    let unit_len = u32::try_from(units.len())
        .map_err(|_| ComponentError::canon("UTF-16 string length exceeds u32"))?;
    let byte_len = unit_len
        .checked_mul(2)
        .ok_or_else(|| ComponentError::canon("UTF-16 byte length overflow"))?;
    if (byte_len as usize) > opts.limits.max_string_bytes {
        return Err(ComponentError::limit(
            "UTF-16 string exceeds max_string_bytes",
        ));
    }
    if tag_high_bit && (unit_len & LATIN1_UTF16_FLAG) != 0 {
        return Err(ComponentError::canon(
            "UTF-16 string length collides with tag",
        ));
    }
    let tagged_len = if tag_high_bit {
        unit_len | LATIN1_UTF16_FLAG
    } else {
        unit_len
    };
    if unit_len == 0 {
        return Ok((0, tagged_len));
    }
    let ptr = alloc_guest(store, opts, 2, byte_len)?;
    let mut raw = Vec::with_capacity(byte_len as usize);
    for u in units {
        raw.extend_from_slice(&u.to_le_bytes());
    }
    write_bytes(store, mem, ptr, &raw)?;
    Ok((ptr, tagged_len))
}

#[allow(clippy::too_many_arguments)]
fn load_list_journaled(
    store: &Store,
    opts: &CanonRuntimeOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    journal: &mut TransferJournal,
    ptr: u32,
    len: u32,
    elem_ty: &ValType,
) -> ComponentResult<Vec<ComponentVal>> {
    let mem = require_memory(store, opts)?;
    let count = len as usize;
    if count > opts.limits.max_list_elements {
        return Err(ComponentError::limit(format!(
            "list length {count} exceeds limit {}",
            opts.limits.max_list_elements
        )));
    }
    let elem_align = alignment(elem_ty);
    let elem_size = byte_size(elem_ty)?;
    let total_bytes = len
        .checked_mul(elem_size)
        .ok_or_else(|| ComponentError::canon("list byte length overflow"))?;
    check_aligned_range(store, mem, ptr, elem_align, total_bytes)?;

    if *elem_ty == ValType::U8 {
        let raw = store
            .read_memory(mem, u64::from(ptr), count)
            .map_err(|e| ComponentError::canon(format!("list<u8> read failed: {e}")))?;
        return Ok(raw.into_iter().map(ComponentVal::U8).collect());
    }

    let mut out = Vec::with_capacity(count);
    for i in 0..len {
        let elem_ptr = checked_elem_ptr(ptr, i, elem_size)?;
        out.push(load_from_memory_journaled(
            store,
            opts,
            resources,
            borrow_scope,
            journal,
            elem_ptr,
            elem_ty,
        )?);
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn store_list_journaled(
    store: &mut Store,
    opts: &CanonRuntimeOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    borrow_scope: &mut CallBorrowScope,
    journal: &mut TransferJournal,
    elem_ty: &ValType,
    items: &[ComponentVal],
) -> ComponentResult<(u32, u32)> {
    let mem = require_memory(store, opts)?;
    if items.len() > opts.limits.max_list_elements {
        return Err(ComponentError::limit(format!(
            "list length {} exceeds limit {}",
            items.len(),
            opts.limits.max_list_elements
        )));
    }
    let len =
        u32::try_from(items.len()).map_err(|_| ComponentError::canon("list length exceeds u32"))?;
    if len == 0 {
        return Ok((0, 0));
    }
    let elem_align = alignment(elem_ty);
    let elem_size = byte_size(elem_ty)?;
    let total_bytes = len
        .checked_mul(elem_size)
        .ok_or_else(|| ComponentError::canon("list byte length overflow"))?;
    let ptr = alloc_guest(store, opts, elem_align, total_bytes)?;

    if *elem_ty == ValType::U8 {
        let mut raw = Vec::with_capacity(items.len());
        for item in items {
            let ComponentVal::U8(b) = item else {
                return Err(ComponentError::canon("expected u8 element in list<u8>"));
            };
            raw.push(*b);
        }
        write_bytes(store, mem, ptr, &raw)?;
        return Ok((ptr, len));
    }

    for (i, item) in items.iter().enumerate() {
        let idx = u32::try_from(i).map_err(|_| ComponentError::canon("list index exceeds u32"))?;
        let elem_ptr = checked_elem_ptr(ptr, idx, elem_size)?;
        store_to_memory_journaled(
            store,
            opts,
            resources,
            borrow_scope,
            journal,
            elem_ptr,
            elem_ty,
            item,
        )?;
    }
    Ok((ptr, len))
}

pub(crate) fn alloc_guest(
    store: &mut Store,
    opts: &CanonRuntimeOptions,
    align: u32,
    size: u32,
) -> ComponentResult<u32> {
    let mem = require_memory(store, opts)?;
    if size == 0 {
        return Ok(0);
    }
    let realloc = opts.realloc.ok_or_else(|| {
        ComponentError::canon("canonical realloc function is required to allocate guest memory")
    })?;
    let outcome = store.invoke(
        realloc,
        &[
            Value::I32(0),
            Value::I32(0),
            Value::I32(align as i32),
            Value::I32(size as i32),
        ],
    )?;
    let vals = match outcome {
        RunOutcome::Returned(v) => v,
        RunOutcome::Exception(exn) => {
            return Err(ComponentError::canon(format!(
                "cabi_realloc threw uncaught exception: {exn:?}"
            )));
        }
        RunOutcome::Suspended { tag, .. } => {
            return Err(ComponentError::canon(format!(
                "cabi_realloc suspended on unhandled tag {tag:?}"
            )));
        }
    };
    if vals.len() != 1 {
        return Err(ComponentError::canon(
            "cabi_realloc must return exactly one i32 pointer",
        ));
    }
    let ptr = expect_i32(vals[0])? as u32;
    check_aligned_range(store, mem, ptr, align, size)?;
    Ok(ptr)
}

// -----------------------------------------------------------------------------
// Low-level Memory, Discriminant, Flags, and Coercion Helpers
// -----------------------------------------------------------------------------

/// Ensures `mem` is a 32-bit linear memory (`IndexType::I32`), as required by Canonical ABI v1.
pub(crate) fn ensure_memory32(store: &Store, mem: Memory) -> ComponentResult<()> {
    match store.external_type(External::Memory(mem))? {
        ExternalType::Memory(ty) if ty.index_type == IndexType::I32 => Ok(()),
        ExternalType::Memory(ty) => Err(ComponentError::canon(format!(
            "canonical linear memory uses {:?} addressing (memory64); Canonical ABI requires 32-bit memory",
            ty.index_type
        ))),
        _ => Err(ComponentError::canon(
            "canonical memory handle does not refer to a linear memory",
        )),
    }
}

#[inline]
fn checked_ptr_add(ptr: u32, offset: u32) -> ComponentResult<u32> {
    ptr.checked_add(offset)
        .ok_or_else(|| ComponentError::canon("Canonical ABI pointer address overflow"))
}

#[inline]
pub(crate) fn checked_elem_ptr(base: u32, index: u32, elem_size: u32) -> ComponentResult<u32> {
    let byte_offset = u64::from(index)
        .checked_mul(u64::from(elem_size))
        .ok_or_else(|| ComponentError::canon("Canonical ABI element offset overflow"))?;
    let addr = u64::from(base)
        .checked_add(byte_offset)
        .ok_or_else(|| ComponentError::canon("Canonical ABI element address overflow"))?;
    u32::try_from(addr)
        .map_err(|_| ComponentError::canon("Canonical ABI element address exceeds 32-bit memory"))
}

#[inline]
fn checked_range_end(ptr: u32, len: u64) -> ComponentResult<u64> {
    let end = u64::from(ptr)
        .checked_add(len)
        .ok_or_else(|| ComponentError::canon("pointer + size overflow"))?;
    if end > (1u64 << 32) {
        return Err(ComponentError::canon(format!(
            "memory range [0x{ptr:x}, 0x{end:x}) exceeds 32-bit address space"
        )));
    }
    Ok(end)
}

fn require_memory(store: &Store, opts: &CanonRuntimeOptions) -> ComponentResult<Memory> {
    let mem = opts.memory.ok_or_else(|| {
        ComponentError::canon("canonical linear memory option is required for this operation")
    })?;
    ensure_memory32(store, mem)?;
    Ok(mem)
}

pub(crate) fn check_aligned_range(
    store: &Store,
    mem: Memory,
    ptr: u32,
    align: u32,
    size: u32,
) -> ComponentResult<()> {
    ensure_memory32(store, mem)?;
    let align = align.max(1);
    if !ptr.is_multiple_of(align) {
        return Err(ComponentError::canon(format!(
            "unaligned Canonical ABI pointer 0x{ptr:x} (required alignment {align})"
        )));
    }
    let end = checked_range_end(ptr, u64::from(size))?;
    if size == 0 {
        store.read_memory(mem, u64::from(ptr), 0).map_err(|e| {
            ComponentError::canon(format!("pointer 0x{ptr:x} out of memory bounds: {e}"))
        })?;
        return Ok(());
    }
    store.read_memory(mem, end - 1, 1).map_err(|e| {
        ComponentError::canon(format!(
            "memory range [0x{ptr:x}, 0x{end:x}) out of bounds: {e}"
        ))
    })?;
    Ok(())
}

fn read_u8(store: &Store, mem: Memory, ptr: u32) -> ComponentResult<u8> {
    checked_range_end(ptr, 1)?;
    let b = store
        .read_memory(mem, u64::from(ptr), 1)
        .map_err(|e| ComponentError::canon(format!("memory read u8 failed: {e}")))?;
    Ok(b[0])
}

fn read_u16(store: &Store, mem: Memory, ptr: u32) -> ComponentResult<u16> {
    checked_range_end(ptr, 2)?;
    let b = store
        .read_memory(mem, u64::from(ptr), 2)
        .map_err(|e| ComponentError::canon(format!("memory read u16 failed: {e}")))?;
    Ok(u16::from_le_bytes([b[0], b[1]]))
}

fn read_u32(store: &Store, mem: Memory, ptr: u32) -> ComponentResult<u32> {
    checked_range_end(ptr, 4)?;
    let b = store
        .read_memory(mem, u64::from(ptr), 4)
        .map_err(|e| ComponentError::canon(format!("memory read u32 failed: {e}")))?;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn read_u64(store: &Store, mem: Memory, ptr: u32) -> ComponentResult<u64> {
    checked_range_end(ptr, 8)?;
    let b = store
        .read_memory(mem, u64::from(ptr), 8)
        .map_err(|e| ComponentError::canon(format!("memory read u64 failed: {e}")))?;
    Ok(u64::from_le_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]))
}

pub(crate) fn write_bytes(
    store: &mut Store,
    mem: Memory,
    ptr: u32,
    data: &[u8],
) -> ComponentResult<()> {
    checked_range_end(ptr, data.len() as u64)?;
    store
        .write_memory(mem, u64::from(ptr), data)
        .map_err(|e| ComponentError::canon(format!("memory write failed: {e}")))
}

fn load_discriminant(
    store: &Store,
    mem: Memory,
    ptr: u32,
    num_cases: usize,
) -> ComponentResult<u32> {
    match discriminant_size(num_cases) {
        1 => Ok(u32::from(read_u8(store, mem, ptr)?)),
        2 => Ok(u32::from(read_u16(store, mem, ptr)?)),
        _ => read_u32(store, mem, ptr),
    }
}

fn store_discriminant(
    store: &mut Store,
    mem: Memory,
    ptr: u32,
    num_cases: usize,
    disc: u32,
) -> ComponentResult<()> {
    match discriminant_size(num_cases) {
        1 => write_bytes(store, mem, ptr, &[disc as u8]),
        2 => write_bytes(store, mem, ptr, &(disc as u16).to_le_bytes()),
        _ => write_bytes(store, mem, ptr, &disc.to_le_bytes()),
    }
}

fn load_flags_mem(
    store: &Store,
    mem: Memory,
    ptr: u32,
    num_flags: usize,
) -> ComponentResult<Vec<u32>> {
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
    let count = flags_u32_count(num_flags);
    let mut words = Vec::with_capacity(count);
    for i in 0..count {
        let idx =
            u32::try_from(i).map_err(|_| ComponentError::canon("flags word index overflow"))?;
        let word_ptr = checked_elem_ptr(ptr, idx, 4)?;
        let mut w = read_u32(store, mem, word_ptr)?;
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
    store: &mut Store,
    mem: Memory,
    ptr: u32,
    num_flags: usize,
    words: &[u32],
) -> ComponentResult<()> {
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
        return write_bytes(store, mem, ptr, &[b]);
    }
    if num_flags <= 16 {
        let mask = if num_flags == 16 {
            0xffff
        } else {
            (1u32 << num_flags) - 1
        };
        let v = (words.first().copied().unwrap_or(0) & mask) as u16;
        return write_bytes(store, mem, ptr, &v.to_le_bytes());
    }
    let count = flags_u32_count(num_flags);
    for i in 0..count {
        let idx =
            u32::try_from(i).map_err(|_| ComponentError::canon("flags word index overflow"))?;
        let word_ptr = checked_elem_ptr(ptr, idx, 4)?;
        let mut w = words.get(i).copied().unwrap_or(0);
        if i + 1 == count {
            let rem = num_flags % 32;
            if rem != 0 {
                w &= (1u32 << rem) - 1;
            }
        }
        write_bytes(store, mem, word_ptr, &w.to_le_bytes())?;
    }
    Ok(())
}

fn canonicalize_f32(bits: u32) -> f32 {
    let f = f32::from_bits(bits);
    if f.is_nan() {
        f32::from_bits(CANON_F32_NAN)
    } else {
        f
    }
}

fn canonicalize_f64(bits: u64) -> f64 {
    let f = f64::from_bits(bits);
    if f.is_nan() {
        f64::from_bits(CANON_F64_NAN)
    } else {
        f
    }
}

fn expect_i32(v: Value) -> ComponentResult<i32> {
    match v {
        Value::I32(n) => Ok(n),
        other => Err(ComponentError::canon(format!(
            "expected core i32 value, got {other:?}"
        ))),
    }
}

fn expect_i64(v: Value) -> ComponentResult<i64> {
    match v {
        Value::I64(n) => Ok(n),
        other => Err(ComponentError::canon(format!(
            "expected core i64 value, got {other:?}"
        ))),
    }
}

fn expect_f32(v: Value) -> ComponentResult<u32> {
    match v {
        Value::F32(bits) => Ok(bits),
        other => Err(ComponentError::canon(format!(
            "expected core f32 value, got {other:?}"
        ))),
    }
}

fn expect_f64(v: Value) -> ComponentResult<u64> {
    match v {
        Value::F64(bits) => Ok(bits),
        other => Err(ComponentError::canon(format!(
            "expected core f64 value, got {other:?}"
        ))),
    }
}

fn zero_core_value(ty: CoreValType) -> Value {
    match ty {
        CoreValType::I32 => Value::I32(0),
        CoreValType::I64 => Value::I64(0),
        CoreValType::F32 => Value::F32(0),
        CoreValType::F64 => Value::F64(0),
        _ => Value::I32(0),
    }
}

fn coerce_flat_from_joined(
    val: Value,
    src_ty: CoreValType,
    dst_ty: CoreValType,
) -> ComponentResult<Value> {
    if src_ty == dst_ty {
        return Ok(val);
    }
    match (src_ty, dst_ty) {
        (CoreValType::I32, CoreValType::F32) => Ok(Value::F32(expect_i32(val)? as u32)),
        (CoreValType::I64, CoreValType::I32) => Ok(Value::I32(expect_i64(val)? as i32)),
        (CoreValType::I64, CoreValType::F32) => Ok(Value::F32(expect_i64(val)? as u32)),
        (CoreValType::I64, CoreValType::F64) => Ok(Value::F64(expect_i64(val)? as u64)),
        _ => Err(ComponentError::canon(format!(
            "invalid variant flat coercion from {src_ty:?} to {dst_ty:?}"
        ))),
    }
}

fn coerce_flat_to_joined(
    val: Value,
    src_ty: CoreValType,
    dst_ty: CoreValType,
) -> ComponentResult<Value> {
    if src_ty == dst_ty {
        return Ok(val);
    }
    match (src_ty, dst_ty) {
        (CoreValType::F32, CoreValType::I32) => Ok(Value::I32(expect_f32(val)? as i32)),
        (CoreValType::I32, CoreValType::I64) => Ok(Value::I64(i64::from(expect_i32(val)? as u32))),
        (CoreValType::F32, CoreValType::I64) => Ok(Value::I64(i64::from(expect_f32(val)?))),
        (CoreValType::F64, CoreValType::I64) => Ok(Value::I64(expect_f64(val)? as i64)),
        _ => Err(ComponentError::canon(format!(
            "invalid variant flat coercion from {src_ty:?} to {dst_ty:?}"
        ))),
    }
}

/// Ensures [`VariantCase`] stays cleanly referenced by layout helpers.
pub fn variant_cases_payload_offset(cases: &[VariantCase]) -> ComponentResult<u32> {
    variant_payload_offset(cases.len(), cases.iter().map(|c| c.ty.as_ref()))
}

#[cfg(test)]
mod tests {
    use super::{checked_elem_ptr, checked_ptr_add, checked_range_end};
    use crate::types::ComponentErrorKind;

    #[test]
    fn checked_pointer_helpers_reject_32bit_wraparound() {
        assert_eq!(checked_ptr_add(u32::MAX - 4, 4).unwrap(), u32::MAX);
        assert_eq!(
            checked_ptr_add(u32::MAX - 3, 4).unwrap_err().kind,
            ComponentErrorKind::CanonicalAbi
        );

        assert_eq!(checked_elem_ptr(0xFFFF_FFF0, 3, 4).unwrap(), 0xFFFF_FFFC);
        assert_eq!(
            checked_elem_ptr(0xFFFF_FFF0, 4, 4).unwrap_err().kind,
            ComponentErrorKind::CanonicalAbi
        );
        assert_eq!(
            checked_elem_ptr(0x1000, u32::MAX, 4).unwrap_err().kind,
            ComponentErrorKind::CanonicalAbi
        );

        // Exact end of 4 GiB 32-bit address space is valid (`0x1_0000_0000`), one byte past is rejected.
        assert_eq!(checked_range_end(0xFFFF_FFF8, 8).unwrap(), 1u64 << 32);
        assert_eq!(
            checked_range_end(0xFFFF_FFF8, 9).unwrap_err().kind,
            ComponentErrorKind::CanonicalAbi
        );
        assert_eq!(
            checked_range_end(u32::MAX, 2).unwrap_err().kind,
            ComponentErrorKind::CanonicalAbi
        );
    }
}
