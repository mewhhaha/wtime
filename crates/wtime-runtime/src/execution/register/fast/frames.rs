use super::dispatch::dispatch_inner;
use super::memory::{
    exec_atomic_slow, mem_copy_slow, mem_fill_slow, mem_grow_slow, mem_load_slow, mem_store_slow,
    resolve_mem0, try_promote_inst_mem_dense, try_promote_inst_mems_dense_if_written,
};
use super::op::RegOp;
use super::scalar::{eval_f64_cmp, eval_i32_cmp, eval_i64_cmp, wasm_f64_max, wasm_f64_min};
use super::simd::{simd_mem_slow, write_v128};
use super::{
    ActiveFrame, BlockMeta, CallIndirectSite, CallRefSite, ExecCursors, FastFunction, FastOutcome,
    FastType, InnerExit, PAGE_BITS, SlowLoadKind, get_or_compile_ref,
};
use crate::execution::{Frame, Label};
use crate::{
    ErrorKind, IndexType, RefValue, Result, RunOutcome, Store, V128, ValType, Value, err, range,
    trap,
};
use std::sync::Arc;
use std::sync::atomic::Ordering;

#[inline(always)]
pub(super) fn value_to_bits(v: Value) -> Option<u64> {
    match v {
        Value::I32(n) => Some(n as u32 as u64),
        Value::I64(n) => Some(n as u64),
        Value::F32(n) => Some(n as u64),
        Value::F64(n) => Some(n),
        _ => None,
    }
}

#[inline(always)]
pub(super) fn slots_to_value(
    ty: FastType,
    slots: &[u64],
    off: usize,
    refs: &[RefValue],
    ref_off: usize,
) -> Value {
    match ty {
        FastType::I32 => Value::I32(slots[off] as u32 as i32),
        FastType::I64 => Value::I64(slots[off] as i64),
        FastType::F32 => Value::F32(slots[off] as u32),
        FastType::F64 => Value::F64(slots[off]),
        FastType::V128 => {
            let mut b = [0u8; 16];
            b[0..8].copy_from_slice(&slots[off].to_le_bytes());
            b[8..16].copy_from_slice(&slots[off + 1].to_le_bytes());
            Value::V128(V128(b))
        }
        FastType::Ref => Value::Ref(refs[ref_off]),
    }
}

#[inline(always)]
pub(super) fn valtype_to_value(ty: ValType, bits: u64) -> Option<Value> {
    Some(match ty {
        ValType::I32 => Value::I32(bits as u32 as i32),
        ValType::I64 => Value::I64(bits as i64),
        ValType::F32 => Value::F32(bits as u32),
        ValType::F64 => Value::F64(bits),
        _ => return None,
    })
}

/// Materializes all active fast-register frames into canonical `frames` + `stack` at `cur_meta`.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn materialize_all(
    store: &mut Store,
    frames: &mut Vec<Frame>,
    stack: &mut Vec<Value>,
    call_stack: &[ActiveFrame],
    cur_inst: usize,
    cur_body: usize,
    cur_handle: crate::Func,
    cur_reg_base: usize,
    cur_ref_base: usize,
    cur_meta_idx: u32,
    reg_bank: &[u64],
    ref_bank: &[RefValue],
) -> Result<()> {
    let entry_frame = frames
        .last_mut()
        .ok_or_else(|| trap("missing entry frame"))?;
    let entry_base = entry_frame.base;
    stack.truncate(entry_base);

    let fill_labels = |store: &mut Store,
                       target_labels: &mut Vec<Label>,
                       func: &FastFunction,
                       meta: &BlockMeta,
                       base: usize|
     -> Result<()> {
        let old = target_labels.len();
        target_labels.clear();
        store.release_labels(old);
        let l_start = meta.labels_start as usize;
        let l_end = l_start + meta.labels_len as usize;
        for sl in &func.static_labels[l_start..l_end] {
            store.push_label(
                target_labels,
                Label {
                    try_table_pc: (sl.try_table_pc != u32::MAX).then_some(sl.try_table_pc as usize),
                    start: sl.start as usize,
                    end: sl.end as usize,
                    height: base + sl.height as usize,
                    params: sl.params as usize,
                    results: sl.results as usize,
                    loop_: sl.loop_,
                },
            )?;
        }
        Ok(())
    };

    let push_operands = |stack: &mut Vec<Value>,
                         func: &FastFunction,
                         meta: &BlockMeta,
                         slots: &[u64],
                         refs: &[RefValue]| {
        let s_start = meta.stack_start as usize;
        let s_end = s_start + meta.stack_len as usize;
        let mut off = func.local_reg_slots as usize;
        let mut roff = func.local_ref_slots as usize;
        for &ty in &func.stack_types[s_start..s_end] {
            stack.push(slots_to_value(ty, slots, off, refs, roff));
            off += ty.slots() as usize;
            roff += ty.ref_slots() as usize;
        }
    };

    let push_locals =
        |dst: &mut Vec<Value>, func: &FastFunction, slots: &[u64], refs: &[RefValue]| {
            let mut off = 0usize;
            let mut roff = 0usize;
            for &ty in &func.local_types {
                dst.push(slots_to_value(ty, slots, off, refs, roff));
                off += ty.slots() as usize;
                roff += ty.ref_slots() as usize;
            }
        };

    let cur_func = Arc::clone(
        store.instances[cur_inst].module.data.register_fast[cur_body]
            .get()
            .and_then(|o| o.as_ref())
            .ok_or_else(|| trap("missing compiled register function"))?,
    );

    if call_stack.is_empty() {
        let meta = &cur_func.blocks[cur_meta_idx as usize];
        let slots = &reg_bank[cur_reg_base..cur_reg_base + cur_func.slots as usize];
        let refs = &ref_bank[cur_ref_base..cur_ref_base + cur_func.ref_slots as usize];
        entry_frame.function = store.funcs[cur_handle.0.index].clone();
        entry_frame.locals.clear();
        if entry_frame
            .locals
            .try_reserve(cur_func.local_types.len())
            .is_err()
        {
            return Err(err(ErrorKind::ResourceLimit, "frame allocation failed"));
        }
        push_locals(&mut entry_frame.locals, &cur_func, slots, refs);
        entry_frame.pc = meta.source_pc as usize;
        entry_frame.register = None;
        fill_labels(store, &mut entry_frame.labels, &cur_func, meta, entry_base)?;
        push_operands(stack, &cur_func, meta, slots, refs);
        return Ok(());
    }

    // 1. Update the entry frame (call_stack[0]).
    {
        let f0 = &call_stack[0];
        let f0_func = Arc::clone(
            store.instances[f0.inst_id].module.data.register_fast[f0.body]
                .get()
                .and_then(|o| o.as_ref())
                .ok_or_else(|| trap("missing compiled register function"))?,
        );
        let meta = &f0_func.blocks[f0.meta_after_call as usize];
        let slots = &reg_bank[f0.reg_base..f0.reg_base + f0_func.slots as usize];
        let refs = &ref_bank[f0.ref_base..f0.ref_base + f0_func.ref_slots as usize];
        entry_frame.function = store.funcs[f0.func_handle.0.index].clone();
        entry_frame.locals.clear();
        if entry_frame
            .locals
            .try_reserve(f0_func.local_types.len())
            .is_err()
        {
            return Err(err(ErrorKind::ResourceLimit, "frame allocation failed"));
        }
        push_locals(&mut entry_frame.locals, &f0_func, slots, refs);
        entry_frame.pc = meta.source_pc as usize;
        entry_frame.register = None;
        fill_labels(store, &mut entry_frame.labels, &f0_func, meta, entry_base)?;
        push_operands(stack, &f0_func, meta, slots, refs);
    }

    // 2. Push intermediate nested frames (call_stack[1..]).
    for af in &call_stack[1..] {
        let af_func = Arc::clone(
            store.instances[af.inst_id].module.data.register_fast[af.body]
                .get()
                .and_then(|o| o.as_ref())
                .ok_or_else(|| trap("missing compiled register function"))?,
        );
        let meta = &af_func.blocks[af.meta_after_call as usize];
        let slots = &reg_bank[af.reg_base..af.reg_base + af_func.slots as usize];
        let refs = &ref_bank[af.ref_base..af.ref_base + af_func.ref_slots as usize];
        let base = stack.len();
        let mut locals = Vec::with_capacity(af_func.num_locals as usize);
        push_locals(&mut locals, &af_func, slots, refs);
        let mut labels = Vec::new();
        fill_labels(store, &mut labels, &af_func, meta, base)?;
        push_operands(stack, &af_func, meta, slots, refs);
        let fun = store.funcs[af.func_handle.0.index].clone();
        frames.push(Frame {
            register: None,
            #[cfg(feature = "compact-executor")]
            compact: false,
            function: fun,
            pc: meta.source_pc as usize,
            locals,
            base,
            labels,
        });
    }

    // 3. Push the innermost (currently executing) frame at `cur_meta_idx`.
    {
        let meta = &cur_func.blocks[cur_meta_idx as usize];
        let slots = &reg_bank[cur_reg_base..cur_reg_base + cur_func.slots as usize];
        let refs = &ref_bank[cur_ref_base..cur_ref_base + cur_func.ref_slots as usize];
        let base = stack.len();
        let mut locals = Vec::with_capacity(cur_func.num_locals as usize);
        push_locals(&mut locals, &cur_func, slots, refs);
        let mut labels = Vec::new();
        fill_labels(store, &mut labels, &cur_func, meta, base)?;
        push_operands(stack, &cur_func, meta, slots, refs);
        let fun = store.funcs[cur_handle.0.index].clone();
        frames.push(Frame {
            register: None,
            #[cfg(feature = "compact-executor")]
            compact: false,
            function: fun,
            pc: meta.source_pc as usize,
            locals,
            base,
            labels,
        });
    }

    Ok(())
}

/// Zero-frame fast path for invoking straight-line, trap-free scalar leaf functions
/// directly from `Store::invoke` when fuel is disabled and limits permit execution.
/// Returns `None` on any argument mismatch, tight resource limit, or non-leaf body so
/// the canonical path handles errors and general execution identically.
#[inline]
pub(crate) fn try_invoke_leaf(
    store: &Store,
    func_idx: usize,
    args: &[Value],
) -> Option<crate::RunOutcome> {
    let fdata = &store.funcs[func_idx];
    let func = get_or_compile_ref(&store.instances[fdata.instance].module, fdata.body)?;
    if !func.pure_leaf || args.len() != func.num_params as usize {
        return None;
    }
    let lim = &store.engine.config.limits;
    if lim.max_call_depth == 0
        || func.stack_peak > lim.max_stack_height
        || store
            .active_local_slots
            .checked_add(func.num_locals as usize)
            .is_none_or(|n| n > store.engine.max_local_slots_limit)
        || store
            .active_labels
            .checked_add(func.max_nesting)
            .is_none_or(|n| n > store.engine.max_labels_limit)
    {
        return None;
    }
    let mut regs = [0u64; 16];
    for (i, (&arg, &ty)) in args.iter().zip(func.local_types.iter()).enumerate() {
        regs[i] = match (ty, arg) {
            (FastType::I32, Value::I32(n)) => n as u32 as u64,
            (FastType::I64, Value::I64(n)) => n as u64,
            (FastType::F32, Value::F32(n)) => n as u64,
            (FastType::F64, Value::F64(n)) => n,
            _ => return None,
        };
    }
    let consts = &func.consts;
    for &op in &func.ops {
        match op {
            RegOp::Const32 { dst, val } => regs[dst as usize] = val as u64,
            RegOp::Const64 { dst, idx } => regs[dst as usize] = consts[idx as usize],
            RegOp::Mov { dst, src } => regs[dst as usize] = regs[src as usize],
            RegOp::I32Add { dst, a, b } => {
                regs[dst as usize] =
                    (regs[a as usize] as u32).wrapping_add(regs[b as usize] as u32) as u64;
            }
            RegOp::I32Sub { dst, a, b } => {
                regs[dst as usize] =
                    (regs[a as usize] as u32).wrapping_sub(regs[b as usize] as u32) as u64;
            }
            RegOp::I32Mul { dst, a, b } => {
                regs[dst as usize] =
                    (regs[a as usize] as u32).wrapping_mul(regs[b as usize] as u32) as u64;
            }
            RegOp::I32And { dst, a, b } => {
                regs[dst as usize] = ((regs[a as usize] as u32) & (regs[b as usize] as u32)) as u64;
            }
            RegOp::I32Or { dst, a, b } => {
                regs[dst as usize] = ((regs[a as usize] as u32) | (regs[b as usize] as u32)) as u64;
            }
            RegOp::I32Xor { dst, a, b } => {
                regs[dst as usize] = ((regs[a as usize] as u32) ^ (regs[b as usize] as u32)) as u64;
            }
            RegOp::I32Shl { dst, a, b } => {
                regs[dst as usize] =
                    (regs[a as usize] as u32).wrapping_shl(regs[b as usize] as u32) as u64;
            }
            RegOp::I32ShrS { dst, a, b } => {
                regs[dst as usize] =
                    ((regs[a as usize] as i32).wrapping_shr(regs[b as usize] as u32)) as u32 as u64;
            }
            RegOp::I32ShrU { dst, a, b } => {
                regs[dst as usize] =
                    (regs[a as usize] as u32).wrapping_shr(regs[b as usize] as u32) as u64;
            }
            RegOp::I32Rotl { dst, a, b } => {
                regs[dst as usize] =
                    (regs[a as usize] as u32).rotate_left(regs[b as usize] as u32) as u64;
            }
            RegOp::I32Rotr { dst, a, b } => {
                regs[dst as usize] =
                    (regs[a as usize] as u32).rotate_right(regs[b as usize] as u32) as u64;
            }
            RegOp::I32AddImm { dst, src, imm } => {
                regs[dst as usize] = (regs[src as usize] as u32).wrapping_add(imm as u32) as u64;
            }
            RegOp::I32SubImm { dst, src, imm } => {
                regs[dst as usize] = (regs[src as usize] as u32).wrapping_sub(imm as u32) as u64;
            }
            RegOp::I32MulImm { dst, src, imm } => {
                regs[dst as usize] = (regs[src as usize] as u32).wrapping_mul(imm as u32) as u64;
            }
            RegOp::I32AndImm { dst, src, imm } => {
                regs[dst as usize] = ((regs[src as usize] as u32) & imm) as u64;
            }
            RegOp::I32OrImm { dst, src, imm } => {
                regs[dst as usize] = ((regs[src as usize] as u32) | imm) as u64;
            }
            RegOp::I32XorImm { dst, src, imm } => {
                regs[dst as usize] = ((regs[src as usize] as u32) ^ imm) as u64;
            }
            RegOp::I32ShlImm { dst, src, shift } => {
                regs[dst as usize] = (regs[src as usize] as u32).wrapping_shl(shift) as u64;
            }
            RegOp::I32ShrSImm { dst, src, shift } => {
                regs[dst as usize] =
                    ((regs[src as usize] as i32).wrapping_shr(shift)) as u32 as u64;
            }
            RegOp::I32ShrUImm { dst, src, shift } => {
                regs[dst as usize] = (regs[src as usize] as u32).wrapping_shr(shift) as u64;
            }
            RegOp::I32RotlImm { dst, src, shift } => {
                regs[dst as usize] = (regs[src as usize] as u32).rotate_left(shift) as u64;
            }
            RegOp::I32RotrImm { dst, src, shift } => {
                regs[dst as usize] = (regs[src as usize] as u32).rotate_right(shift) as u64;
            }
            RegOp::I32Eqz { dst, src } => {
                regs[dst as usize] = u64::from((regs[src as usize] as u32) == 0);
            }
            RegOp::I32Cmp { cmp, dst, a, b } => {
                regs[dst as usize] = u64::from(eval_i32_cmp(
                    cmp,
                    regs[a as usize] as u32,
                    regs[b as usize] as u32,
                ));
            }
            RegOp::I32CmpImm { cmp, dst, a, imm } => {
                regs[dst as usize] =
                    u64::from(eval_i32_cmp(cmp, regs[a as usize] as u32, imm as u32));
            }
            RegOp::I64Add { dst, a, b } => {
                regs[dst as usize] = regs[a as usize].wrapping_add(regs[b as usize]);
            }
            RegOp::I64Sub { dst, a, b } => {
                regs[dst as usize] = regs[a as usize].wrapping_sub(regs[b as usize]);
            }
            RegOp::I64Mul { dst, a, b } => {
                regs[dst as usize] = regs[a as usize].wrapping_mul(regs[b as usize]);
            }
            RegOp::I64And { dst, a, b } => regs[dst as usize] = regs[a as usize] & regs[b as usize],
            RegOp::I64Or { dst, a, b } => regs[dst as usize] = regs[a as usize] | regs[b as usize],
            RegOp::I64Xor { dst, a, b } => regs[dst as usize] = regs[a as usize] ^ regs[b as usize],
            RegOp::I64Shl { dst, a, b } => {
                regs[dst as usize] = regs[a as usize].wrapping_shl(regs[b as usize] as u32);
            }
            RegOp::I64ShrS { dst, a, b } => {
                regs[dst as usize] =
                    ((regs[a as usize] as i64).wrapping_shr(regs[b as usize] as u32)) as u64;
            }
            RegOp::I64ShrU { dst, a, b } => {
                regs[dst as usize] = regs[a as usize].wrapping_shr(regs[b as usize] as u32);
            }
            RegOp::I64AddImm { dst, src, imm } => {
                regs[dst as usize] = regs[src as usize].wrapping_add(imm as i64 as u64);
            }
            RegOp::I64Cmp { cmp, dst, a, b } => {
                regs[dst as usize] =
                    u64::from(eval_i64_cmp(cmp, regs[a as usize], regs[b as usize]));
            }
            RegOp::I32WrapI64 { dst, src } => regs[dst as usize] = regs[src as usize] as u32 as u64,
            RegOp::I64ExtendI32S { dst, src } => {
                regs[dst as usize] = regs[src as usize] as u32 as i32 as i64 as u64;
            }
            RegOp::F32Add { dst, a, b } => {
                regs[dst as usize] = (f32::from_bits(regs[a as usize] as u32)
                    + f32::from_bits(regs[b as usize] as u32))
                .to_bits() as u64;
            }
            RegOp::F32Sub { dst, a, b } => {
                regs[dst as usize] = (f32::from_bits(regs[a as usize] as u32)
                    - f32::from_bits(regs[b as usize] as u32))
                .to_bits() as u64;
            }
            RegOp::F32Mul { dst, a, b } => {
                regs[dst as usize] = (f32::from_bits(regs[a as usize] as u32)
                    * f32::from_bits(regs[b as usize] as u32))
                .to_bits() as u64;
            }
            RegOp::F32Div { dst, a, b } => {
                regs[dst as usize] = (f32::from_bits(regs[a as usize] as u32)
                    / f32::from_bits(regs[b as usize] as u32))
                .to_bits() as u64;
            }
            RegOp::F64Add { dst, a, b } => {
                regs[dst as usize] =
                    (f64::from_bits(regs[a as usize]) + f64::from_bits(regs[b as usize])).to_bits();
            }
            RegOp::F64Sub { dst, a, b } => {
                regs[dst as usize] =
                    (f64::from_bits(regs[a as usize]) - f64::from_bits(regs[b as usize])).to_bits();
            }
            RegOp::F64Mul { dst, a, b } => {
                regs[dst as usize] =
                    (f64::from_bits(regs[a as usize]) * f64::from_bits(regs[b as usize])).to_bits();
            }
            RegOp::F64Div { dst, a, b } => {
                regs[dst as usize] =
                    (f64::from_bits(regs[a as usize]) / f64::from_bits(regs[b as usize])).to_bits();
            }
            RegOp::F64Min { dst, a, b } => {
                regs[dst as usize] = wasm_f64_min(
                    f64::from_bits(regs[a as usize]),
                    f64::from_bits(regs[b as usize]),
                );
            }
            RegOp::F64Max { dst, a, b } => {
                regs[dst as usize] = wasm_f64_max(
                    f64::from_bits(regs[a as usize]),
                    f64::from_bits(regs[b as usize]),
                );
            }
            RegOp::F64Cmp { cmp, dst, a, b } => {
                regs[dst as usize] = u64::from(eval_f64_cmp(
                    cmp,
                    f64::from_bits(regs[a as usize]),
                    f64::from_bits(regs[b as usize]),
                ));
            }
            RegOp::F64AddConst { dst, src, cidx } => {
                regs[dst as usize] = (f64::from_bits(regs[src as usize])
                    + f64::from_bits(consts[cidx as usize]))
                .to_bits();
            }
            RegOp::F64SubConst { dst, src, cidx } => {
                regs[dst as usize] = (f64::from_bits(regs[src as usize])
                    - f64::from_bits(consts[cidx as usize]))
                .to_bits();
            }
            RegOp::F64MulConst { dst, src, cidx } => {
                regs[dst as usize] = (f64::from_bits(regs[src as usize])
                    * f64::from_bits(consts[cidx as usize]))
                .to_bits();
            }
            RegOp::F64MinConst { dst, src, cidx } => {
                regs[dst as usize] = wasm_f64_min(
                    f64::from_bits(regs[src as usize]),
                    f64::from_bits(consts[cidx as usize]),
                );
            }
            RegOp::F64MaxConst { dst, src, cidx } => {
                regs[dst as usize] = wasm_f64_max(
                    f64::from_bits(regs[src as usize]),
                    f64::from_bits(consts[cidx as usize]),
                );
            }
            RegOp::F32MulAdd { dst, acc, a, b } => {
                let prod = f32::from_bits(regs[a as usize] as u32)
                    * f32::from_bits(regs[b as usize] as u32);
                regs[dst as usize] =
                    (f32::from_bits(regs[acc as usize] as u32) + prod).to_bits() as u64;
            }
            RegOp::F64MulAdd { dst, acc, a, b } => {
                let prod = f64::from_bits(regs[a as usize]) * f64::from_bits(regs[b as usize]);
                regs[dst as usize] = (f64::from_bits(regs[acc as usize]) + prod).to_bits();
            }
            RegOp::Select { dst, a, b, cond } => {
                regs[dst as usize] = if regs[cond as usize] as u32 != 0 {
                    regs[a as usize]
                } else {
                    regs[b as usize]
                };
            }
            RegOp::Return { base, .. } => {
                let mut out = Vec::with_capacity(func.result_types.len());
                for (i, &ty) in func.result_types.iter().enumerate() {
                    out.push(slots_to_value(ty, &regs, base as usize + i, &[], 0));
                }
                return Some(crate::RunOutcome::Returned(out));
            }
            _ => return None,
        }
    }
    None
}

/// Executes the frame at the top of `frames` on the lazy untyped-`u64` + parallel `RefValue` register tier.
///
/// Precondition: the caller has already charged 1 source fuel for `frames.last().pc` (`== 0`),
/// checked cancellation, and verified entry limits for the frame.
pub(crate) fn run(
    store: &mut Store,
    frames: &mut Vec<Frame>,
    stack: &mut Vec<Value>,
    fuel: &mut Option<u64>,
) -> Result<FastOutcome> {
    let entry_frame = frames.last().ok_or_else(|| trap("missing frame"))?;
    if entry_frame.pc != 0 || !entry_frame.labels.is_empty() {
        return Ok(FastOutcome::Declined);
    }
    let entry_inst = entry_frame.function.instance;
    let entry_body = entry_frame.function.body;
    let entry_base = entry_frame.base;
    let entry_handle = {
        let inst = &store.instances[entry_inst];
        inst.funcs[inst.module.data.imported_funcs + entry_body]
    };

    // Honor opt-in entry threshold if configured: let cold entries run on Decoded
    // until the threshold is reached.
    if let Some(threshold) = store.engine.register_entry_threshold {
        let count = store.instances[entry_inst].module.data.heat[entry_body]
            .fetch_add(1, Ordering::Relaxed)
            + 1;
        if count < threshold {
            return Ok(FastOutcome::Declined);
        }
    }

    // Avoid compiling an uncached multi-instruction body when zero fuel remains
    // (op 0 was already charged by `execution.rs`, so a multi-op body will bail
    // immediately to `Decoded`).
    if *fuel == Some(0) {
        let entry_mod = &store.instances[entry_inst].module;
        let already_compiled = entry_mod
            .data
            .register_fast
            .get(entry_body)
            .and_then(|s| s.get())
            .is_some();
        if !already_compiled
            && entry_mod
                .data
                .inner
                .decoded()
                .code
                .get(entry_body)
                .is_none_or(|c| c.instructions.len() > 1)
        {
            return Ok(FastOutcome::Declined);
        }
    }

    let (
        entry_slots,
        entry_ref_slots,
        entry_stack_peak,
        entry_max_nesting,
        entry_fuel_blocks,
        first_op,
    ) = {
        let Some(entry_func) = get_or_compile_ref(&store.instances[entry_inst].module, entry_body)
        else {
            return Ok(FastOutcome::Declined);
        };
        (
            entry_func.slots as usize,
            entry_func.ref_slots as usize,
            entry_func.stack_peak,
            entry_func.max_nesting,
            entry_func.fuel_blocks,
            entry_func.ops.first().copied(),
        )
    };
    if fuel.is_some() && !entry_fuel_blocks {
        return Ok(FastOutcome::Declined);
    }

    let max_stack_height = store.engine.config.limits.max_stack_height;
    let max_call_depth = store.engine.config.limits.max_call_depth;
    if entry_base
        .checked_add(entry_stack_peak)
        .is_none_or(|h| h > max_stack_height)
    {
        return Ok(FastOutcome::Declined);
    }
    if store.check_label_budget(entry_max_nesting).is_err() {
        return Ok(FastOutcome::Declined);
    }

    // Check first block fuel (recall op 0 was ALREADY charged by `execution.rs`).
    let (start_ip, first_block_fuel) = match first_op {
        Some(RegOp::Block { fuel: bf, .. } | RegOp::CheckBlock { fuel: bf, .. }) => {
            let extra = bf.saturating_sub(1) as u64;
            if let Some(rem) = *fuel
                && rem < extra
            {
                return Ok(FastOutcome::Declined);
            }
            (1usize, bf)
        }
        None | Some(RegOp::Bail { .. }) => {
            // Empty or unsupported opcode at pc=0.
            return Ok(FastOutcome::Declined);
        }
        Some(_) => {
            // Pure bounded leaf compiled without fuel/entry CheckBlock.
            if fuel.is_some() {
                return Ok(FastOutcome::Declined);
            }
            (0usize, 0u16)
        }
    };

    // Take pooled register banks and call stack from `Store` (safe under re-entry:
    // nested invocations receive empty Vecs and restore their own buffers on return).
    let mut reg_bank = std::mem::take(&mut store.fast_reg_bank);
    let mut ref_bank = std::mem::take(&mut store.fast_ref_bank);
    let mut call_stack = std::mem::take(&mut store.fast_call_stack);
    reg_bank.clear();
    ref_bank.clear();
    call_stack.clear();

    let restore_pools = |store: &mut Store,
                         mut reg_bank: Vec<u64>,
                         mut ref_bank: Vec<RefValue>,
                         mut call_stack: Vec<ActiveFrame>| {
        reg_bank.clear();
        if reg_bank.capacity() > 8192 {
            reg_bank.shrink_to(1024);
        }
        // Always clear `ref_bank` so no stale GC/extern handles linger in the pool!
        ref_bank.clear();
        if ref_bank.capacity() > 2048 {
            ref_bank.shrink_to(256);
        }
        call_stack.clear();
        if call_stack.capacity() > 256 {
            call_stack.shrink_to(64);
        }
        if store.fast_reg_bank.capacity() < reg_bank.capacity() {
            store.fast_reg_bank = reg_bank;
        }
        if store.fast_ref_bank.capacity() < ref_bank.capacity() {
            store.fast_ref_bank = ref_bank;
        }
        if store.fast_call_stack.capacity() < call_stack.capacity() {
            store.fast_call_stack = call_stack;
        }
    };

    if entry_slots > reg_bank.capacity() && reg_bank.try_reserve(entry_slots).is_err() {
        restore_pools(store, reg_bank, ref_bank, call_stack);
        return Err(err(ErrorKind::ResourceLimit, "frame allocation failed"));
    }
    if entry_ref_slots > ref_bank.capacity() && ref_bank.try_reserve(entry_ref_slots).is_err() {
        restore_pools(store, reg_bank, ref_bank, call_stack);
        return Err(err(ErrorKind::ResourceLimit, "frame allocation failed"));
    }
    for &v in &entry_frame.locals {
        match v {
            Value::Ref(r) => ref_bank.push(r),
            Value::V128(vec) => {
                reg_bank.push(u64::from_le_bytes(vec.0[0..8].try_into().unwrap()));
                reg_bank.push(u64::from_le_bytes(vec.0[8..16].try_into().unwrap()));
            }
            other => {
                if let Some(bits) = value_to_bits(other) {
                    reg_bank.push(bits);
                } else {
                    restore_pools(store, reg_bank, ref_bank, call_stack);
                    return Ok(FastOutcome::Declined);
                }
            }
        }
    }
    reg_bank.resize(entry_slots, 0);
    if entry_ref_slots > ref_bank.len() {
        ref_bank.resize(entry_ref_slots, RefValue::Null(crate::HeapType::None));
    }

    let mut local_fuel = *fuel;
    // Charge the remaining ops of block 0 once up front so the hot loop has zero
    // `first_entry_block` checks on every basic block!
    if let Some(rem) = &mut local_fuel {
        *rem -= first_block_fuel.saturating_sub(1) as u64;
    }
    let initial_active_local_slots = store.active_local_slots;
    let res = if local_fuel.is_some() {
        run_loop::<true>(
            store,
            frames,
            stack,
            &mut local_fuel,
            entry_inst,
            entry_body,
            entry_handle,
            entry_base,
            start_ip,
            first_block_fuel,
            &mut reg_bank,
            &mut ref_bank,
            &mut call_stack,
            max_stack_height,
            max_call_depth,
        )
    } else {
        run_loop::<false>(
            store,
            frames,
            stack,
            &mut local_fuel,
            entry_inst,
            entry_body,
            entry_handle,
            entry_base,
            start_ip,
            first_block_fuel,
            &mut reg_bank,
            &mut ref_bank,
            &mut call_stack,
            max_stack_height,
            max_call_depth,
        )
    };
    restore_pools(store, reg_bank, ref_bank, call_stack);
    if res.is_err() {
        store.active_local_slots = initial_active_local_slots;
    }
    *fuel = local_fuel;
    res
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_indirect_callee(
    site: CallIndirectSite,
    regs: &[u64],
    inst_tabs: &[crate::Table],
    tabs: &crate::arena::Arena<crate::Tab>,
    funcs: &crate::arena::Arena<crate::Function>,
    inst_canonical: &[crate::CanonicalTypeId],
    canonical_lock: &std::sync::Mutex<crate::canonical::CanonicalTypes>,
    max_type_work: usize,
    store_id: u64,
) -> Result<crate::Func> {
    let raw_ix = regs[site.index_reg as usize];
    let ix = if site.table_is_64 {
        raw_ix
    } else {
        raw_ix as u32 as u64
    };
    let tab_h = inst_tabs[site.table_idx as usize];
    let tab = &tabs[tab_h.0.index];
    let Some(&val) = usize::try_from(ix).ok().and_then(|i| tab.values.get(i)) else {
        return Err(trap("table out of bounds"));
    };
    let Value::Ref(RefValue::Func(callee_handle)) = val else {
        return Err(trap("null indirect call"));
    };
    let Some(callee_fn) = funcs
        .get_live(callee_handle.0.index, callee_handle.0.generation)
        .filter(|_| callee_handle.0.store == store_id)
    else {
        return Err(err(ErrorKind::Host, "foreign or stale handle"));
    };
    let expected_canonical = inst_canonical[site.type_idx as usize];
    let compatible = if callee_fn.canonical == expected_canonical {
        true
    } else {
        let guard = canonical_lock
            .lock()
            .map_err(|_| err(ErrorKind::Host, "canonical registry poisoned"))?;
        guard.is_subtype(
            callee_fn.canonical,
            expected_canonical,
            false,
            max_type_work,
        )?
    };
    if !compatible {
        return Err(trap("indirect call type mismatch"));
    }
    Ok(callee_handle)
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_ref_callee(
    site: CallRefSite,
    refs: &[RefValue],
    funcs: &crate::arena::Arena<crate::Function>,
    inst_canonical: &[crate::CanonicalTypeId],
    canonical_lock: &std::sync::Mutex<crate::canonical::CanonicalTypes>,
    max_type_work: usize,
    store_id: u64,
) -> Result<crate::Func> {
    let RefValue::Func(callee_handle) = refs[site.callee_ref_reg as usize] else {
        return Err(trap("null call_ref"));
    };
    let Some(callee_fn) = funcs
        .get_live(callee_handle.0.index, callee_handle.0.generation)
        .filter(|_| callee_handle.0.store == store_id)
    else {
        return Err(err(ErrorKind::Host, "foreign or stale handle"));
    };
    let expected_canonical = inst_canonical[site.type_idx as usize];
    let compatible = if callee_fn.canonical == expected_canonical {
        true
    } else {
        let guard = canonical_lock
            .lock()
            .map_err(|_| err(ErrorKind::Host, "canonical registry poisoned"))?;
        guard.is_subtype(
            callee_fn.canonical,
            expected_canonical,
            false,
            max_type_work,
        )?
    };
    if !compatible {
        return Err(trap("call_ref type mismatch"));
    }
    Ok(callee_handle)
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn collect_fast_host_roots(
    store: &Store,
    frames: &[Frame],
    stack: &[Value],
    call_stack: &[ActiveFrame],
    cur_frame: Option<(usize, usize, usize, u32)>,
    ref_bank: &[RefValue],
    args: &[Value],
) -> Vec<Value> {
    let entry_base = frames.last().map_or(0, |f| f.base);
    let has_outer_frames = frames.len() > 1;
    let has_arg_refs = args.iter().any(|v| matches!(v, Value::Ref(_)));
    if ref_bank.is_empty() && !has_outer_frames && entry_base == 0 && !has_arg_refs {
        return Vec::new();
    }
    let is_ref = |value: &&Value| matches!(value, Value::Ref(_));
    let mut roots: Vec<Value> = stack[..entry_base].iter().filter(is_ref).copied().collect();
    roots.extend(args.iter().filter(is_ref).copied());
    if has_outer_frames {
        roots.extend(
            frames[..frames.len() - 1]
                .iter()
                .flat_map(|f| f.locals.iter().filter(is_ref).copied()),
        );
    }
    let mut push_fast_frame_refs = |inst_id: usize, body: usize, ref_base: usize, meta_idx: u32| {
        let Some(func) = store.instances[inst_id].module.data.register_fast[body]
            .get()
            .and_then(|o| o.as_deref())
        else {
            return;
        };
        let local_refs = func.local_ref_slots as usize;
        for &r in &ref_bank[ref_base..ref_base + local_refs] {
            roots.push(Value::Ref(r));
        }
        let meta = &func.blocks[meta_idx as usize];
        let s_start = meta.stack_start as usize;
        let s_end = s_start + meta.stack_len as usize;
        let live_op_refs = func.stack_types[s_start..s_end]
            .iter()
            .filter(|&&t| t == FastType::Ref)
            .count();
        let op_start = ref_base + local_refs;
        for &r in &ref_bank[op_start..op_start + live_op_refs] {
            roots.push(Value::Ref(r));
        }
    };
    for af in call_stack {
        push_fast_frame_refs(af.inst_id, af.body, af.ref_base, af.meta_after_call);
    }
    if let Some((cur_inst, cur_body, cur_ref_base, cur_meta_idx)) = cur_frame {
        push_fast_frame_refs(cur_inst, cur_body, cur_ref_base, cur_meta_idx);
    }
    roots
}

fn count_fast_active_labels(
    store: &Store,
    call_stack: &[ActiveFrame],
    cur_frame: Option<(usize, usize, u32)>,
) -> usize {
    let mut total = 0usize;
    for af in call_stack {
        total = total.saturating_add(af.labels_len as usize);
    }
    if let Some((cur_inst, cur_body, cur_meta_idx)) = cur_frame
        && let Some(f) = store.instances[cur_inst].module.data.register_fast[cur_body]
            .get()
            .and_then(|o| o.as_deref())
    {
        total = total.saturating_add(f.blocks[cur_meta_idx as usize].labels_len as usize);
    }
    total
}

pub(super) fn write_values_to_slots(
    values: &[Value],
    reg_bank: &mut [u64],
    mut reg_off: usize,
    ref_bank: &mut [RefValue],
    mut ref_off: usize,
) {
    for &v in values {
        match v {
            Value::I32(n) => {
                reg_bank[reg_off] = n as u32 as u64;
                reg_off += 1;
            }
            Value::I64(n) => {
                reg_bank[reg_off] = n as u64;
                reg_off += 1;
            }
            Value::F32(n) => {
                reg_bank[reg_off] = n as u64;
                reg_off += 1;
            }
            Value::F64(n) => {
                reg_bank[reg_off] = n;
                reg_off += 1;
            }
            Value::V128(vec) => {
                reg_bank[reg_off] = u64::from_le_bytes(vec.0[0..8].try_into().unwrap());
                reg_bank[reg_off + 1] = u64::from_le_bytes(vec.0[8..16].try_into().unwrap());
                reg_off += 2;
            }
            Value::Ref(r) => {
                ref_bank[ref_off] = r;
                ref_off += 1;
            }
        }
    }
}

pub(super) enum FastUnwind {
    Caught { switched_inst: bool },
    ReturnTop(Vec<Value>),
    Uncaught,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn unwind_fast_exception(
    ex: crate::ExceptionRef,
    instances: &crate::arena::Arena<crate::Inst>,
    exceptions: &crate::arena::Arena<crate::exceptions::Exception>,
    store_id: u64,
    dispatch_inst: usize,
    cur_inst: &mut usize,
    cur_body: &mut usize,
    cur_handle: &mut crate::Func,
    cur_reg_base: &mut usize,
    cur_ref_base: &mut usize,
    cur_logical_base: &mut usize,
    cur_mem0: &mut Option<usize>,
    ip: &mut usize,
    active_local_slots: &mut usize,
    active_labels: &mut usize,
    call_stack: &mut Vec<ActiveFrame>,
    reg_bank: &mut [u64],
    ref_bank: &mut [RefValue],
) -> Result<FastUnwind> {
    if ex.0.store != store_id || exceptions.generation(ex.0.index) != Some(ex.0.generation) {
        return Err(err(ErrorKind::Host, "foreign or stale handle"));
    }
    let ex_tag = exceptions[ex.0.index].tag;
    loop {
        let func = instances[*cur_inst].module.data.register_fast[*cur_body]
            .get()
            .and_then(|o| o.as_deref())
            .ok_or_else(|| trap("missing compiled register function"))?;
        let exec_ip = ip.saturating_sub(1) as u32;
        let inst_tags = &instances[*cur_inst].tags;
        if let Some(handler) = func.try_handlers.iter().find(|h| {
            exec_ip >= h.start_ip
                && exec_ip < h.end_ip
                && (h.tag_idx == u32::MAX || inst_tags[h.tag_idx as usize] == ex_tag)
        }) {
            let mut values = if handler.tag_idx != u32::MAX {
                exceptions[ex.0.index].payload.clone()
            } else {
                Vec::new()
            };
            if handler.kind == 1 || handler.kind == 3 {
                values.push(Value::Ref(RefValue::Exn(ex)));
            }
            if handler.is_return {
                if let Some(caller) = call_stack.pop() {
                    *active_local_slots =
                        active_local_slots.saturating_sub(func.num_locals as usize);
                    *active_labels = active_labels.saturating_sub(caller.labels_len as usize);
                    write_values_to_slots(
                        &values,
                        reg_bank,
                        caller.reg_base + caller.ret_dst_base as usize,
                        ref_bank,
                        caller.ref_base + caller.ret_ref_dst_base as usize,
                    );
                    *cur_inst = caller.inst_id;
                    *cur_body = caller.body;
                    *cur_handle = caller.func_handle;
                    *cur_reg_base = caller.reg_base;
                    *cur_ref_base = caller.ref_base;
                    *cur_logical_base = caller.logical_base;
                    *cur_mem0 = caller.mem0;
                    *ip = caller.ip;
                    return Ok(FastUnwind::Caught {
                        switched_inst: *cur_inst != dispatch_inst,
                    });
                } else {
                    return Ok(FastUnwind::ReturnTop(values));
                }
            } else {
                write_values_to_slots(
                    &values,
                    reg_bank,
                    *cur_reg_base + handler.dst_reg_base as usize,
                    ref_bank,
                    *cur_ref_base + handler.dst_ref_base as usize,
                );
                *ip = handler.target_ip as usize;
                return Ok(FastUnwind::Caught {
                    switched_inst: *cur_inst != dispatch_inst,
                });
            }
        }
        if let Some(caller) = call_stack.pop() {
            *active_local_slots = active_local_slots.saturating_sub(func.num_locals as usize);
            *active_labels = active_labels.saturating_sub(caller.labels_len as usize);
            *cur_inst = caller.inst_id;
            *cur_body = caller.body;
            *cur_handle = caller.func_handle;
            *cur_reg_base = caller.reg_base;
            *cur_ref_base = caller.ref_base;
            *cur_logical_base = caller.logical_base;
            *cur_mem0 = caller.mem0;
            *ip = caller.ip;
        } else {
            return Ok(FastUnwind::Uncaught);
        }
    }
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn run_loop<const FUEL: bool>(
    store: &mut Store,
    frames: &mut Vec<Frame>,
    stack: &mut Vec<Value>,
    fuel: &mut Option<u64>,
    mut cur_inst: usize,
    mut cur_body: usize,
    mut cur_handle: crate::Func,
    mut cur_logical_base: usize,
    mut ip: usize,
    mut cur_block_fuel: u16,
    reg_bank: &mut Vec<u64>,
    ref_bank: &mut Vec<RefValue>,
    call_stack: &mut Vec<ActiveFrame>,
    max_stack_height: usize,
    max_call_depth: usize,
) -> Result<FastOutcome> {
    let mut simd_scratch: Vec<Value> = Vec::new();
    let mut cur_reg_base: usize = 0;
    let mut cur_ref_base: usize = 0;
    let mut cur_mem0: Option<usize> = resolve_mem0(store, cur_inst);
    try_promote_inst_mems_dense_if_written(store, cur_inst);
    let mut cache_p0_idx: usize = 0;
    let mut cache_p1_idx: usize = 1;
    let frames_len = frames.len();
    let store_id = store.id;
    let max_local_slots_limit = store.engine.max_local_slots_limit;
    let max_labels_limit = store.engine.max_labels_limit;
    let mut active_labels = store.active_labels;
    let mut cur_frame_live = true;

    macro_rules! refund_on_trap {
        ($src_off:expr) => {{
            if FUEL && let Some(rem) = fuel {
                let unexec = cur_block_fuel.saturating_sub(($src_off as u16) + 1) as u64;
                *rem = rem.saturating_add(unexec);
            }
        }};
    }

    macro_rules! do_bail {
        ($meta:expr) => {{
            materialize_all(
                store,
                frames,
                stack,
                call_stack,
                cur_inst,
                cur_body,
                cur_handle,
                cur_reg_base,
                cur_ref_base,
                $meta,
                reg_bank,
                ref_bank,
            )?;
            return Ok(FastOutcome::Bailed);
        }};
    }

    let mut sync_current_fuel = true;
    let outcome: Result<FastOutcome> = (|| {
        loop {
            let fuel_before = *fuel;
            let mut cursors = ExecCursors {
                inst: cur_inst,
                body: cur_body,
                handle: cur_handle,
                reg_base: cur_reg_base,
                ref_base: cur_ref_base,
                logical_base: cur_logical_base,
                mem0: cur_mem0,
                ip,
                block_fuel: cur_block_fuel,
                active_local_slots: store.active_local_slots,
                active_labels,
            };
            let is_dense = cur_mem0.is_some_and(|i| store.mems[i].bytes.is_dense());
            let exit_res = if is_dense {
                dispatch_inner::<FUEL, true>(
                    store,
                    &mut cursors,
                    call_stack,
                    reg_bank,
                    ref_bank,
                    &mut simd_scratch,
                    fuel,
                    cache_p0_idx,
                    cache_p1_idx,
                    frames_len,
                    store_id,
                    max_local_slots_limit,
                    max_labels_limit,
                    max_stack_height,
                    max_call_depth,
                )
            } else {
                dispatch_inner::<FUEL, false>(
                    store,
                    &mut cursors,
                    call_stack,
                    reg_bank,
                    ref_bank,
                    &mut simd_scratch,
                    fuel,
                    cache_p0_idx,
                    cache_p1_idx,
                    frames_len,
                    store_id,
                    max_local_slots_limit,
                    max_labels_limit,
                    max_stack_height,
                    max_call_depth,
                )
            };
            cur_inst = cursors.inst;
            cur_body = cursors.body;
            cur_handle = cursors.handle;
            cur_reg_base = cursors.reg_base;
            cur_ref_base = cursors.ref_base;
            cur_logical_base = cursors.logical_base;
            cur_mem0 = cursors.mem0;
            ip = cursors.ip;
            cur_block_fuel = cursors.block_fuel;
            store.active_local_slots = cursors.active_local_slots;
            active_labels = cursors.active_labels;
            if *fuel != fuel_before {
                sync_current_fuel = true;
            }
            let exit = exit_res?;

            match exit {
                InnerExit::SwitchInst => {
                    cur_mem0 = resolve_mem0(store, cur_inst);
                    cache_p0_idx = 0;
                    cache_p1_idx = 1;
                    try_promote_inst_mems_dense_if_written(store, cur_inst);
                }
                InnerExit::SlowLoad {
                    op: lop,
                    mem,
                    offset,
                    raw,
                    dst,
                    kind,
                    src_off,
                } => match mem_load_slow(store, cur_inst, mem, lop, offset, raw) {
                    Ok((v, eff)) => {
                        let slot = &mut reg_bank[cur_reg_base + dst as usize];
                        match kind {
                            SlowLoadKind::Assign => *slot = v,
                            SlowLoadKind::AddU32 => {
                                *slot = (*slot as u32).wrapping_add(v as u32) as u64;
                            }
                            SlowLoadKind::AddF32 => {
                                *slot = (f32::from_bits(*slot as u32) + f32::from_bits(v as u32))
                                    .to_bits() as u64;
                            }
                            SlowLoadKind::AddF64 => {
                                *slot = (f64::from_bits(*slot) + f64::from_bits(v)).to_bits();
                            }
                        }
                        try_promote_inst_mem_dense(store, cur_inst, mem);
                        if store.instances[cur_inst]
                            .mems
                            .get(mem as usize)
                            .is_some_and(|h| cur_mem0 == Some(h.0.index))
                            && let Ok(p) = usize::try_from(eff >> PAGE_BITS)
                            && p != cache_p0_idx
                        {
                            cache_p1_idx = cache_p0_idx;
                            cache_p0_idx = p;
                        }
                    }
                    Err(e) => {
                        refund_on_trap!(src_off);
                        return Err(e);
                    }
                },
                InnerExit::SlowStore {
                    op: sop,
                    mem,
                    offset,
                    raw,
                    val,
                    src_off,
                } => match mem_store_slow(store, cur_inst, mem, sop, offset, raw, val) {
                    Ok(eff) => {
                        try_promote_inst_mem_dense(store, cur_inst, mem);
                        if store.instances[cur_inst]
                            .mems
                            .get(mem as usize)
                            .is_some_and(|h| cur_mem0 == Some(h.0.index))
                            && let Ok(p) = usize::try_from(eff >> PAGE_BITS)
                            && p != cache_p0_idx
                        {
                            cache_p1_idx = cache_p0_idx;
                            cache_p0_idx = p;
                        }
                    }
                    Err(e) => {
                        refund_on_trap!(src_off);
                        return Err(e);
                    }
                },
                InnerExit::SlowSimdMem {
                    op: sop,
                    mem,
                    offset,
                    raw,
                    dst,
                    in_vec,
                    lane,
                    src_off,
                } => match simd_mem_slow(store, cur_inst, mem, sop, offset, raw, in_vec, lane) {
                    Ok((res_vec, eff)) => {
                        if let Some(v) = res_vec {
                            write_v128(&mut reg_bank[cur_reg_base..], dst, v);
                        }
                        try_promote_inst_mem_dense(store, cur_inst, mem);
                        if store.instances[cur_inst]
                            .mems
                            .get(mem as usize)
                            .is_some_and(|h| cur_mem0 == Some(h.0.index))
                            && let Ok(p) = usize::try_from(eff >> PAGE_BITS)
                            && p != cache_p0_idx
                        {
                            cache_p1_idx = cache_p0_idx;
                            cache_p0_idx = p;
                        }
                    }
                    Err(e) => {
                        refund_on_trap!(src_off);
                        return Err(e);
                    }
                },
                InnerExit::MemSize { dst, mem } => {
                    let h = store.instances[cur_inst].mems[mem as usize];
                    let m = &store.mems[h.0.index];
                    let pages = (m.len()? as u64) >> m.ty.page_size_log2;
                    reg_bank[cur_reg_base + dst as usize] = if m.ty.index_type == IndexType::I64 {
                        pages
                    } else {
                        pages as u32 as u64
                    };
                }
                InnerExit::MemGrow { dst, delta, mem } => {
                    let res = mem_grow_slow(store, cur_inst, mem, delta)?;
                    reg_bank[cur_reg_base + dst as usize] = res;
                }
                InnerExit::MemCopy {
                    dst_mem,
                    src_mem,
                    dst,
                    src,
                    len,
                    src_off,
                } => {
                    if let Err(e) = mem_copy_slow(store, cur_inst, dst_mem, src_mem, dst, src, len)
                    {
                        refund_on_trap!(src_off);
                        return Err(e);
                    }
                    try_promote_inst_mem_dense(store, cur_inst, dst_mem);
                    if src_mem != dst_mem {
                        try_promote_inst_mem_dense(store, cur_inst, src_mem);
                    }
                }
                InnerExit::MemFill {
                    mem,
                    dst,
                    val,
                    len,
                    src_off,
                } => {
                    if let Err(e) = mem_fill_slow(store, cur_inst, mem, dst, val, len) {
                        refund_on_trap!(src_off);
                        return Err(e);
                    }
                    try_promote_inst_mem_dense(store, cur_inst, mem);
                }
                InnerExit::MemInit {
                    mem,
                    seg,
                    dst,
                    src,
                    len,
                    src_off,
                } => {
                    let res: Result<()> = (|| {
                        let n = usize::try_from(len).map_err(|_| trap("length overflow"))?;
                        let dest = store.instances[cur_inst].mems[mem as usize].0.index;
                        range(dst, n, store.mems[dest].len()?)?;
                        let data = store.instances[cur_inst]
                            .data_segment(seg as usize)
                            .unwrap_or(&[]);
                        let r = range(src, n, data.len())?;
                        store.mems[dest].write(dst, &data[r])?;
                        Ok(())
                    })();
                    if let Err(e) = res {
                        refund_on_trap!(src_off);
                        return Err(e);
                    }
                    try_promote_inst_mem_dense(store, cur_inst, mem);
                }
                InnerExit::DataDrop { seg } => {
                    store.instances[cur_inst].data[seg as usize] = false;
                }
                InnerExit::TableInit {
                    table,
                    seg,
                    dst,
                    src,
                    len,
                    src_off,
                } => {
                    let res: Result<()> = (|| {
                        let n = usize::try_from(len).map_err(|_| trap("length overflow"))?;
                        let target = store.instances[cur_inst].tabs[table as usize].0.index;
                        let out = crate::table_range(dst, n, store.tabs[target].values.len())?;
                        let values = store.instances[cur_inst].elems[seg as usize]
                            .as_deref()
                            .unwrap_or(&[]);
                        let r = crate::table_range(src, n, values.len())?;
                        store.tabs[target].values[out].copy_from_slice(&values[r]);
                        Ok(())
                    })();
                    if let Err(e) = res {
                        refund_on_trap!(src_off);
                        return Err(e);
                    }
                }
                InnerExit::ElemDrop { seg } => {
                    store.instances[cur_inst].elems[seg as usize] = None;
                }
                InnerExit::TableCopy {
                    dst_table,
                    src_table,
                    dst,
                    src,
                    len,
                    src_off,
                } => {
                    let res: Result<()> = (|| {
                        let n = usize::try_from(len).map_err(|_| trap("length overflow"))?;
                        let target = store.instances[cur_inst].tabs[dst_table as usize].0.index;
                        crate::table_range(dst, n, store.tabs[target].values.len())?;
                        let source = store.instances[cur_inst].tabs[src_table as usize].0.index;
                        crate::table_range(src, n, store.tabs[source].values.len())?;
                        if target == source {
                            store.tabs[target]
                                .values
                                .copy_within(src as usize..src as usize + n, dst as usize);
                        } else {
                            let mut done = 0usize;
                            while done < n {
                                if store.cancellation.is_cancelled() {
                                    return Err(err(
                                        ErrorKind::ResourceLimit,
                                        "execution cancelled",
                                    ));
                                }
                                let count = (n - done).min(4096);
                                let vals = store.tabs[source].values
                                    [src as usize + done..src as usize + done + count]
                                    .to_vec();
                                store.tabs[target].values
                                    [dst as usize + done..dst as usize + done + count]
                                    .copy_from_slice(&vals);
                                done += count;
                            }
                        }
                        Ok(())
                    })();
                    if let Err(e) = res {
                        refund_on_trap!(src_off);
                        return Err(e);
                    }
                }
                InnerExit::TableSize { dst, table } => {
                    let t = &store.tabs[store.instances[cur_inst].tabs[table as usize].0.index];
                    let len = t.values.len() as u64;
                    reg_bank[cur_reg_base + dst as usize] = if t.ty.index_type == IndexType::I64 {
                        len
                    } else {
                        len as u32 as u64
                    };
                }
                InnerExit::TableGrow {
                    dst,
                    val,
                    delta,
                    table,
                } => {
                    let remaining_table = store
                        .engine
                        .config
                        .limits
                        .max_store_table_elements
                        .saturating_sub(store.table_usage());
                    let tab_idx = store.instances[cur_inst].tabs[table as usize].0.index;
                    let t = &mut store.tabs[tab_idx];
                    let is64 = t.ty.index_type == IndexType::I64;
                    let n = if is64 { delta } else { delta as u32 as u64 };
                    let old = t.values.len() as u64;
                    let mut result = u64::MAX;
                    if let Some(new) = old.checked_add(n).filter(|n| {
                        *n <= t.ty.limits.max.unwrap_or(u64::MAX)
                            && *n <= store.engine.config.limits.max_table_elements
                            && n.saturating_sub(old) <= remaining_table
                    }) && let Ok(new) = usize::try_from(new)
                        && t.values.try_reserve(new - t.values.len()).is_ok()
                    {
                        t.values.resize(new, Value::Ref(val));
                        result = old;
                    }
                    reg_bank[cur_reg_base + dst as usize] =
                        if is64 { result } else { result as u32 as u64 };
                }
                InnerExit::AtomicSlow {
                    op: aop,
                    dst,
                    arg_idx,
                    src_off,
                } => {
                    let arg = store.instances[cur_inst].module.data.register_fast[cur_body]
                        .get()
                        .and_then(|o| o.as_deref())
                        .unwrap()
                        .atomic_args[arg_idx as usize];
                    if let Err(e) = exec_atomic_slow(
                        store,
                        cur_inst,
                        aop,
                        dst,
                        arg,
                        &mut reg_bank[cur_reg_base..],
                    ) {
                        refund_on_trap!(src_off);
                        return Err(e);
                    }
                    cur_mem0 = resolve_mem0(store, cur_inst);
                    cache_p0_idx = 0;
                    cache_p1_idx = 1;
                }
                InnerExit::Bail { meta } => {
                    do_bail!(meta);
                }
                InnerExit::BailAtCall { meta } => {
                    // Host call, non-fast callee, or tight stack/label limit:
                    // refund the 1 fuel charged for `call`/`call_indirect` and bail cleanly!
                    if FUEL && let Some(rem) = fuel {
                        *rem = rem.saturating_add(1);
                    }
                    do_bail!(meta);
                }
                InnerExit::CrossInstanceCall {
                    callee_handle,
                    callee_inst,
                    callee_body,
                    arg_base,
                    arg_slots,
                    arg_ref_base,
                    arg_ref_slots,
                    logical_arg_start,
                    meta_at_call: _,
                    meta_after_call,
                    src_off,
                } => {
                    let (cur_slots, cur_ref_slots, caller_labels) = {
                        let f = store.instances[cur_inst].module.data.register_fast[cur_body]
                            .get()
                            .and_then(|o| o.as_deref())
                            .unwrap();
                        (
                            f.slots as usize,
                            f.ref_slots as usize,
                            f.blocks[meta_after_call as usize].labels_len,
                        )
                    };
                    let (
                        callee_slots,
                        callee_ref_slots,
                        callee_num_locals,
                        callee_local_reg_slots,
                        callee_ref_heaps,
                    ) = {
                        let f = store.instances[callee_inst].module.data.register_fast[callee_body]
                            .get()
                            .and_then(|o| o.as_deref())
                            .unwrap();
                        (
                            f.slots as usize,
                            f.ref_slots as usize,
                            f.num_locals as usize,
                            f.local_reg_slots as usize,
                            f.local_ref_heaps.clone(),
                        )
                    };
                    let new_reg_base = cur_reg_base + cur_slots;
                    let needed = new_reg_base + callee_slots;
                    if needed > reg_bank.len() {
                        if reg_bank.try_reserve(needed - reg_bank.len()).is_err() {
                            refund_on_trap!(src_off);
                            return Err(err(ErrorKind::ResourceLimit, "frame allocation failed"));
                        }
                        reg_bank.resize(needed, 0);
                    }
                    let new_ref_base = cur_ref_base + cur_ref_slots;
                    let needed_ref = new_ref_base + callee_ref_slots;
                    if needed_ref > ref_bank.len() {
                        if ref_bank.try_reserve(needed_ref - ref_bank.len()).is_err() {
                            refund_on_trap!(src_off);
                            return Err(err(ErrorKind::ResourceLimit, "frame allocation failed"));
                        }
                        ref_bank.resize(needed_ref, RefValue::Null(crate::HeapType::None));
                    }
                    let arg_src = cur_reg_base + arg_base as usize;
                    let arg_slots_usize = arg_slots as usize;
                    if arg_slots_usize > 0 {
                        reg_bank.copy_within(arg_src..arg_src + arg_slots_usize, new_reg_base);
                    }
                    if callee_local_reg_slots > arg_slots_usize {
                        reg_bank
                            [new_reg_base + arg_slots_usize..new_reg_base + callee_local_reg_slots]
                            .fill(0);
                    }
                    let arg_ref_src = cur_ref_base + arg_ref_base as usize;
                    let arg_ref_slots_usize = arg_ref_slots as usize;
                    if arg_ref_slots_usize > 0 {
                        ref_bank.copy_within(
                            arg_ref_src..arg_ref_src + arg_ref_slots_usize,
                            new_ref_base,
                        );
                    }
                    for (i, &heap) in callee_ref_heaps.iter().enumerate() {
                        ref_bank[new_ref_base + arg_ref_slots_usize + i] = RefValue::Null(heap);
                    }
                    store.acquire_local_slots(callee_num_locals);
                    active_labels = active_labels.saturating_add(caller_labels as usize);
                    let next_logical_base = cur_logical_base + logical_arg_start as usize;
                    let callee_mem0 = resolve_mem0(store, callee_inst);
                    call_stack.push(ActiveFrame {
                        inst_id: cur_inst,
                        body: cur_body,
                        func_handle: cur_handle,
                        ip,
                        reg_base: cur_reg_base,
                        ref_base: cur_ref_base,
                        ret_dst_base: arg_base,
                        ret_ref_dst_base: arg_ref_base,
                        logical_base: cur_logical_base,
                        meta_after_call,
                        labels_len: caller_labels,
                        mem0: cur_mem0,
                    });
                    cur_inst = callee_inst;
                    cur_body = callee_body;
                    cur_handle = callee_handle;
                    cur_reg_base = new_reg_base;
                    cur_ref_base = new_ref_base;
                    cur_logical_base = next_logical_base;
                    cur_mem0 = callee_mem0;
                    try_promote_inst_mems_dense_if_written(store, cur_inst);
                    cache_p0_idx = 0;
                    cache_p1_idx = 1;
                    ip = 0;
                }
                InnerExit::CrossInstanceTailCall {
                    callee_handle,
                    callee_inst,
                    callee_body,
                    arg_base,
                    arg_slots,
                    arg_ref_base,
                    arg_ref_slots,
                    src_off,
                } => {
                    let cur_num_locals = store.instances[cur_inst].module.data.register_fast
                        [cur_body]
                        .get()
                        .and_then(|o| o.as_deref())
                        .unwrap()
                        .num_locals as usize;
                    let (
                        callee_slots,
                        callee_ref_slots,
                        callee_num_locals,
                        callee_local_reg_slots,
                        callee_ref_heaps,
                    ) = {
                        let f = store.instances[callee_inst].module.data.register_fast[callee_body]
                            .get()
                            .and_then(|o| o.as_deref())
                            .unwrap();
                        (
                            f.slots as usize,
                            f.ref_slots as usize,
                            f.num_locals as usize,
                            f.local_reg_slots as usize,
                            f.local_ref_heaps.clone(),
                        )
                    };
                    let needed = cur_reg_base + callee_slots;
                    if needed > reg_bank.len() {
                        if reg_bank.try_reserve(needed - reg_bank.len()).is_err() {
                            refund_on_trap!(src_off);
                            return Err(err(ErrorKind::ResourceLimit, "frame allocation failed"));
                        }
                        reg_bank.resize(needed, 0);
                    }
                    let needed_ref = cur_ref_base + callee_ref_slots;
                    if needed_ref > ref_bank.len() {
                        if ref_bank.try_reserve(needed_ref - ref_bank.len()).is_err() {
                            refund_on_trap!(src_off);
                            return Err(err(ErrorKind::ResourceLimit, "frame allocation failed"));
                        }
                        ref_bank.resize(needed_ref, RefValue::Null(crate::HeapType::None));
                    }
                    let arg_src = cur_reg_base + arg_base as usize;
                    let arg_slots_usize = arg_slots as usize;
                    if arg_slots_usize > 0 && arg_src != cur_reg_base {
                        reg_bank.copy_within(arg_src..arg_src + arg_slots_usize, cur_reg_base);
                    }
                    if callee_local_reg_slots > arg_slots_usize {
                        reg_bank
                            [cur_reg_base + arg_slots_usize..cur_reg_base + callee_local_reg_slots]
                            .fill(0);
                    }
                    let arg_ref_src = cur_ref_base + arg_ref_base as usize;
                    let arg_ref_slots_usize = arg_ref_slots as usize;
                    if arg_ref_slots_usize > 0 && arg_ref_src != cur_ref_base {
                        ref_bank.copy_within(
                            arg_ref_src..arg_ref_src + arg_ref_slots_usize,
                            cur_ref_base,
                        );
                    }
                    for (i, &heap) in callee_ref_heaps.iter().enumerate() {
                        ref_bank[cur_ref_base + arg_ref_slots_usize + i] = RefValue::Null(heap);
                    }
                    store.release_local_slots(cur_num_locals);
                    store.acquire_local_slots(callee_num_locals);
                    cur_inst = callee_inst;
                    cur_body = callee_body;
                    cur_handle = callee_handle;
                    cur_mem0 = resolve_mem0(store, callee_inst);
                    try_promote_inst_mems_dense_if_written(store, cur_inst);
                    cache_p0_idx = 0;
                    cache_p1_idx = 1;
                    ip = 0;
                }
                InnerExit::HostCall {
                    callee_handle,
                    arg_base,
                    arg_ref_base,
                    meta_after_call,
                } => {
                    let host = store.funcs[callee_handle.0.index]
                        .host
                        .clone()
                        .ok_or_else(|| trap("missing host callback"))?;
                    let ty = store.funcs[callee_handle.0.index].ty.clone();
                    let mut args = Vec::with_capacity(ty.params.len());
                    let mut off = cur_reg_base + arg_base as usize;
                    let mut roff = cur_ref_base + arg_ref_base as usize;
                    for &pt in &ty.params {
                        let fty =
                            FastType::from_val(pt).ok_or_else(|| trap("host argument type"))?;
                        args.push(slots_to_value(fty, reg_bank, off, ref_bank, roff));
                        off += fty.slots() as usize;
                        roff += fty.ref_slots() as usize;
                    }
                    for value in &args {
                        store.validate_value(*value)?;
                    }
                    store.check_function_values(
                        &store.funcs[callee_handle.0.index],
                        &args,
                        &ty.params,
                    )?;
                    let roots = collect_fast_host_roots(
                        store,
                        frames,
                        stack,
                        call_stack,
                        Some((cur_inst, cur_body, cur_ref_base, meta_after_call)),
                        ref_bank,
                        &args,
                    );
                    let fast_labels = count_fast_active_labels(
                        store,
                        call_stack,
                        Some((cur_inst, cur_body, meta_after_call)),
                    );
                    let saved_labels = store.active_labels;
                    store.active_labels = saved_labels.saturating_add(fast_labels);
                    store.current_fuel = *fuel;
                    sync_current_fuel = false;
                    store.active_roots.push(roots);
                    let result = host(store, &args);
                    store.active_roots.pop();
                    store.active_labels = saved_labels;
                    let out = match result? {
                        RunOutcome::Suspended { .. } => {
                            return Err(err(
                                ErrorKind::Host,
                                "host suspension cannot cross an active guest call",
                            ));
                        }
                        RunOutcome::Returned(out) => out,
                        RunOutcome::Exception(ex) => {
                            let mut active_slots = store.active_local_slots;
                            let unwind = unwind_fast_exception(
                                ex,
                                &store.instances,
                                &store.exceptions,
                                store_id,
                                cur_inst,
                                &mut cur_inst,
                                &mut cur_body,
                                &mut cur_handle,
                                &mut cur_reg_base,
                                &mut cur_ref_base,
                                &mut cur_logical_base,
                                &mut cur_mem0,
                                &mut ip,
                                &mut active_slots,
                                &mut active_labels,
                                call_stack,
                                reg_bank,
                                ref_bank,
                            )?;
                            store.active_local_slots = active_slots;
                            match unwind {
                                FastUnwind::Caught { .. } => {
                                    if store.cancellation.is_cancelled() {
                                        return Err(err(
                                            ErrorKind::ResourceLimit,
                                            "execution cancelled",
                                        ));
                                    }
                                    cur_mem0 = resolve_mem0(store, cur_inst);
                                    try_promote_inst_mems_dense_if_written(store, cur_inst);
                                    cache_p0_idx = 0;
                                    cache_p1_idx = 1;
                                    continue;
                                }
                                FastUnwind::ReturnTop(values) => {
                                    let entry_frame = frames.last().unwrap();
                                    let entry_base = entry_frame.base;
                                    let entry_locals = entry_frame.locals.len();
                                    let cur_num_locals =
                                        store.instances[cur_inst].module.data.register_fast
                                            [cur_body]
                                            .get()
                                            .and_then(|o| o.as_deref())
                                            .unwrap()
                                            .num_locals
                                            as usize;
                                    stack.truncate(entry_base);
                                    stack.extend(values);
                                    store.release_local_slots(cur_num_locals);
                                    store.acquire_local_slots(entry_locals);
                                    return Ok(FastOutcome::Returned);
                                }
                                FastUnwind::Uncaught => {
                                    let entry_frame = frames.last().unwrap();
                                    let entry_locals = entry_frame.locals.len();
                                    let cur_num_locals =
                                        store.instances[cur_inst].module.data.register_fast
                                            [cur_body]
                                            .get()
                                            .and_then(|o| o.as_deref())
                                            .unwrap()
                                            .num_locals
                                            as usize;
                                    store.release_local_slots(cur_num_locals);
                                    store.acquire_local_slots(entry_locals);
                                    return Ok(FastOutcome::Exception(ex));
                                }
                            }
                        }
                    };
                    for value in &out {
                        store.validate_value(*value)?;
                    }
                    store.check_function_values(
                        &store.funcs[callee_handle.0.index],
                        &out,
                        &ty.results,
                    )?;
                    write_values_to_slots(
                        &out,
                        reg_bank,
                        cur_reg_base + arg_base as usize,
                        ref_bank,
                        cur_ref_base + arg_ref_base as usize,
                    );
                    if store.cancellation.is_cancelled() {
                        return Err(err(ErrorKind::ResourceLimit, "execution cancelled"));
                    }
                    cur_mem0 = resolve_mem0(store, cur_inst);
                    try_promote_inst_mems_dense_if_written(store, cur_inst);
                    cache_p0_idx = 0;
                    cache_p1_idx = 1;
                }
                InnerExit::HostTailCall {
                    callee_handle,
                    arg_base,
                    arg_ref_base,
                } => {
                    let host = store.funcs[callee_handle.0.index]
                        .host
                        .clone()
                        .ok_or_else(|| trap("missing host callback"))?;
                    let ty = store.funcs[callee_handle.0.index].ty.clone();
                    let mut args = Vec::with_capacity(ty.params.len());
                    let mut off = cur_reg_base + arg_base as usize;
                    let mut roff = cur_ref_base + arg_ref_base as usize;
                    for &pt in &ty.params {
                        let fty =
                            FastType::from_val(pt).ok_or_else(|| trap("host argument type"))?;
                        args.push(slots_to_value(fty, reg_bank, off, ref_bank, roff));
                        off += fty.slots() as usize;
                        roff += fty.ref_slots() as usize;
                    }
                    for value in &args {
                        store.validate_value(*value)?;
                    }
                    store.check_function_values(
                        &store.funcs[callee_handle.0.index],
                        &args,
                        &ty.params,
                    )?;
                    // A tail call drops the departing frame before invoking the host:
                    // release its locals/labels and exclude both its locals and dead operands from GC roots.
                    let departing_locals = store.instances[cur_inst].module.data.register_fast
                        [cur_body]
                        .get()
                        .and_then(|o| o.as_deref())
                        .unwrap()
                        .num_locals as usize;
                    store.release_local_slots(departing_locals);
                    cur_frame_live = false;
                    let roots = collect_fast_host_roots(
                        store, frames, stack, call_stack, None, ref_bank, &args,
                    );
                    let fast_labels = count_fast_active_labels(store, call_stack, None);
                    let saved_labels = store.active_labels;
                    store.active_labels = saved_labels.saturating_add(fast_labels);
                    store.current_fuel = *fuel;
                    sync_current_fuel = false;
                    store.active_roots.push(roots);
                    let result = host(store, &args);
                    store.active_roots.pop();
                    store.active_labels = saved_labels;
                    let out = match result? {
                        RunOutcome::Suspended { .. } => {
                            return Err(err(
                                ErrorKind::Host,
                                "host suspension cannot cross an active guest call",
                            ));
                        }
                        RunOutcome::Returned(out) => out,
                        RunOutcome::Exception(ex) => {
                            store.check(ex.0, &store.exceptions)?;
                            if let Some(caller) = call_stack.pop() {
                                active_labels =
                                    active_labels.saturating_sub(caller.labels_len as usize);
                                cur_frame_live = true;
                                cur_inst = caller.inst_id;
                                cur_body = caller.body;
                                cur_handle = caller.func_handle;
                                cur_reg_base = caller.reg_base;
                                cur_ref_base = caller.ref_base;
                                cur_logical_base = caller.logical_base;
                                cur_mem0 = caller.mem0;
                                ip = caller.ip;
                                let mut active_slots = store.active_local_slots;
                                let unwind = unwind_fast_exception(
                                    ex,
                                    &store.instances,
                                    &store.exceptions,
                                    store_id,
                                    cur_inst,
                                    &mut cur_inst,
                                    &mut cur_body,
                                    &mut cur_handle,
                                    &mut cur_reg_base,
                                    &mut cur_ref_base,
                                    &mut cur_logical_base,
                                    &mut cur_mem0,
                                    &mut ip,
                                    &mut active_slots,
                                    &mut active_labels,
                                    call_stack,
                                    reg_bank,
                                    ref_bank,
                                )?;
                                store.active_local_slots = active_slots;
                                match unwind {
                                    FastUnwind::Caught { .. } => {
                                        if store.cancellation.is_cancelled() {
                                            return Err(err(
                                                ErrorKind::ResourceLimit,
                                                "execution cancelled",
                                            ));
                                        }
                                        cur_mem0 = resolve_mem0(store, cur_inst);
                                        try_promote_inst_mems_dense_if_written(store, cur_inst);
                                        cache_p0_idx = 0;
                                        cache_p1_idx = 1;
                                        continue;
                                    }
                                    FastUnwind::ReturnTop(values) => {
                                        let entry_frame = frames.last().unwrap();
                                        let entry_base = entry_frame.base;
                                        let entry_locals = entry_frame.locals.len();
                                        let cur_num_locals =
                                            store.instances[cur_inst].module.data.register_fast
                                                [cur_body]
                                                .get()
                                                .and_then(|o| o.as_deref())
                                                .unwrap()
                                                .num_locals
                                                as usize;
                                        stack.truncate(entry_base);
                                        stack.extend(values);
                                        store.release_local_slots(cur_num_locals);
                                        store.acquire_local_slots(entry_locals);
                                        return Ok(FastOutcome::Returned);
                                    }
                                    FastUnwind::Uncaught => {
                                        let entry_frame = frames.last().unwrap();
                                        let entry_locals = entry_frame.locals.len();
                                        let cur_num_locals =
                                            store.instances[cur_inst].module.data.register_fast
                                                [cur_body]
                                                .get()
                                                .and_then(|o| o.as_deref())
                                                .unwrap()
                                                .num_locals
                                                as usize;
                                        store.release_local_slots(cur_num_locals);
                                        store.acquire_local_slots(entry_locals);
                                        return Ok(FastOutcome::Exception(ex));
                                    }
                                }
                            } else {
                                let entry_frame = frames.last().unwrap();
                                let entry_locals = entry_frame.locals.len();
                                store.acquire_local_slots(entry_locals);
                                return Ok(FastOutcome::Exception(ex));
                            }
                        }
                    };
                    for value in &out {
                        store.validate_value(*value)?;
                    }
                    store.check_function_values(
                        &store.funcs[callee_handle.0.index],
                        &out,
                        &ty.results,
                    )?;
                    if let Some(caller) = call_stack.pop() {
                        active_labels = active_labels.saturating_sub(caller.labels_len as usize);
                        cur_frame_live = true;
                        write_values_to_slots(
                            &out,
                            reg_bank,
                            caller.reg_base + caller.ret_dst_base as usize,
                            ref_bank,
                            caller.ref_base + caller.ret_ref_dst_base as usize,
                        );
                        cur_inst = caller.inst_id;
                        cur_body = caller.body;
                        cur_handle = caller.func_handle;
                        cur_reg_base = caller.reg_base;
                        cur_ref_base = caller.ref_base;
                        cur_logical_base = caller.logical_base;
                        ip = caller.ip;
                        if store.cancellation.is_cancelled() {
                            return Err(err(ErrorKind::ResourceLimit, "execution cancelled"));
                        }
                        cur_mem0 = resolve_mem0(store, cur_inst);
                        try_promote_inst_mems_dense_if_written(store, cur_inst);
                        cache_p0_idx = 0;
                        cache_p1_idx = 1;
                    } else {
                        let entry_frame = frames.last().unwrap();
                        let entry_base = entry_frame.base;
                        let entry_locals = entry_frame.locals.len();
                        stack.truncate(entry_base);
                        stack.extend(out);
                        store.acquire_local_slots(entry_locals);
                        return Ok(FastOutcome::Returned);
                    }
                }
                InnerExit::ReturnTop {
                    base,
                    count: _,
                    ref_base,
                    ref_count: _,
                } => {
                    let entry_frame = frames.last().unwrap();
                    let entry_base = entry_frame.base;
                    let entry_locals = entry_frame.locals.len();
                    stack.truncate(entry_base);
                    let regs = &reg_bank[cur_reg_base..];
                    let refs = &ref_bank[cur_ref_base..];
                    let cur_func = store.instances[cur_inst].module.data.register_fast[cur_body]
                        .get()
                        .and_then(|o| o.as_deref())
                        .unwrap();
                    let cur_num_locals = cur_func.num_locals as usize;
                    let mut off = base as usize;
                    let mut roff = ref_base as usize;
                    for &ty in &cur_func.result_types {
                        stack.push(slots_to_value(ty, regs, off, refs, roff));
                        off += ty.slots() as usize;
                        roff += ty.ref_slots() as usize;
                    }
                    // Reconcile `active_local_slots` to `entry_frame.locals.len()` (which `execution.rs`
                    // releases on `FastOutcome::Returned`) in case a tail call replaced the entry frame.
                    store.release_local_slots(cur_num_locals);
                    store.acquire_local_slots(entry_locals);
                    return Ok(FastOutcome::Returned);
                }
                InnerExit::ReturnExceptionValues(values) => {
                    let entry_frame = frames.last().unwrap();
                    let entry_base = entry_frame.base;
                    let entry_locals = entry_frame.locals.len();
                    let cur_num_locals = store.instances[cur_inst].module.data.register_fast
                        [cur_body]
                        .get()
                        .and_then(|o| o.as_deref())
                        .unwrap()
                        .num_locals as usize;
                    stack.truncate(entry_base);
                    stack.extend(values);
                    store.release_local_slots(cur_num_locals);
                    store.acquire_local_slots(entry_locals);
                    return Ok(FastOutcome::Returned);
                }
                InnerExit::UncaughtException(ex) => {
                    let entry_frame = frames.last().unwrap();
                    let entry_locals = entry_frame.locals.len();
                    let cur_num_locals = store.instances[cur_inst].module.data.register_fast
                        [cur_body]
                        .get()
                        .and_then(|o| o.as_deref())
                        .unwrap()
                        .num_locals as usize;
                    store.release_local_slots(cur_num_locals);
                    store.acquire_local_slots(entry_locals);
                    return Ok(FastOutcome::Exception(ex));
                }
            }
        }
    })();
    if sync_current_fuel {
        store.current_fuel = *fuel;
    }
    match outcome {
        Ok(val) => Ok(val),
        Err(error) => {
            let bt_frames = cur_frame_live
                .then_some((cur_inst, cur_body))
                .into_iter()
                .chain(call_stack.iter().rev().map(|af| (af.inst_id, af.body)))
                .chain(
                    frames[..frames.len().saturating_sub(1)]
                        .iter()
                        .rev()
                        .map(|f| (f.function.instance, f.function.body)),
                );
            Err(store.attach_trap_backtrace(error, bt_frames))
        }
    }
}
