use super::frames::{
    FastUnwind, resolve_indirect_callee, resolve_ref_callee, slots_to_value, unwind_fast_exception,
    valtype_to_value, value_to_bits,
};
use super::gc::{
    exec_array_get, exec_array_len, exec_array_set, exec_extern_convert, exec_gc_alloc,
    exec_ref_cast_op, exec_ref_get_desc, exec_struct_get, exec_struct_set, validate_ref_fast,
};
use super::memory::{
    exec_atomic_inline, exec_cold_mem_bulk, fast_exec_mem_gen, fast_read_m32, fast_read_mem0,
    fast_read_u8_m32, fast_read_u8_mem0, fast_write_m32, fast_write_mem0, fast_write_u8_m32,
    fast_write_u8_mem0,
};
use super::op::RegOp;
use super::scalar::{
    eval_f32_cmp, eval_f64_cmp, eval_i32_cmp, eval_i64_cmp, exec_cold_scalar_alu, wasm_f32_max,
    wasm_f32_min, wasm_f64_max, wasm_f64_min,
};
use super::simd::{
    LOAD_V128_KIND_OPS, exec_cold_simd, fast_exec_simd_mem_gen, fast_load_v128_kind_mem0,
    fast_load_v128_lane_mem0, fast_store_v128_lane_mem0, read_f32x4, read_u16x8, read_u32x4,
    read_v128, read_v128_words, swar_add_u8x8, swar_add_u16x4, swar_bitmask_u8x8, swar_sub_u8x8,
    swar_sub_u16x4, write_f32x4, write_u16x8, write_u32x4, write_v128, write_v128_words,
};
use super::{
    ActiveFrame, ExecCursors, FastFunction, FastType, InnerExit, PAGE_BITS, SlowLoadKind,
    get_or_compile_ref,
};
use crate::{ErrorKind, IndexType, RefValue, Result, Store, Value, err, trap};
use std::sync::atomic::Ordering;

/// Inner register dispatch loop specialized on `FUEL` and `DENSE` memory backing.
/// When `DENSE == true`, `p0_slice` spans the entire contiguous linear memory 0 (`p0_base == 0`,
/// `p1_slice` dead), freeing registers and eliminating all 2-page LRU checks and misses.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(super) fn dispatch_inner<const FUEL: bool, const DENSE: bool>(
    store: &mut Store,
    cursors: &mut ExecCursors,
    call_stack: &mut Vec<ActiveFrame>,
    reg_bank: &mut Vec<u64>,
    ref_bank: &mut Vec<RefValue>,
    simd_scratch: &mut Vec<Value>,
    fuel: &mut Option<u64>,
    cache_p0_idx: usize,
    cache_p1_idx: usize,
    frames_len: usize,
    store_id: u64,
    max_local_slots_limit: usize,
    max_labels_limit: usize,
    max_stack_height: usize,
    max_call_depth: usize,
) -> Result<InnerExit> {
    let mut cur_inst = cursors.inst;
    let mut cur_body = cursors.body;
    let mut cur_handle = cursors.handle;
    let mut cur_reg_base = cursors.reg_base;
    let mut cur_ref_base = cursors.ref_base;
    let mut cur_logical_base = cursors.logical_base;
    let mut cur_mem0 = cursors.mem0;
    let mut ip = cursors.ip;
    let mut cur_block_fuel = cursors.block_fuel;
    let mut active_local_slots = cursors.active_local_slots;
    let mut active_labels = cursors.active_labels;
    #[cfg(test)]
    let has_bulk_cancel_hook = store.bulk_cancel_after.is_some();

    macro_rules! refund_on_trap {
        ($src_off:expr) => {{
            if FUEL && let Some(rem) = fuel {
                let unexec = cur_block_fuel.saturating_sub(($src_off as u16) + 1) as u64;
                *rem = rem.saturating_add(unexec);
            }
        }};
    }

    let exit: Result<InnerExit> = (|| {
        let static_object_count = store.funcs.live_len()
            + store.mems.live_len()
            + store.tabs.live_len()
            + store.globals.live_len()
            + store.instances.live_len()
            + store.tags.live_len()
            + store.externs.len();
        let max_store_objects = store.engine.config.limits.max_store_objects;
        let max_table_elements = store.engine.config.limits.max_table_elements as usize;
        let instances = &store.instances;
        let funcs = &store.funcs;
        let tabs = &mut store.tabs;
        let globals = &mut store.globals;
        let gc = &mut store.gc;
        let tags = &store.tags;
        let tag_modules = &store.tag_modules;
        let tag_instances = &store.tag_instances;
        let exceptions = &mut store.exceptions;
        let extern_objects = &store.extern_objects;
        let cancellation = &store.cancellation;
        let cancel = &cancellation.0;
        let dispatch_inst = cur_inst;
        let canonical_lock = &store.engine.canonical;
        let max_type_work = store.engine.config.limits.max_type_work;
        let (mems_before, mem0_opt, mems_after) = store.mems.split_index_mut(cur_mem0);
        let mem0_split_idx = mems_before.len();
        let (p0_base, p0_slice, p1_base, p1_slice): (usize, &mut [u8], usize, &mut [u8]) = if DENSE
        {
            match mem0_opt.and_then(|m| m.bytes.dense_slice_mut()) {
                Some(slice) => (0, slice, 0, &mut []),
                None => (0, &mut [], 0, &mut []),
            }
        } else {
            match mem0_opt {
                Some(m) => {
                    let (s0, s1) = m.bytes.allocated_two_pages_mut(cache_p0_idx, cache_p1_idx);
                    (cache_p0_idx << PAGE_BITS, s0, cache_p1_idx << PAGE_BITS, s1)
                }
                None => (0, &mut [], 0, &mut []),
            }
        };
        let cur_inst_ref = &instances[cur_inst];
        let inst_globals = &cur_inst_ref.globals;
        let inst_funcs = &cur_inst_ref.funcs;
        let inst_tabs = &cur_inst_ref.tabs;
        let inst_mems = &cur_inst_ref.mems;
        let inst_canonical = &cur_inst_ref.module.data.canonical;
        let inst_fast = &cur_inst_ref.module.data.register_fast;
        let mut cur_func: &FastFunction = inst_fast[cur_body]
            .get()
            .and_then(|o| o.as_deref())
            .unwrap();
        let mut ops: &[RegOp] = &cur_func.ops;
        let mut consts: &[u64] = &cur_func.consts;
        let mem0_64 = cur_func.mem0_is_64;
        let mut regs: &mut [u64] = &mut reg_bank[cur_reg_base..];
        let mut refs: &mut [RefValue] = &mut ref_bank[cur_ref_base..];
        let mut remaining_fuel = if FUEL { fuel.unwrap_or(0) } else { 0 };

        macro_rules! inline_call_target {
            ($callee_handle:expr, $arg_base:expr, $arg_slots:expr, $arg_ref_base:expr, $arg_ref_slots:expr, $logical_arg_start:expr, $meta_at_call:expr, $meta_after_call:expr, $src_off:expr) => {{
                let callee_handle = $callee_handle;
                let Some(callee_fn) = funcs
                    .get_live(callee_handle.0.index, callee_handle.0.generation)
                    .filter(|_| callee_handle.0.store == store_id)
                else {
                    if FUEL {
                        *fuel = Some(remaining_fuel);
                    }
                    refund_on_trap!($src_off);
                    return Err(err(ErrorKind::Host, "foreign or stale handle"));
                };
                let callee_inst = callee_fn.instance;
                let callee_body = callee_fn.body;
                if callee_fn.host.is_some() {
                    if FUEL {
                        *fuel = Some(remaining_fuel);
                    }
                    break InnerExit::HostCall {
                        callee_handle,
                        arg_base: $arg_base,
                        arg_ref_base: $arg_ref_base,
                        meta_after_call: $meta_after_call,
                    };
                }
                if let Some(callee_fast) =
                    get_or_compile_ref(&instances[callee_inst].module, callee_body)
                {
                    if frames_len + call_stack.len() >= max_call_depth {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        refund_on_trap!($src_off);
                        return Err(err(ErrorKind::ResourceLimit, "call depth exhausted"));
                    }
                    let nloc = callee_fast.num_locals as usize;
                    if active_local_slots
                        .checked_add(nloc)
                        .is_none_or(|n| n > max_local_slots_limit)
                    {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        refund_on_trap!($src_off);
                        return Err(err(ErrorKind::ResourceLimit, "active local slots limit"));
                    }
                    let next_logical_base = cur_logical_base + $logical_arg_start as usize;
                    let stack_ok = next_logical_base
                        .checked_add(callee_fast.stack_peak)
                        .is_some_and(|h| h <= max_stack_height);
                    let caller_labels = cur_func.blocks[$meta_after_call as usize].labels_len;
                    let labels_ok = active_labels
                        .checked_add(caller_labels as usize)
                        .and_then(|n| n.checked_add(callee_fast.max_nesting))
                        .is_some_and(|n| n <= max_labels_limit);
                    if stack_ok && labels_ok {
                        if callee_inst == cur_inst {
                            let new_reg_base = cur_reg_base + cur_func.slots as usize;
                            let needed = new_reg_base + callee_fast.slots as usize;
                            if needed > reg_bank.len() {
                                if reg_bank.try_reserve(needed - reg_bank.len()).is_err() {
                                    if FUEL {
                                        *fuel = Some(remaining_fuel);
                                    }
                                    refund_on_trap!($src_off);
                                    return Err(err(
                                        ErrorKind::ResourceLimit,
                                        "frame allocation failed",
                                    ));
                                }
                                reg_bank.resize(needed, 0);
                            }
                            let new_ref_base = cur_ref_base + cur_func.ref_slots as usize;
                            let needed_ref = new_ref_base + callee_fast.ref_slots as usize;
                            if needed_ref > ref_bank.len() {
                                if ref_bank.try_reserve(needed_ref - ref_bank.len()).is_err() {
                                    if FUEL {
                                        *fuel = Some(remaining_fuel);
                                    }
                                    refund_on_trap!($src_off);
                                    return Err(err(
                                        ErrorKind::ResourceLimit,
                                        "frame allocation failed",
                                    ));
                                }
                                ref_bank.resize(needed_ref, RefValue::Null(crate::HeapType::None));
                            }
                            let arg_src = cur_reg_base + $arg_base as usize;
                            let arg_slots = $arg_slots as usize;
                            let nloc_reg = callee_fast.local_reg_slots as usize;
                            if arg_slots > 0 {
                                reg_bank.copy_within(arg_src..arg_src + arg_slots, new_reg_base);
                            }
                            if nloc_reg > arg_slots {
                                reg_bank[new_reg_base + arg_slots..new_reg_base + nloc_reg].fill(0);
                            }
                            let arg_ref_src = cur_ref_base + $arg_ref_base as usize;
                            let arg_ref_slots = $arg_ref_slots as usize;
                            if arg_ref_slots > 0 {
                                ref_bank.copy_within(
                                    arg_ref_src..arg_ref_src + arg_ref_slots,
                                    new_ref_base,
                                );
                            }
                            for (i, &heap) in callee_fast.local_ref_heaps.iter().enumerate() {
                                ref_bank[new_ref_base + arg_ref_slots + i] = RefValue::Null(heap);
                            }
                            active_local_slots += nloc;
                            active_labels += caller_labels as usize;
                            call_stack.push(ActiveFrame {
                                inst_id: cur_inst,
                                body: cur_body,
                                func_handle: cur_handle,
                                ip,
                                reg_base: cur_reg_base,
                                ref_base: cur_ref_base,
                                ret_dst_base: $arg_base,
                                ret_ref_dst_base: $arg_ref_base,
                                logical_base: cur_logical_base,
                                meta_after_call: $meta_after_call,
                                labels_len: caller_labels,
                                mem0: cur_mem0,
                            });
                            cur_body = callee_body;
                            cur_handle = callee_handle;
                            cur_func = callee_fast;
                            cur_reg_base = new_reg_base;
                            cur_ref_base = new_ref_base;
                            cur_logical_base = next_logical_base;
                            ops = &cur_func.ops;
                            consts = &cur_func.consts;
                            regs = &mut reg_bank[cur_reg_base..];
                            refs = &mut ref_bank[cur_ref_base..];
                            ip = 0;
                            continue;
                        } else {
                            if FUEL {
                                *fuel = Some(remaining_fuel);
                            }
                            break InnerExit::CrossInstanceCall {
                                callee_handle,
                                callee_inst,
                                callee_body,
                                arg_base: $arg_base,
                                arg_slots: $arg_slots,
                                arg_ref_base: $arg_ref_base,
                                arg_ref_slots: $arg_ref_slots,
                                logical_arg_start: $logical_arg_start,
                                meta_at_call: $meta_at_call,
                                meta_after_call: $meta_after_call,
                                src_off: $src_off,
                            };
                        }
                    }
                }
                if FUEL {
                    *fuel = Some(remaining_fuel);
                }
                break InnerExit::BailAtCall {
                    meta: $meta_at_call,
                };
            }};
        }

        macro_rules! inline_tail_call_target {
            ($callee_handle:expr, $arg_base:expr, $arg_slots:expr, $arg_ref_base:expr, $arg_ref_slots:expr, $meta_at_call:expr, $src_off:expr) => {{
                let callee_handle = $callee_handle;
                let Some(callee_fn) = funcs
                    .get_live(callee_handle.0.index, callee_handle.0.generation)
                    .filter(|_| callee_handle.0.store == store_id)
                else {
                    if FUEL {
                        *fuel = Some(remaining_fuel);
                    }
                    refund_on_trap!($src_off);
                    return Err(err(ErrorKind::Host, "foreign or stale handle"));
                };
                let callee_inst = callee_fn.instance;
                let callee_body = callee_fn.body;
                if callee_fn.host.is_some() {
                    if FUEL {
                        *fuel = Some(remaining_fuel);
                    }
                    break InnerExit::HostTailCall {
                        callee_handle,
                        arg_base: $arg_base,
                        arg_ref_base: $arg_ref_base,
                    };
                }
                if let Some(callee_fast) =
                    get_or_compile_ref(&instances[callee_inst].module, callee_body)
                {
                    let old_nloc = cur_func.num_locals as usize;
                    let new_nloc = callee_fast.num_locals as usize;
                    let Some(next_active_locals) = active_local_slots
                        .saturating_sub(old_nloc)
                        .checked_add(new_nloc)
                        .filter(|&n| n <= max_local_slots_limit)
                    else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        refund_on_trap!($src_off);
                        return Err(err(ErrorKind::ResourceLimit, "active local slots limit"));
                    };
                    let stack_ok = cur_logical_base
                        .checked_add(callee_fast.stack_peak)
                        .is_some_and(|h| h <= max_stack_height);
                    let labels_ok = active_labels
                        .checked_add(callee_fast.max_nesting)
                        .is_some_and(|n| n <= max_labels_limit);
                    if stack_ok && labels_ok {
                        if callee_inst == cur_inst {
                            let needed = cur_reg_base + callee_fast.slots as usize;
                            if needed > reg_bank.len() {
                                if reg_bank.try_reserve(needed - reg_bank.len()).is_err() {
                                    if FUEL {
                                        *fuel = Some(remaining_fuel);
                                    }
                                    refund_on_trap!($src_off);
                                    return Err(err(
                                        ErrorKind::ResourceLimit,
                                        "frame allocation failed",
                                    ));
                                }
                                reg_bank.resize(needed, 0);
                            }
                            let needed_ref = cur_ref_base + callee_fast.ref_slots as usize;
                            if needed_ref > ref_bank.len() {
                                if ref_bank.try_reserve(needed_ref - ref_bank.len()).is_err() {
                                    if FUEL {
                                        *fuel = Some(remaining_fuel);
                                    }
                                    refund_on_trap!($src_off);
                                    return Err(err(
                                        ErrorKind::ResourceLimit,
                                        "frame allocation failed",
                                    ));
                                }
                                ref_bank.resize(needed_ref, RefValue::Null(crate::HeapType::None));
                            }
                            let arg_src = cur_reg_base + $arg_base as usize;
                            let arg_slots = $arg_slots as usize;
                            let new_nloc_reg = callee_fast.local_reg_slots as usize;
                            if arg_slots > 0 && arg_src != cur_reg_base {
                                reg_bank.copy_within(arg_src..arg_src + arg_slots, cur_reg_base);
                            }
                            if new_nloc_reg > arg_slots {
                                reg_bank[cur_reg_base + arg_slots..cur_reg_base + new_nloc_reg]
                                    .fill(0);
                            }
                            let arg_ref_src = cur_ref_base + $arg_ref_base as usize;
                            let arg_ref_slots = $arg_ref_slots as usize;
                            if arg_ref_slots > 0 && arg_ref_src != cur_ref_base {
                                ref_bank.copy_within(
                                    arg_ref_src..arg_ref_src + arg_ref_slots,
                                    cur_ref_base,
                                );
                            }
                            for (i, &heap) in callee_fast.local_ref_heaps.iter().enumerate() {
                                ref_bank[cur_ref_base + arg_ref_slots + i] = RefValue::Null(heap);
                            }
                            active_local_slots = next_active_locals;
                            cur_body = callee_body;
                            cur_handle = callee_handle;
                            cur_func = callee_fast;
                            ops = &cur_func.ops;
                            consts = &cur_func.consts;
                            regs = &mut reg_bank[cur_reg_base..];
                            refs = &mut ref_bank[cur_ref_base..];
                            ip = 0;
                            continue;
                        } else {
                            if FUEL {
                                *fuel = Some(remaining_fuel);
                            }
                            break InnerExit::CrossInstanceTailCall {
                                callee_handle,
                                callee_inst,
                                callee_body,
                                arg_base: $arg_base,
                                arg_slots: $arg_slots,
                                arg_ref_base: $arg_ref_base,
                                arg_ref_slots: $arg_ref_slots,
                                src_off: $src_off,
                            };
                        }
                    }
                }
                if FUEL {
                    *fuel = Some(remaining_fuel);
                }
                break InnerExit::BailAtCall {
                    meta: $meta_at_call,
                };
            }};
        }

        Ok(loop {
            let op = ops[ip];
            ip += 1;
            match op {
                RegOp::Block { meta, fuel: bf } => {
                    if FUEL {
                        let need = bf as u64;
                        if remaining_fuel < need {
                            *fuel = Some(remaining_fuel);
                            break InnerExit::Bail { meta };
                        }
                        remaining_fuel -= need;
                        cur_block_fuel = bf;
                    }
                }
                RegOp::CheckBlock { meta, fuel: bf } => {
                    if cancel.load(Ordering::Relaxed) {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        return Err(err(ErrorKind::ResourceLimit, "execution cancelled"));
                    }
                    if FUEL {
                        let need = bf as u64;
                        if remaining_fuel < need {
                            *fuel = Some(remaining_fuel);
                            break InnerExit::Bail { meta };
                        }
                        remaining_fuel -= need;
                        cur_block_fuel = bf;
                    }
                }
                RegOp::Mov { dst, src } => {
                    regs[dst as usize] = regs[src as usize];
                }
                RegOp::Const32 { dst, val } => {
                    regs[dst as usize] = val as u64;
                }
                RegOp::Const64 { dst, idx } => {
                    regs[dst as usize] = consts[idx as usize];
                }

                // ---- i32 3-address ALU ----
                RegOp::I32Eqz { dst, src } => {
                    regs[dst as usize] = u64::from(regs[src as usize] as u32 == 0);
                }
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
                RegOp::I32DivS { src_off, .. }
                | RegOp::I32DivU { src_off, .. }
                | RegOp::I32RemS { src_off, .. }
                | RegOp::I32RemU { src_off, .. }
                | RegOp::Unary { src_off, .. }
                | RegOp::Binary { src_off, .. } => {
                    if let Err(e) = exec_cold_scalar_alu(op, regs) {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        refund_on_trap!(src_off);
                        return Err(e);
                    }
                }
                RegOp::I32And { dst, a, b } => {
                    regs[dst as usize] =
                        ((regs[a as usize] as u32) & (regs[b as usize] as u32)) as u64;
                }
                RegOp::I32Or { dst, a, b } => {
                    regs[dst as usize] =
                        ((regs[a as usize] as u32) | (regs[b as usize] as u32)) as u64;
                }
                RegOp::I32Xor { dst, a, b } => {
                    regs[dst as usize] =
                        ((regs[a as usize] as u32) ^ (regs[b as usize] as u32)) as u64;
                }
                RegOp::I32Shl { dst, a, b } => {
                    regs[dst as usize] =
                        (regs[a as usize] as u32).wrapping_shl(regs[b as usize] as u32) as u64;
                }
                RegOp::I32ShrS { dst, a, b } => {
                    regs[dst as usize] = ((regs[a as usize] as i32)
                        .wrapping_shr(regs[b as usize] as u32))
                        as u32 as u64;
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

                // ---- i32 immediate superinstructions ----
                RegOp::I32AddImm { dst, src, imm } => {
                    regs[dst as usize] =
                        (regs[src as usize] as u32).wrapping_add(imm as u32) as u64;
                }
                RegOp::I32SubImm { dst, src, imm } => {
                    regs[dst as usize] =
                        (regs[src as usize] as u32).wrapping_sub(imm as u32) as u64;
                }
                RegOp::I32MulImm { dst, src, imm } => {
                    regs[dst as usize] =
                        (regs[src as usize] as u32).wrapping_mul(imm as u32) as u64;
                }
                RegOp::I32DivUConst { dst, src, cidx } => {
                    regs[dst as usize] = (((regs[src as usize] as u32 as u128)
                        * (consts[cidx as usize] as u128))
                        >> 64) as u64;
                }
                RegOp::I32RemUImm { dst, src, imm } => {
                    regs[dst as usize] = ((regs[src as usize] as u32) % imm) as u64;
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

                // ---- i64 3-address ALU & conversions ----
                RegOp::I64Add { dst, a, b } => {
                    regs[dst as usize] = regs[a as usize].wrapping_add(regs[b as usize]);
                }
                RegOp::I64Sub { dst, a, b } => {
                    regs[dst as usize] = regs[a as usize].wrapping_sub(regs[b as usize]);
                }
                RegOp::I64Mul { dst, a, b } => {
                    regs[dst as usize] = regs[a as usize].wrapping_mul(regs[b as usize]);
                }
                RegOp::I64And { dst, a, b } => {
                    regs[dst as usize] = regs[a as usize] & regs[b as usize];
                }
                RegOp::I64Or { dst, a, b } => {
                    regs[dst as usize] = regs[a as usize] | regs[b as usize];
                }
                RegOp::I64Xor { dst, a, b } => {
                    regs[dst as usize] = regs[a as usize] ^ regs[b as usize];
                }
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
                RegOp::I32WrapI64 { dst, src } => {
                    regs[dst as usize] = regs[src as usize] as u32 as u64;
                }
                RegOp::I64ExtendI32S { dst, src } => {
                    regs[dst as usize] = regs[src as usize] as u32 as i32 as i64 as u64;
                }

                // ---- f32 / f64 3-address ALU ----
                RegOp::F32Add { dst, a, b } => {
                    let r = f32::from_bits(regs[a as usize] as u32)
                        + f32::from_bits(regs[b as usize] as u32);
                    regs[dst as usize] = r.to_bits() as u64;
                }
                RegOp::F32Sub { dst, a, b } => {
                    let r = f32::from_bits(regs[a as usize] as u32)
                        - f32::from_bits(regs[b as usize] as u32);
                    regs[dst as usize] = r.to_bits() as u64;
                }
                RegOp::F32Mul { dst, a, b } => {
                    let r = f32::from_bits(regs[a as usize] as u32)
                        * f32::from_bits(regs[b as usize] as u32);
                    regs[dst as usize] = r.to_bits() as u64;
                }
                RegOp::F32Div { dst, a, b } => {
                    let r = f32::from_bits(regs[a as usize] as u32)
                        / f32::from_bits(regs[b as usize] as u32);
                    regs[dst as usize] = r.to_bits() as u64;
                }
                RegOp::F64Add { dst, a, b } => {
                    let r = f64::from_bits(regs[a as usize]) + f64::from_bits(regs[b as usize]);
                    regs[dst as usize] = r.to_bits();
                }
                RegOp::F64Sub { dst, a, b } => {
                    let r = f64::from_bits(regs[a as usize]) - f64::from_bits(regs[b as usize]);
                    regs[dst as usize] = r.to_bits();
                }
                RegOp::F64Mul { dst, a, b } => {
                    let r = f64::from_bits(regs[a as usize]) * f64::from_bits(regs[b as usize]);
                    regs[dst as usize] = r.to_bits();
                }
                RegOp::F64Div { dst, a, b } => {
                    let r = f64::from_bits(regs[a as usize]) / f64::from_bits(regs[b as usize]);
                    regs[dst as usize] = r.to_bits();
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
                    let r =
                        f64::from_bits(regs[src as usize]) + f64::from_bits(consts[cidx as usize]);
                    regs[dst as usize] = r.to_bits();
                }
                RegOp::F64SubConst { dst, src, cidx } => {
                    let r =
                        f64::from_bits(regs[src as usize]) - f64::from_bits(consts[cidx as usize]);
                    regs[dst as usize] = r.to_bits();
                }
                RegOp::F64MulConst { dst, src, cidx } => {
                    let r =
                        f64::from_bits(regs[src as usize]) * f64::from_bits(consts[cidx as usize]);
                    regs[dst as usize] = r.to_bits();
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

                // ---- Scalar globals (disjoint borrow!) ----
                RegOp::GlobalGet { dst, global } => {
                    let gh = inst_globals[global as usize];
                    let val = globals[gh.0.index].value;
                    regs[dst as usize] = value_to_bits(val).ok_or_else(|| trap("global type"))?;
                }
                RegOp::GlobalSet { src, global } => {
                    let gh = inst_globals[global as usize];
                    let slot = &mut globals[gh.0.index];
                    let v = valtype_to_value(slot.ty.value, regs[src as usize])
                        .ok_or_else(|| trap("global type"))?;
                    slot.value = v;
                }

                // ---- Fast memory-0 loads & stores (hoisted dense slice / cached 2-page slices!) ----
                RegOp::LoadI32 {
                    dst,
                    addr,
                    offset,
                    src_off,
                } => {
                    let raw = regs[addr as usize];
                    if let Some(arr) = fast_read_mem0::<4, DENSE>(
                        raw, offset, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
                    ) {
                        regs[dst as usize] = u32::from_le_bytes(arr) as u64;
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowLoad {
                            op: 0x28,
                            mem: 0,
                            offset: offset as u64,
                            raw,
                            dst,
                            kind: SlowLoadKind::Assign,
                            src_off,
                        };
                    }
                }
                RegOp::LoadI64 {
                    dst,
                    addr,
                    offset,
                    src_off,
                } => {
                    let raw = regs[addr as usize];
                    if let Some(arr) = fast_read_mem0::<8, DENSE>(
                        raw, offset, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
                    ) {
                        regs[dst as usize] = u64::from_le_bytes(arr);
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowLoad {
                            op: 0x29,
                            mem: 0,
                            offset: offset as u64,
                            raw,
                            dst,
                            kind: SlowLoadKind::Assign,
                            src_off,
                        };
                    }
                }
                RegOp::LoadI32U8 {
                    dst,
                    addr,
                    offset,
                    src_off,
                } => {
                    let raw = regs[addr as usize];
                    if let Some(b) = fast_read_u8_mem0::<DENSE>(
                        raw, offset, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
                    ) {
                        regs[dst as usize] = b as u64;
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowLoad {
                            op: 0x2d,
                            mem: 0,
                            offset: offset as u64,
                            raw,
                            dst,
                            kind: SlowLoadKind::Assign,
                            src_off,
                        };
                    }
                }
                RegOp::LoadI32U16 {
                    dst,
                    addr,
                    offset,
                    src_off,
                } => {
                    let raw = regs[addr as usize];
                    if let Some(arr) = fast_read_mem0::<2, DENSE>(
                        raw, offset, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
                    ) {
                        regs[dst as usize] = u16::from_le_bytes(arr) as u64;
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowLoad {
                            op: 0x2f,
                            mem: 0,
                            offset: offset as u64,
                            raw,
                            dst,
                            kind: SlowLoadKind::Assign,
                            src_off,
                        };
                    }
                }
                RegOp::LoadU8Add {
                    acc,
                    addr,
                    offset,
                    src_off,
                } => {
                    let raw = regs[addr as usize];
                    if let Some(b) = fast_read_u8_mem0::<DENSE>(
                        raw, offset, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
                    ) {
                        regs[acc as usize] =
                            (regs[acc as usize] as u32).wrapping_add(b as u32) as u64;
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowLoad {
                            op: 0x2d,
                            mem: 0,
                            offset: offset as u64,
                            raw,
                            dst: acc,
                            kind: SlowLoadKind::AddU32,
                            src_off,
                        };
                    }
                }
                RegOp::LoadI32Add {
                    acc,
                    addr,
                    offset,
                    src_off,
                } => {
                    let raw = regs[addr as usize];
                    if let Some(arr) = fast_read_mem0::<4, DENSE>(
                        raw, offset, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
                    ) {
                        let v = u32::from_le_bytes(arr);
                        regs[acc as usize] = (regs[acc as usize] as u32).wrapping_add(v) as u64;
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowLoad {
                            op: 0x28,
                            mem: 0,
                            offset: offset as u64,
                            raw,
                            dst: acc,
                            kind: SlowLoadKind::AddU32,
                            src_off,
                        };
                    }
                }
                RegOp::LoadF32Add {
                    acc,
                    addr,
                    offset,
                    src_off,
                } => {
                    let raw = regs[addr as usize];
                    if let Some(arr) = fast_read_mem0::<4, DENSE>(
                        raw, offset, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
                    ) {
                        let v = f32::from_bits(u32::from_le_bytes(arr));
                        let cur = f32::from_bits(regs[acc as usize] as u32);
                        regs[acc as usize] = (cur + v).to_bits() as u64;
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowLoad {
                            op: 0x2a,
                            mem: 0,
                            offset: offset as u64,
                            raw,
                            dst: acc,
                            kind: SlowLoadKind::AddF32,
                            src_off,
                        };
                    }
                }
                RegOp::LoadF64Add {
                    acc,
                    addr,
                    offset,
                    src_off,
                } => {
                    let raw = regs[addr as usize];
                    if let Some(arr) = fast_read_mem0::<8, DENSE>(
                        raw, offset, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
                    ) {
                        let v = f64::from_bits(u64::from_le_bytes(arr));
                        let cur = f64::from_bits(regs[acc as usize]);
                        regs[acc as usize] = (cur + v).to_bits();
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowLoad {
                            op: 0x2b,
                            mem: 0,
                            offset: offset as u64,
                            raw,
                            dst: acc,
                            kind: SlowLoadKind::AddF64,
                            src_off,
                        };
                    }
                }
                RegOp::LoadI32Shl2AddAcc {
                    acc,
                    base,
                    idx,
                    offset,
                    src_off,
                } => {
                    let raw32 = (regs[base as usize] as u32)
                        .wrapping_add((regs[idx as usize] as u32).wrapping_shl(2));
                    if let Some(arr) = fast_read_m32::<4, DENSE>(
                        raw32, offset, p0_base, p0_slice, p1_base, p1_slice,
                    ) {
                        let v = u32::from_le_bytes(arr);
                        regs[acc as usize] = (regs[acc as usize] as u32).wrapping_add(v) as u64;
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowLoad {
                            op: 0x28,
                            mem: 0,
                            offset: offset as u64,
                            raw: raw32 as u64,
                            dst: acc,
                            kind: SlowLoadKind::AddU32,
                            src_off,
                        };
                    }
                }
                RegOp::LoadF64Shl3AddAcc {
                    acc,
                    base,
                    idx,
                    offset,
                    src_off,
                } => {
                    let raw32 = (regs[base as usize] as u32)
                        .wrapping_add((regs[idx as usize] as u32).wrapping_shl(3));
                    if let Some(arr) = fast_read_m32::<8, DENSE>(
                        raw32, offset, p0_base, p0_slice, p1_base, p1_slice,
                    ) {
                        let v = f64::from_bits(u64::from_le_bytes(arr));
                        let cur = f64::from_bits(regs[acc as usize]);
                        regs[acc as usize] = (cur + v).to_bits();
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowLoad {
                            op: 0x2b,
                            mem: 0,
                            offset: offset as u64,
                            raw: raw32 as u64,
                            dst: acc,
                            kind: SlowLoadKind::AddF64,
                            src_off,
                        };
                    }
                }
                RegOp::LoadI32AddAddr {
                    dst,
                    a,
                    b,
                    offset,
                    src_off,
                } => {
                    let raw32 = (regs[a as usize] as u32).wrapping_add(regs[b as usize] as u32);
                    if let Some(arr) = fast_read_m32::<4, DENSE>(
                        raw32, offset, p0_base, p0_slice, p1_base, p1_slice,
                    ) {
                        regs[dst as usize] = u32::from_le_bytes(arr) as u64;
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowLoad {
                            op: 0x28,
                            mem: 0,
                            offset: offset as u64,
                            raw: raw32 as u64,
                            dst,
                            kind: SlowLoadKind::Assign,
                            src_off,
                        };
                    }
                }
                RegOp::LoadI64AddAddr {
                    dst,
                    a,
                    b,
                    offset,
                    src_off,
                } => {
                    let raw32 = (regs[a as usize] as u32).wrapping_add(regs[b as usize] as u32);
                    if let Some(arr) = fast_read_m32::<8, DENSE>(
                        raw32, offset, p0_base, p0_slice, p1_base, p1_slice,
                    ) {
                        regs[dst as usize] = u64::from_le_bytes(arr);
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowLoad {
                            op: 0x29,
                            mem: 0,
                            offset: offset as u64,
                            raw: raw32 as u64,
                            dst,
                            kind: SlowLoadKind::Assign,
                            src_off,
                        };
                    }
                }
                RegOp::LoadI32Shl2 {
                    dst,
                    idx,
                    offset,
                    src_off,
                } => {
                    let raw32 = (regs[idx as usize] as u32).wrapping_shl(2);
                    if let Some(arr) = fast_read_m32::<4, DENSE>(
                        raw32, offset, p0_base, p0_slice, p1_base, p1_slice,
                    ) {
                        regs[dst as usize] = u32::from_le_bytes(arr) as u64;
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowLoad {
                            op: 0x28,
                            mem: 0,
                            offset: offset as u64,
                            raw: raw32 as u64,
                            dst,
                            kind: SlowLoadKind::Assign,
                            src_off,
                        };
                    }
                }
                RegOp::LoadI32Shl2Add {
                    dst,
                    base,
                    idx,
                    offset,
                    src_off,
                } => {
                    let raw32 = (regs[base as usize] as u32)
                        .wrapping_add((regs[idx as usize] as u32).wrapping_shl(2));
                    if let Some(arr) = fast_read_m32::<4, DENSE>(
                        raw32, offset, p0_base, p0_slice, p1_base, p1_slice,
                    ) {
                        regs[dst as usize] = u32::from_le_bytes(arr) as u64;
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowLoad {
                            op: 0x28,
                            mem: 0,
                            offset: offset as u64,
                            raw: raw32 as u64,
                            dst,
                            kind: SlowLoadKind::Assign,
                            src_off,
                        };
                    }
                }
                RegOp::LoadI64Shl3Add {
                    dst,
                    base,
                    idx,
                    offset,
                    src_off,
                } => {
                    let raw32 = (regs[base as usize] as u32)
                        .wrapping_add((regs[idx as usize] as u32).wrapping_shl(3));
                    if let Some(arr) = fast_read_m32::<8, DENSE>(
                        raw32, offset, p0_base, p0_slice, p1_base, p1_slice,
                    ) {
                        regs[dst as usize] = u64::from_le_bytes(arr);
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowLoad {
                            op: 0x29,
                            mem: 0,
                            offset: offset as u64,
                            raw: raw32 as u64,
                            dst,
                            kind: SlowLoadKind::Assign,
                            src_off,
                        };
                    }
                }
                RegOp::LoadU8AddAddr {
                    dst,
                    a,
                    b,
                    offset,
                    src_off,
                } => {
                    let raw32 = (regs[a as usize] as u32).wrapping_add(regs[b as usize] as u32);
                    if let Some(byte) = fast_read_u8_m32::<DENSE>(
                        raw32, offset, p0_base, p0_slice, p1_base, p1_slice,
                    ) {
                        regs[dst as usize] = byte as u64;
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowLoad {
                            op: 0x2d,
                            mem: 0,
                            offset: offset as u64,
                            raw: raw32 as u64,
                            dst,
                            kind: SlowLoadKind::Assign,
                            src_off,
                        };
                    }
                }
                RegOp::LoadI32AddImm {
                    dst,
                    addr,
                    imm,
                    src_off,
                } => {
                    let raw32 = (regs[addr as usize] as u32).wrapping_add(imm);
                    if let Some(arr) =
                        fast_read_m32::<4, DENSE>(raw32, 0, p0_base, p0_slice, p1_base, p1_slice)
                    {
                        regs[dst as usize] = u32::from_le_bytes(arr) as u64;
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowLoad {
                            op: 0x28,
                            mem: 0,
                            offset: 0,
                            raw: raw32 as u64,
                            dst,
                            kind: SlowLoadKind::Assign,
                            src_off,
                        };
                    }
                }
                RegOp::LoadU8AddImm {
                    dst,
                    addr,
                    imm,
                    src_off,
                } => {
                    let raw32 = (regs[addr as usize] as u32).wrapping_add(imm);
                    if let Some(byte) =
                        fast_read_u8_m32::<DENSE>(raw32, 0, p0_base, p0_slice, p1_base, p1_slice)
                    {
                        regs[dst as usize] = byte as u64;
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowLoad {
                            op: 0x2d,
                            mem: 0,
                            offset: 0,
                            raw: raw32 as u64,
                            dst,
                            kind: SlowLoadKind::Assign,
                            src_off,
                        };
                    }
                }
                RegOp::LoadU8AddImmAcc {
                    acc,
                    addr,
                    imm,
                    src_off,
                } => {
                    let raw32 = (regs[addr as usize] as u32).wrapping_add(imm);
                    if let Some(byte) =
                        fast_read_u8_m32::<DENSE>(raw32, 0, p0_base, p0_slice, p1_base, p1_slice)
                    {
                        regs[acc as usize] =
                            (regs[acc as usize] as u32).wrapping_add(byte as u32) as u64;
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowLoad {
                            op: 0x2d,
                            mem: 0,
                            offset: 0,
                            raw: raw32 as u64,
                            dst: acc,
                            kind: SlowLoadKind::AddU32,
                            src_off,
                        };
                    }
                }
                RegOp::StoreI32 {
                    addr,
                    val,
                    offset,
                    src_off,
                } => {
                    let raw = regs[addr as usize];
                    let v = regs[val as usize];
                    if fast_write_mem0::<4, DENSE>(
                        raw,
                        offset,
                        (v as u32).to_le_bytes(),
                        mem0_64,
                        p0_base,
                        p0_slice,
                        p1_base,
                        p1_slice,
                    ) {
                        // committed
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowStore {
                            op: 0x36,
                            mem: 0,
                            offset: offset as u64,
                            raw,
                            val: v,
                            src_off,
                        };
                    }
                }
                RegOp::StoreI64 {
                    addr,
                    val,
                    offset,
                    src_off,
                } => {
                    let raw = regs[addr as usize];
                    let v = regs[val as usize];
                    if fast_write_mem0::<8, DENSE>(
                        raw,
                        offset,
                        v.to_le_bytes(),
                        mem0_64,
                        p0_base,
                        p0_slice,
                        p1_base,
                        p1_slice,
                    ) {
                        // committed
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowStore {
                            op: 0x37,
                            mem: 0,
                            offset: offset as u64,
                            raw,
                            val: v,
                            src_off,
                        };
                    }
                }
                RegOp::StoreI32_8 {
                    addr,
                    val,
                    offset,
                    src_off,
                } => {
                    let raw = regs[addr as usize];
                    let v = regs[val as usize];
                    if fast_write_u8_mem0::<DENSE>(
                        raw, offset, v as u8, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
                    ) {
                        // committed
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowStore {
                            op: 0x3a,
                            mem: 0,
                            offset: offset as u64,
                            raw,
                            val: v,
                            src_off,
                        };
                    }
                }
                RegOp::StoreI32_16 {
                    addr,
                    val,
                    offset,
                    src_off,
                } => {
                    let raw = regs[addr as usize];
                    let v = regs[val as usize];
                    if fast_write_mem0::<2, DENSE>(
                        raw,
                        offset,
                        (v as u16).to_le_bytes(),
                        mem0_64,
                        p0_base,
                        p0_slice,
                        p1_base,
                        p1_slice,
                    ) {
                        // committed
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowStore {
                            op: 0x3b,
                            mem: 0,
                            offset: offset as u64,
                            raw,
                            val: v,
                            src_off,
                        };
                    }
                }
                RegOp::StoreI32Imm {
                    addr,
                    val,
                    offset,
                    src_off,
                } => {
                    let raw = regs[addr as usize];
                    if fast_write_mem0::<4, DENSE>(
                        raw,
                        u32::from(offset),
                        val.to_le_bytes(),
                        mem0_64,
                        p0_base,
                        p0_slice,
                        p1_base,
                        p1_slice,
                    ) {
                        // committed
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowStore {
                            op: 0x36,
                            mem: 0,
                            offset: u64::from(offset),
                            raw,
                            val: u64::from(val),
                            src_off,
                        };
                    }
                }
                RegOp::StoreI32_8Imm {
                    addr,
                    val,
                    offset,
                    src_off,
                } => {
                    let raw = regs[addr as usize];
                    if fast_write_u8_mem0::<DENSE>(
                        raw, offset, val, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
                    ) {
                        // committed
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowStore {
                            op: 0x3a,
                            mem: 0,
                            offset: offset as u64,
                            raw,
                            val: u64::from(val),
                            src_off,
                        };
                    }
                }
                RegOp::StoreI32AddImm {
                    addr,
                    val,
                    imm,
                    src_off,
                } => {
                    let raw32 = (regs[addr as usize] as u32).wrapping_add(imm);
                    let v = regs[val as usize];
                    if fast_write_m32::<4, DENSE>(
                        raw32,
                        0,
                        (v as u32).to_le_bytes(),
                        p0_base,
                        p0_slice,
                        p1_base,
                        p1_slice,
                    ) {
                        // committed
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowStore {
                            op: 0x36,
                            mem: 0,
                            offset: 0,
                            raw: raw32 as u64,
                            val: v,
                            src_off,
                        };
                    }
                }
                RegOp::StoreI32_8AddImm {
                    addr,
                    val,
                    imm,
                    src_off,
                } => {
                    let raw32 = (regs[addr as usize] as u32).wrapping_add(imm);
                    let v = regs[val as usize];
                    if fast_write_u8_m32::<DENSE>(
                        raw32, 0, v as u8, p0_base, p0_slice, p1_base, p1_slice,
                    ) {
                        // committed
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowStore {
                            op: 0x3a,
                            mem: 0,
                            offset: 0,
                            raw: raw32 as u64,
                            val: v,
                            src_off,
                        };
                    }
                }
                RegOp::StoreI32Shl2 {
                    idx,
                    val,
                    offset,
                    src_off,
                } => {
                    let raw32 = (regs[idx as usize] as u32).wrapping_shl(2);
                    let v = regs[val as usize];
                    if fast_write_m32::<4, DENSE>(
                        raw32,
                        offset,
                        (v as u32).to_le_bytes(),
                        p0_base,
                        p0_slice,
                        p1_base,
                        p1_slice,
                    ) {
                        // committed
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowStore {
                            op: 0x36,
                            mem: 0,
                            offset: offset as u64,
                            raw: raw32 as u64,
                            val: v,
                            src_off,
                        };
                    }
                }
                RegOp::StoreI32Shl2Add {
                    base,
                    idx,
                    val,
                    offset,
                    src_off,
                } => {
                    let raw32 = (regs[base as usize] as u32)
                        .wrapping_add((regs[idx as usize] as u32).wrapping_shl(2));
                    let v = regs[val as usize];
                    if fast_write_m32::<4, DENSE>(
                        raw32,
                        offset,
                        (v as u32).to_le_bytes(),
                        p0_base,
                        p0_slice,
                        p1_base,
                        p1_slice,
                    ) {
                        // committed
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowStore {
                            op: 0x36,
                            mem: 0,
                            offset: offset as u64,
                            raw: raw32 as u64,
                            val: v,
                            src_off,
                        };
                    }
                }
                RegOp::StoreI64Shl3Add {
                    base,
                    idx,
                    val,
                    offset,
                    src_off,
                } => {
                    let raw32 = (regs[base as usize] as u32)
                        .wrapping_add((regs[idx as usize] as u32).wrapping_shl(3));
                    let v = regs[val as usize];
                    if fast_write_m32::<8, DENSE>(
                        raw32,
                        offset,
                        v.to_le_bytes(),
                        p0_base,
                        p0_slice,
                        p1_base,
                        p1_slice,
                    ) {
                        // committed
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowStore {
                            op: 0x37,
                            mem: 0,
                            offset: offset as u64,
                            raw: raw32 as u64,
                            val: v,
                            src_off,
                        };
                    }
                }
                RegOp::MemGen {
                    op: mop,
                    addr,
                    val,
                    arg_idx,
                    src_off,
                } => {
                    let arg = cur_func.mem_args[arg_idx as usize];
                    let raw = regs[addr as usize];
                    if !fast_exec_mem_gen::<DENSE>(
                        mop,
                        arg.memory,
                        arg.offset,
                        raw,
                        val,
                        regs,
                        mem0_64,
                        cur_mem0,
                        mem0_split_idx,
                        p0_slice,
                        mems_before,
                        mems_after,
                        inst_mems,
                        store_id,
                    ) {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        if mop >= 0x36 {
                            break InnerExit::SlowStore {
                                op: mop,
                                mem: arg.memory,
                                offset: arg.offset,
                                raw,
                                val: regs[val as usize],
                                src_off,
                            };
                        } else {
                            break InnerExit::SlowLoad {
                                op: mop,
                                mem: arg.memory,
                                offset: arg.offset,
                                raw,
                                dst: val,
                                kind: SlowLoadKind::Assign,
                                src_off,
                            };
                        }
                    }
                }
                RegOp::MemSize { .. }
                | RegOp::MemGrow { .. }
                | RegOp::MemCopy0 { .. }
                | RegOp::MemFill0 { .. }
                | RegOp::MemBulkGen { .. }
                | RegOp::TableSize { .. } => {
                    if let Some(cold_exit) = exec_cold_mem_bulk::<DENSE>(
                        op,
                        cur_func,
                        regs,
                        p0_base,
                        p0_slice,
                        p1_base,
                        p1_slice,
                        #[cfg(test)]
                        has_bulk_cancel_hook,
                    ) {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break cold_exit;
                    }
                }

                // ---- Superinstructions: compare + branch & counted loop ----
                RegOp::I32CmpBrIf { cmp, a, b, target } => {
                    if eval_i32_cmp(cmp, regs[a as usize] as u32, regs[b as usize] as u32) {
                        ip = target as usize;
                    }
                }
                RegOp::I32CmpImmBrIf {
                    cmp,
                    a,
                    imm,
                    target,
                } => {
                    if eval_i32_cmp(cmp, regs[a as usize] as u32, imm as u32) {
                        ip = target as usize;
                    }
                }
                RegOp::I64CmpBrIf { cmp, a, b, target } => {
                    if eval_i64_cmp(cmp, regs[a as usize], regs[b as usize]) {
                        ip = target as usize;
                    }
                }
                RegOp::I32IncLtUBrIf {
                    reg,
                    limit,
                    step,
                    target,
                } => {
                    let next = (regs[reg as usize] as u32).wrapping_add(step as i32 as u32);
                    regs[reg as usize] = next as u64;
                    if next < regs[limit as usize] as u32 {
                        ip = target as usize;
                    }
                }
                RegOp::I32IncLtSBrIf {
                    reg,
                    limit,
                    step,
                    target,
                } => {
                    let next = (regs[reg as usize] as i32).wrapping_add(i32::from(step));
                    regs[reg as usize] = next as u32 as u64;
                    if next < regs[limit as usize] as i32 {
                        ip = target as usize;
                    }
                }
                RegOp::I32IncNeBrIf {
                    reg,
                    limit,
                    step,
                    target,
                } => {
                    let next = (regs[reg as usize] as u32).wrapping_add(step as i32 as u32);
                    regs[reg as usize] = next as u64;
                    if next != regs[limit as usize] as u32 {
                        ip = target as usize;
                    }
                }
                RegOp::I32IncBrIfNonZero { reg, step, target } => {
                    let next = (regs[reg as usize] as u32).wrapping_add(step as u32);
                    regs[reg as usize] = next as u64;
                    if next != 0 {
                        ip = target as usize;
                    }
                }
                RegOp::I32IncCmpImmBrIf {
                    cmp,
                    step,
                    reg,
                    imm,
                    target,
                } => {
                    let next = (regs[reg as usize] as u32).wrapping_add(i32::from(step) as u32);
                    regs[reg as usize] = next as u64;
                    let rhs = match cmp {
                        2 | 4 | 6 | 8 => i32::from(imm as i16) as u32,
                        _ => u32::from(imm),
                    };
                    if eval_i32_cmp(cmp, next, rhs) {
                        ip = target as usize;
                    }
                }
                RegOp::I32AddImmJump { reg, imm, target } => {
                    regs[reg as usize] =
                        (regs[reg as usize] as u32).wrapping_add(imm as u32) as u64;
                    ip = target as usize;
                }

                // ---- Control flow ----
                RegOp::Jump { target } => {
                    ip = target as usize;
                }
                RegOp::BrIf { cond, target } => {
                    if regs[cond as usize] as u32 != 0 {
                        ip = target as usize;
                    }
                }
                RegOp::BrIfZero { cond, target } => {
                    if regs[cond as usize] as u32 == 0 {
                        ip = target as usize;
                    }
                }
                RegOp::BrIfNull { r, target } => {
                    if matches!(refs[r as usize], RefValue::Null(_)) {
                        ip = target as usize;
                    }
                }
                RegOp::BrIfNonNull { r, target } => {
                    if !matches!(refs[r as usize], RefValue::Null(_)) {
                        ip = target as usize;
                    }
                }
                RegOp::BrTable {
                    selector,
                    table_idx,
                } => {
                    let which = regs[selector as usize] as u32 as usize;
                    let r = cur_func.table_ranges[table_idx as usize].clone();
                    let targets = &cur_func.table_targets[r.start as usize..r.end as usize];
                    let t = targets
                        .get(which)
                        .copied()
                        .unwrap_or_else(|| *targets.last().unwrap());
                    ip = t as usize;
                }
                RegOp::MoveRange {
                    dst_base,
                    src_base,
                    count,
                } => {
                    let s = src_base as usize;
                    let d = dst_base as usize;
                    let c = count as usize;
                    regs.copy_within(s..s + c, d);
                }
                RegOp::Call { call_idx, src_off } => {
                    let site = cur_func.call_sites[call_idx as usize];
                    let callee_handle = inst_funcs[site.func_idx as usize];
                    inline_call_target!(
                        callee_handle,
                        site.arg_base,
                        site.arg_slots,
                        site.arg_ref_base,
                        site.arg_ref_slots,
                        site.logical_arg_start,
                        site.meta_at_call,
                        site.meta_after_call,
                        src_off
                    );
                }
                RegOp::CallIndirect { call_idx, src_off } => {
                    let site = cur_func.call_indirect_sites[call_idx as usize];
                    let callee_handle = match resolve_indirect_callee(
                        site,
                        regs,
                        inst_tabs,
                        tabs,
                        funcs,
                        inst_canonical,
                        canonical_lock,
                        max_type_work,
                        store_id,
                    ) {
                        Ok(h) => h,
                        Err(e) => {
                            if FUEL {
                                *fuel = Some(remaining_fuel);
                            }
                            refund_on_trap!(src_off);
                            return Err(e);
                        }
                    };
                    inline_call_target!(
                        callee_handle,
                        site.arg_base,
                        site.arg_slots,
                        site.arg_ref_base,
                        site.arg_ref_slots,
                        site.logical_arg_start,
                        site.meta_at_call,
                        site.meta_after_call,
                        src_off
                    );
                }
                RegOp::ReturnCall { call_idx, src_off } => {
                    let site = cur_func.call_sites[call_idx as usize];
                    let callee_handle = inst_funcs[site.func_idx as usize];
                    inline_tail_call_target!(
                        callee_handle,
                        site.arg_base,
                        site.arg_slots,
                        site.arg_ref_base,
                        site.arg_ref_slots,
                        site.meta_at_call,
                        src_off
                    );
                }
                RegOp::ReturnCallIndirect { call_idx, src_off } => {
                    let site = cur_func.call_indirect_sites[call_idx as usize];
                    let callee_handle = match resolve_indirect_callee(
                        site,
                        regs,
                        inst_tabs,
                        tabs,
                        funcs,
                        inst_canonical,
                        canonical_lock,
                        max_type_work,
                        store_id,
                    ) {
                        Ok(h) => h,
                        Err(e) => {
                            if FUEL {
                                *fuel = Some(remaining_fuel);
                            }
                            refund_on_trap!(src_off);
                            return Err(e);
                        }
                    };
                    inline_tail_call_target!(
                        callee_handle,
                        site.arg_base,
                        site.arg_slots,
                        site.arg_ref_base,
                        site.arg_ref_slots,
                        site.meta_at_call,
                        src_off
                    );
                }
                RegOp::CallRef { call_idx, src_off } => {
                    let site = cur_func.call_ref_sites[call_idx as usize];
                    let callee_handle = match resolve_ref_callee(
                        site,
                        refs,
                        funcs,
                        inst_canonical,
                        canonical_lock,
                        max_type_work,
                        store_id,
                    ) {
                        Ok(h) => h,
                        Err(e) => {
                            if FUEL {
                                *fuel = Some(remaining_fuel);
                            }
                            refund_on_trap!(src_off);
                            return Err(e);
                        }
                    };
                    inline_call_target!(
                        callee_handle,
                        site.arg_base,
                        site.arg_slots,
                        site.arg_ref_base,
                        site.arg_ref_slots,
                        site.logical_arg_start,
                        site.meta_at_call,
                        site.meta_after_call,
                        src_off
                    );
                }
                RegOp::ReturnCallRef { call_idx, src_off } => {
                    let site = cur_func.call_ref_sites[call_idx as usize];
                    let callee_handle = match resolve_ref_callee(
                        site,
                        refs,
                        funcs,
                        inst_canonical,
                        canonical_lock,
                        max_type_work,
                        store_id,
                    ) {
                        Ok(h) => h,
                        Err(e) => {
                            if FUEL {
                                *fuel = Some(remaining_fuel);
                            }
                            refund_on_trap!(src_off);
                            return Err(e);
                        }
                    };
                    inline_tail_call_target!(
                        callee_handle,
                        site.arg_base,
                        site.arg_slots,
                        site.arg_ref_base,
                        site.arg_ref_slots,
                        site.meta_at_call,
                        src_off
                    );
                }
                RegOp::WideArith { .. } => {
                    exec_cold_scalar_alu(op, regs)?;
                }
                // ---- Hot unboxed v128 SIMD directly on `[u64; 2]` pairs in `regs` ----
                RegOp::MovV128 { dst, src } => {
                    let words = read_v128_words(regs, src);
                    write_v128_words(regs, dst, words);
                }
                RegOp::ConstV128 { dst, idx } => {
                    write_v128_words(regs, dst, cur_func.v128_consts[idx as usize]);
                }
                RegOp::SelectV128 { dst, a, b, cond } => {
                    let s = if regs[cond as usize] as u32 != 0 {
                        a
                    } else {
                        b
                    };
                    let words = read_v128_words(regs, s);
                    write_v128_words(regs, dst, words);
                }
                RegOp::LoadV128 {
                    dst,
                    addr,
                    offset,
                    src_off,
                } => {
                    let raw = regs[addr as usize];
                    if let Some(arr) = fast_read_mem0::<16, DENSE>(
                        raw, offset, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
                    ) {
                        write_v128(regs, dst, arr);
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowSimdMem {
                            op: 0xfd00,
                            mem: 0,
                            offset: offset as u64,
                            raw,
                            dst,
                            in_vec: [0u8; 16],
                            lane: 0,
                            src_off,
                        };
                    }
                }
                RegOp::LoadV128Kind {
                    kind,
                    src_off,
                    dst,
                    addr,
                    offset,
                } => {
                    let raw = regs[addr as usize];
                    if !fast_load_v128_kind_mem0::<DENSE>(
                        kind, raw, offset, dst, regs, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
                    ) {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowSimdMem {
                            op: LOAD_V128_KIND_OPS[kind as usize],
                            mem: 0,
                            offset: offset as u64,
                            raw,
                            dst,
                            in_vec: [0u8; 16],
                            lane: 0,
                            src_off,
                        };
                    }
                }
                RegOp::LoadV128Lane {
                    kind_lane,
                    src_off,
                    dst,
                    addr,
                    src_vec,
                    offset,
                } => {
                    let raw = regs[addr as usize];
                    if !fast_load_v128_lane_mem0::<DENSE>(
                        kind_lane,
                        raw,
                        u32::from(offset),
                        dst,
                        src_vec,
                        regs,
                        mem0_64,
                        p0_base,
                        p0_slice,
                        p1_base,
                        p1_slice,
                    ) {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        let wkind = kind_lane >> 4;
                        let lane = kind_lane & 0x0f;
                        break InnerExit::SlowSimdMem {
                            op: 0xfd54 + u16::from(wkind),
                            mem: 0,
                            offset: u64::from(offset),
                            raw,
                            dst,
                            in_vec: read_v128(regs, src_vec),
                            lane,
                            src_off,
                        };
                    }
                }
                RegOp::StoreV128 {
                    addr,
                    val,
                    offset,
                    src_off,
                } => {
                    let raw = regs[addr as usize];
                    let data = read_v128(regs, val);
                    if fast_write_mem0::<16, DENSE>(
                        raw, offset, data, mem0_64, p0_base, p0_slice, p1_base, p1_slice,
                    ) {
                        // committed
                    } else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        break InnerExit::SlowSimdMem {
                            op: 0xfd0b,
                            mem: 0,
                            offset: offset as u64,
                            raw,
                            dst: val,
                            in_vec: data,
                            lane: 0,
                            src_off,
                        };
                    }
                }
                RegOp::StoreV128Lane {
                    kind_lane,
                    src_off,
                    addr,
                    src_vec,
                    offset,
                } => {
                    let raw = regs[addr as usize];
                    if !fast_store_v128_lane_mem0::<DENSE>(
                        kind_lane, raw, offset, src_vec, regs, mem0_64, p0_base, p0_slice, p1_base,
                        p1_slice,
                    ) {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        let wkind = kind_lane >> 4;
                        let lane = kind_lane & 0x0f;
                        break InnerExit::SlowSimdMem {
                            op: 0xfd58 + u16::from(wkind),
                            mem: 0,
                            offset: offset as u64,
                            raw,
                            dst: src_vec,
                            in_vec: read_v128(regs, src_vec),
                            lane,
                            src_off,
                        };
                    }
                }
                RegOp::SimdMemGen {
                    op: mop,
                    addr,
                    val,
                    arg_idx,
                    src_off,
                } => {
                    let arg = cur_func.simd_mem_args[arg_idx as usize];
                    let raw = regs[addr as usize];
                    if !fast_exec_simd_mem_gen::<DENSE>(
                        mop,
                        arg.memory,
                        arg.offset,
                        raw,
                        val,
                        arg.src_vec,
                        arg.lane,
                        regs,
                        mem0_64,
                        cur_mem0,
                        mem0_split_idx,
                        p0_slice,
                        mems_before,
                        mems_after,
                        inst_mems,
                        store_id,
                    ) {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        let sub = mop & 0xff;
                        let in_vec = if sub == 11 || (0x54..=0x5b).contains(&sub) {
                            read_v128(regs, arg.src_vec)
                        } else {
                            [0u8; 16]
                        };
                        break InnerExit::SlowSimdMem {
                            op: mop,
                            mem: arg.memory,
                            offset: arg.offset,
                            raw,
                            dst: val,
                            in_vec,
                            lane: arg.lane,
                            src_off,
                        };
                    }
                }
                RegOp::SimdShuffle {
                    dst,
                    a,
                    b,
                    mask_idx,
                } => {
                    let [alo, ahi] = read_v128_words(regs, a);
                    let [blo, bhi] = read_v128_words(regs, b);
                    let mut src = [0u8; 32];
                    src[0..8].copy_from_slice(&alo.to_le_bytes());
                    src[8..16].copy_from_slice(&ahi.to_le_bytes());
                    src[16..24].copy_from_slice(&blo.to_le_bytes());
                    src[24..32].copy_from_slice(&bhi.to_le_bytes());
                    let ix = &cur_func.simd_masks[mask_idx as usize];
                    let mut out = [0u8; 16];
                    for i in 0..16 {
                        out[i] = src[(ix[i] & 31) as usize];
                    }
                    write_v128(regs, dst, out);
                }
                RegOp::V128Splat8 { dst, src } => {
                    let w = u64::from_le_bytes([regs[src as usize] as u8; 8]);
                    write_v128_words(regs, dst, [w, w]);
                }
                RegOp::V128Splat16 { dst, src } => {
                    let v = u64::from(regs[src as usize] as u16);
                    let w = v | (v << 16) | (v << 32) | (v << 48);
                    write_v128_words(regs, dst, [w, w]);
                }
                RegOp::V128Splat32 { dst, src } => {
                    let x = regs[src as usize] as u32 as u64;
                    let w = x | (x << 32);
                    write_v128_words(regs, dst, [w, w]);
                }
                RegOp::V128Splat64 { dst, src } => {
                    let w = regs[src as usize];
                    write_v128_words(regs, dst, [w, w]);
                }
                RegOp::V128Not { dst, src } => {
                    let [lo, hi] = read_v128_words(regs, src);
                    write_v128_words(regs, dst, [!lo, !hi]);
                }
                RegOp::V128And { dst, a, b } => {
                    let [alo, ahi] = read_v128_words(regs, a);
                    let [blo, bhi] = read_v128_words(regs, b);
                    write_v128_words(regs, dst, [alo & blo, ahi & bhi]);
                }
                RegOp::V128AndNot { dst, a, b } => {
                    let [alo, ahi] = read_v128_words(regs, a);
                    let [blo, bhi] = read_v128_words(regs, b);
                    write_v128_words(regs, dst, [alo & !blo, ahi & !bhi]);
                }
                RegOp::V128Or { dst, a, b } => {
                    let [alo, ahi] = read_v128_words(regs, a);
                    let [blo, bhi] = read_v128_words(regs, b);
                    write_v128_words(regs, dst, [alo | blo, ahi | bhi]);
                }
                RegOp::V128Xor { dst, a, b } => {
                    let [alo, ahi] = read_v128_words(regs, a);
                    let [blo, bhi] = read_v128_words(regs, b);
                    write_v128_words(regs, dst, [alo ^ blo, ahi ^ bhi]);
                }
                RegOp::V128Bitselect { dst, a, b, c } => {
                    let [alo, ahi] = read_v128_words(regs, a);
                    let [blo, bhi] = read_v128_words(regs, b);
                    let [clo, chi] = read_v128_words(regs, c);
                    write_v128_words(
                        regs,
                        dst,
                        [(alo & clo) | (blo & !clo), (ahi & chi) | (bhi & !chi)],
                    );
                }
                RegOp::V128AnyTrue { dst, src } => {
                    let [lo, hi] = read_v128_words(regs, src);
                    regs[dst as usize] = u64::from((lo | hi) != 0);
                }
                RegOp::I8x16Bitmask { dst, src } => {
                    let [lo, hi] = read_v128_words(regs, src);
                    regs[dst as usize] = swar_bitmask_u8x8(lo) | (swar_bitmask_u8x8(hi) << 8);
                }
                RegOp::I32x4Bitmask { dst, src } => {
                    let [lo, hi] = read_v128_words(regs, src);
                    regs[dst as usize] =
                        ((lo >> 31) & 1) | ((lo >> 62) & 2) | ((hi >> 29) & 4) | ((hi >> 60) & 8);
                }
                RegOp::SimdExtract32 { dst, src, lane } => {
                    let word = regs[src as usize + (lane as usize >> 1)];
                    regs[dst as usize] = u64::from((word >> ((lane & 1) * 32)) as u32);
                }
                RegOp::I8x16Add { dst, a, b } => {
                    let [alo, ahi] = read_v128_words(regs, a);
                    let [blo, bhi] = read_v128_words(regs, b);
                    write_v128_words(
                        regs,
                        dst,
                        [swar_add_u8x8(alo, blo), swar_add_u8x8(ahi, bhi)],
                    );
                }
                RegOp::I8x16Sub { dst, a, b } => {
                    let [alo, ahi] = read_v128_words(regs, a);
                    let [blo, bhi] = read_v128_words(regs, b);
                    write_v128_words(
                        regs,
                        dst,
                        [swar_sub_u8x8(alo, blo), swar_sub_u8x8(ahi, bhi)],
                    );
                }
                RegOp::I16x8Add { dst, a, b } => {
                    let [alo, ahi] = read_v128_words(regs, a);
                    let [blo, bhi] = read_v128_words(regs, b);
                    write_v128_words(
                        regs,
                        dst,
                        [swar_add_u16x4(alo, blo), swar_add_u16x4(ahi, bhi)],
                    );
                }
                RegOp::I16x8Sub { dst, a, b } => {
                    let [alo, ahi] = read_v128_words(regs, a);
                    let [blo, bhi] = read_v128_words(regs, b);
                    write_v128_words(
                        regs,
                        dst,
                        [swar_sub_u16x4(alo, blo), swar_sub_u16x4(ahi, bhi)],
                    );
                }
                RegOp::I16x8Mul { dst, a, b } => {
                    let va = read_u16x8(regs, a);
                    let vb = read_u16x8(regs, b);
                    write_u16x8(
                        regs,
                        dst,
                        [
                            va[0].wrapping_mul(vb[0]),
                            va[1].wrapping_mul(vb[1]),
                            va[2].wrapping_mul(vb[2]),
                            va[3].wrapping_mul(vb[3]),
                            va[4].wrapping_mul(vb[4]),
                            va[5].wrapping_mul(vb[5]),
                            va[6].wrapping_mul(vb[6]),
                            va[7].wrapping_mul(vb[7]),
                        ],
                    );
                }
                RegOp::I32x4Add { dst, a, b } => {
                    let va = read_u32x4(regs, a);
                    let vb = read_u32x4(regs, b);
                    write_u32x4(
                        regs,
                        dst,
                        [
                            va[0].wrapping_add(vb[0]),
                            va[1].wrapping_add(vb[1]),
                            va[2].wrapping_add(vb[2]),
                            va[3].wrapping_add(vb[3]),
                        ],
                    );
                }
                RegOp::I32x4Sub { dst, a, b } => {
                    let va = read_u32x4(regs, a);
                    let vb = read_u32x4(regs, b);
                    write_u32x4(
                        regs,
                        dst,
                        [
                            va[0].wrapping_sub(vb[0]),
                            va[1].wrapping_sub(vb[1]),
                            va[2].wrapping_sub(vb[2]),
                            va[3].wrapping_sub(vb[3]),
                        ],
                    );
                }
                RegOp::I32x4Mul { dst, a, b } => {
                    let va = read_u32x4(regs, a);
                    let vb = read_u32x4(regs, b);
                    write_u32x4(
                        regs,
                        dst,
                        [
                            va[0].wrapping_mul(vb[0]),
                            va[1].wrapping_mul(vb[1]),
                            va[2].wrapping_mul(vb[2]),
                            va[3].wrapping_mul(vb[3]),
                        ],
                    );
                }
                RegOp::I32x4Cmp { cmp, dst, a, b } => {
                    let va = read_u32x4(regs, a);
                    let vb = read_u32x4(regs, b);
                    let lane = |x: u32, y: u32| -> u32 {
                        if eval_i32_cmp(cmp, x, y) { u32::MAX } else { 0 }
                    };
                    write_u32x4(
                        regs,
                        dst,
                        [
                            lane(va[0], vb[0]),
                            lane(va[1], vb[1]),
                            lane(va[2], vb[2]),
                            lane(va[3], vb[3]),
                        ],
                    );
                }
                RegOp::I32x4Shift { kind, dst, a, sh } => {
                    let va = read_u32x4(regs, a);
                    let s = (regs[sh as usize] as u32) & 31;
                    let out = match kind {
                        0 => [
                            va[0].wrapping_shl(s),
                            va[1].wrapping_shl(s),
                            va[2].wrapping_shl(s),
                            va[3].wrapping_shl(s),
                        ],
                        1 => [
                            (va[0] as i32).wrapping_shr(s) as u32,
                            (va[1] as i32).wrapping_shr(s) as u32,
                            (va[2] as i32).wrapping_shr(s) as u32,
                            (va[3] as i32).wrapping_shr(s) as u32,
                        ],
                        _ => [
                            va[0].wrapping_shr(s),
                            va[1].wrapping_shr(s),
                            va[2].wrapping_shr(s),
                            va[3].wrapping_shr(s),
                        ],
                    };
                    write_u32x4(regs, dst, out);
                }
                RegOp::I64x2Add { dst, a, b } => {
                    let [alo, ahi] = read_v128_words(regs, a);
                    let [blo, bhi] = read_v128_words(regs, b);
                    write_v128_words(regs, dst, [alo.wrapping_add(blo), ahi.wrapping_add(bhi)]);
                }
                RegOp::I64x2Sub { dst, a, b } => {
                    let [alo, ahi] = read_v128_words(regs, a);
                    let [blo, bhi] = read_v128_words(regs, b);
                    write_v128_words(regs, dst, [alo.wrapping_sub(blo), ahi.wrapping_sub(bhi)]);
                }
                RegOp::I64x2Mul { dst, a, b } => {
                    let [alo, ahi] = read_v128_words(regs, a);
                    let [blo, bhi] = read_v128_words(regs, b);
                    write_v128_words(regs, dst, [alo.wrapping_mul(blo), ahi.wrapping_mul(bhi)]);
                }
                RegOp::F32x4Abs { dst, src } => {
                    let [lo, hi] = read_v128_words(regs, src);
                    write_v128_words(
                        regs,
                        dst,
                        [lo & 0x7fff_ffff_7fff_ffff, hi & 0x7fff_ffff_7fff_ffff],
                    );
                }
                RegOp::F32x4Neg { dst, src } => {
                    let [lo, hi] = read_v128_words(regs, src);
                    write_v128_words(
                        regs,
                        dst,
                        [lo ^ 0x8000_0000_8000_0000, hi ^ 0x8000_0000_8000_0000],
                    );
                }
                RegOp::F32x4Sqrt { dst, src } => {
                    let va = read_f32x4(regs, src);
                    write_f32x4(
                        regs,
                        dst,
                        [va[0].sqrt(), va[1].sqrt(), va[2].sqrt(), va[3].sqrt()],
                    );
                }
                RegOp::F32x4Add { dst, a, b } => {
                    let va = read_f32x4(regs, a);
                    let vb = read_f32x4(regs, b);
                    write_f32x4(
                        regs,
                        dst,
                        [va[0] + vb[0], va[1] + vb[1], va[2] + vb[2], va[3] + vb[3]],
                    );
                }
                RegOp::F32x4Sub { dst, a, b } => {
                    let va = read_f32x4(regs, a);
                    let vb = read_f32x4(regs, b);
                    write_f32x4(
                        regs,
                        dst,
                        [va[0] - vb[0], va[1] - vb[1], va[2] - vb[2], va[3] - vb[3]],
                    );
                }
                RegOp::F32x4Mul { dst, a, b } => {
                    let va = read_f32x4(regs, a);
                    let vb = read_f32x4(regs, b);
                    write_f32x4(
                        regs,
                        dst,
                        [va[0] * vb[0], va[1] * vb[1], va[2] * vb[2], va[3] * vb[3]],
                    );
                }
                RegOp::F32x4Div { dst, a, b } => {
                    let va = read_f32x4(regs, a);
                    let vb = read_f32x4(regs, b);
                    write_f32x4(
                        regs,
                        dst,
                        [va[0] / vb[0], va[1] / vb[1], va[2] / vb[2], va[3] / vb[3]],
                    );
                }
                RegOp::F32x4Min { dst, a, b } => {
                    let va = read_f32x4(regs, a);
                    let vb = read_f32x4(regs, b);
                    write_u32x4(
                        regs,
                        dst,
                        [
                            wasm_f32_min(va[0], vb[0]),
                            wasm_f32_min(va[1], vb[1]),
                            wasm_f32_min(va[2], vb[2]),
                            wasm_f32_min(va[3], vb[3]),
                        ],
                    );
                }
                RegOp::F32x4Max { dst, a, b } => {
                    let va = read_f32x4(regs, a);
                    let vb = read_f32x4(regs, b);
                    write_u32x4(
                        regs,
                        dst,
                        [
                            wasm_f32_max(va[0], vb[0]),
                            wasm_f32_max(va[1], vb[1]),
                            wasm_f32_max(va[2], vb[2]),
                            wasm_f32_max(va[3], vb[3]),
                        ],
                    );
                }
                RegOp::F32x4PMin { dst, a, b } => {
                    let ua = read_u32x4(regs, a);
                    let ub = read_u32x4(regs, b);
                    write_u32x4(
                        regs,
                        dst,
                        [
                            if f32::from_bits(ub[0]) < f32::from_bits(ua[0]) {
                                ub[0]
                            } else {
                                ua[0]
                            },
                            if f32::from_bits(ub[1]) < f32::from_bits(ua[1]) {
                                ub[1]
                            } else {
                                ua[1]
                            },
                            if f32::from_bits(ub[2]) < f32::from_bits(ua[2]) {
                                ub[2]
                            } else {
                                ua[2]
                            },
                            if f32::from_bits(ub[3]) < f32::from_bits(ua[3]) {
                                ub[3]
                            } else {
                                ua[3]
                            },
                        ],
                    );
                }
                RegOp::F32x4PMax { dst, a, b } => {
                    let ua = read_u32x4(regs, a);
                    let ub = read_u32x4(regs, b);
                    write_u32x4(
                        regs,
                        dst,
                        [
                            if f32::from_bits(ua[0]) < f32::from_bits(ub[0]) {
                                ub[0]
                            } else {
                                ua[0]
                            },
                            if f32::from_bits(ua[1]) < f32::from_bits(ub[1]) {
                                ub[1]
                            } else {
                                ua[1]
                            },
                            if f32::from_bits(ua[2]) < f32::from_bits(ub[2]) {
                                ub[2]
                            } else {
                                ua[2]
                            },
                            if f32::from_bits(ua[3]) < f32::from_bits(ub[3]) {
                                ub[3]
                            } else {
                                ua[3]
                            },
                        ],
                    );
                }
                RegOp::F32x4Cmp { cmp, dst, a, b } => {
                    let va = read_f32x4(regs, a);
                    let vb = read_f32x4(regs, b);
                    let lane = |x: f32, y: f32| -> u32 {
                        if eval_f32_cmp(cmp, x, y) { u32::MAX } else { 0 }
                    };
                    write_u32x4(
                        regs,
                        dst,
                        [
                            lane(va[0], vb[0]),
                            lane(va[1], vb[1]),
                            lane(va[2], vb[2]),
                            lane(va[3], vb[3]),
                        ],
                    );
                }
                RegOp::F32x4MulAdd { dst, acc, a, b } => {
                    let va = read_f32x4(regs, a);
                    let vb = read_f32x4(regs, b);
                    let vc = read_f32x4(regs, acc);
                    write_f32x4(
                        regs,
                        dst,
                        [
                            vc[0] + (va[0] * vb[0]),
                            vc[1] + (va[1] * vb[1]),
                            vc[2] + (va[2] * vb[2]),
                            vc[3] + (va[3] * vb[3]),
                        ],
                    );
                }
                RegOp::F32x4RelaxedMadd { dst, a, b, c } => {
                    let va = read_f32x4(regs, a);
                    let vb = read_f32x4(regs, b);
                    let vc = read_f32x4(regs, c);
                    write_f32x4(
                        regs,
                        dst,
                        [
                            va[0].mul_add(vb[0], vc[0]),
                            va[1].mul_add(vb[1], vc[1]),
                            va[2].mul_add(vb[2], vc[2]),
                            va[3].mul_add(vb[3], vc[3]),
                        ],
                    );
                }
                RegOp::F32x4RelaxedNmadd { dst, a, b, c } => {
                    let va = read_f32x4(regs, a);
                    let vb = read_f32x4(regs, b);
                    let vc = read_f32x4(regs, c);
                    write_f32x4(
                        regs,
                        dst,
                        [
                            (-va[0]).mul_add(vb[0], vc[0]),
                            (-va[1]).mul_add(vb[1], vc[1]),
                            (-va[2]).mul_add(vb[2], vc[2]),
                            (-va[3]).mul_add(vb[3], vc[3]),
                        ],
                    );
                }
                RegOp::F32x4ConvertI32x4S { dst, src } => {
                    let va = read_u32x4(regs, src);
                    write_f32x4(
                        regs,
                        dst,
                        [
                            (va[0] as i32) as f32,
                            (va[1] as i32) as f32,
                            (va[2] as i32) as f32,
                            (va[3] as i32) as f32,
                        ],
                    );
                }
                RegOp::F32x4ConvertI32x4U { dst, src } => {
                    let va = read_u32x4(regs, src);
                    write_f32x4(
                        regs,
                        dst,
                        [va[0] as f32, va[1] as f32, va[2] as f32, va[3] as f32],
                    );
                }
                RegOp::F64x2Abs { dst, src } => {
                    let [lo, hi] = read_v128_words(regs, src);
                    write_v128_words(
                        regs,
                        dst,
                        [lo & 0x7fff_ffff_ffff_ffff, hi & 0x7fff_ffff_ffff_ffff],
                    );
                }
                RegOp::F64x2Neg { dst, src } => {
                    let [lo, hi] = read_v128_words(regs, src);
                    write_v128_words(
                        regs,
                        dst,
                        [lo ^ 0x8000_0000_0000_0000, hi ^ 0x8000_0000_0000_0000],
                    );
                }
                RegOp::F64x2Sqrt { dst, src } => {
                    let [lo, hi] = read_v128_words(regs, src);
                    write_v128_words(
                        regs,
                        dst,
                        [
                            f64::from_bits(lo).sqrt().to_bits(),
                            f64::from_bits(hi).sqrt().to_bits(),
                        ],
                    );
                }
                RegOp::F64x2Add { dst, a, b } => {
                    let [alo, ahi] = read_v128_words(regs, a);
                    let [blo, bhi] = read_v128_words(regs, b);
                    write_v128_words(
                        regs,
                        dst,
                        [
                            (f64::from_bits(alo) + f64::from_bits(blo)).to_bits(),
                            (f64::from_bits(ahi) + f64::from_bits(bhi)).to_bits(),
                        ],
                    );
                }
                RegOp::F64x2Sub { dst, a, b } => {
                    let [alo, ahi] = read_v128_words(regs, a);
                    let [blo, bhi] = read_v128_words(regs, b);
                    write_v128_words(
                        regs,
                        dst,
                        [
                            (f64::from_bits(alo) - f64::from_bits(blo)).to_bits(),
                            (f64::from_bits(ahi) - f64::from_bits(bhi)).to_bits(),
                        ],
                    );
                }
                RegOp::F64x2Mul { dst, a, b } => {
                    let [alo, ahi] = read_v128_words(regs, a);
                    let [blo, bhi] = read_v128_words(regs, b);
                    write_v128_words(
                        regs,
                        dst,
                        [
                            (f64::from_bits(alo) * f64::from_bits(blo)).to_bits(),
                            (f64::from_bits(ahi) * f64::from_bits(bhi)).to_bits(),
                        ],
                    );
                }
                RegOp::F64x2Div { dst, a, b } => {
                    let [alo, ahi] = read_v128_words(regs, a);
                    let [blo, bhi] = read_v128_words(regs, b);
                    write_v128_words(
                        regs,
                        dst,
                        [
                            (f64::from_bits(alo) / f64::from_bits(blo)).to_bits(),
                            (f64::from_bits(ahi) / f64::from_bits(bhi)).to_bits(),
                        ],
                    );
                }
                RegOp::F64x2Min { dst, a, b } => {
                    let [alo, ahi] = read_v128_words(regs, a);
                    let [blo, bhi] = read_v128_words(regs, b);
                    write_v128_words(
                        regs,
                        dst,
                        [
                            wasm_f64_min(f64::from_bits(alo), f64::from_bits(blo)),
                            wasm_f64_min(f64::from_bits(ahi), f64::from_bits(bhi)),
                        ],
                    );
                }
                RegOp::F64x2Max { dst, a, b } => {
                    let [alo, ahi] = read_v128_words(regs, a);
                    let [blo, bhi] = read_v128_words(regs, b);
                    write_v128_words(
                        regs,
                        dst,
                        [
                            wasm_f64_max(f64::from_bits(alo), f64::from_bits(blo)),
                            wasm_f64_max(f64::from_bits(ahi), f64::from_bits(bhi)),
                        ],
                    );
                }
                RegOp::F64x2PMin { dst, a, b } => {
                    let [alo, ahi] = read_v128_words(regs, a);
                    let [blo, bhi] = read_v128_words(regs, b);
                    write_v128_words(
                        regs,
                        dst,
                        [
                            if f64::from_bits(blo) < f64::from_bits(alo) {
                                blo
                            } else {
                                alo
                            },
                            if f64::from_bits(bhi) < f64::from_bits(ahi) {
                                bhi
                            } else {
                                ahi
                            },
                        ],
                    );
                }
                RegOp::F64x2PMax { dst, a, b } => {
                    let [alo, ahi] = read_v128_words(regs, a);
                    let [blo, bhi] = read_v128_words(regs, b);
                    write_v128_words(
                        regs,
                        dst,
                        [
                            if f64::from_bits(alo) < f64::from_bits(blo) {
                                blo
                            } else {
                                alo
                            },
                            if f64::from_bits(ahi) < f64::from_bits(bhi) {
                                bhi
                            } else {
                                ahi
                            },
                        ],
                    );
                }
                RegOp::F64x2Cmp { cmp, dst, a, b } => {
                    let [alo, ahi] = read_v128_words(regs, a);
                    let [blo, bhi] = read_v128_words(regs, b);
                    write_v128_words(
                        regs,
                        dst,
                        [
                            if eval_f64_cmp(cmp, f64::from_bits(alo), f64::from_bits(blo)) {
                                u64::MAX
                            } else {
                                0
                            },
                            if eval_f64_cmp(cmp, f64::from_bits(ahi), f64::from_bits(bhi)) {
                                u64::MAX
                            } else {
                                0
                            },
                        ],
                    );
                }
                RegOp::F64x2MulAdd { dst, acc, a, b } => {
                    let [alo, ahi] = read_v128_words(regs, a);
                    let [blo, bhi] = read_v128_words(regs, b);
                    let [clo, chi] = read_v128_words(regs, acc);
                    write_v128_words(
                        regs,
                        dst,
                        [
                            (f64::from_bits(clo) + (f64::from_bits(alo) * f64::from_bits(blo)))
                                .to_bits(),
                            (f64::from_bits(chi) + (f64::from_bits(ahi) * f64::from_bits(bhi)))
                                .to_bits(),
                        ],
                    );
                }
                RegOp::F64x2RelaxedMadd { dst, a, b, c } => {
                    let [alo, ahi] = read_v128_words(regs, a);
                    let [blo, bhi] = read_v128_words(regs, b);
                    let [clo, chi] = read_v128_words(regs, c);
                    write_v128_words(
                        regs,
                        dst,
                        [
                            f64::from_bits(alo)
                                .mul_add(f64::from_bits(blo), f64::from_bits(clo))
                                .to_bits(),
                            f64::from_bits(ahi)
                                .mul_add(f64::from_bits(bhi), f64::from_bits(chi))
                                .to_bits(),
                        ],
                    );
                }
                RegOp::F64x2RelaxedNmadd { dst, a, b, c } => {
                    let [alo, ahi] = read_v128_words(regs, a);
                    let [blo, bhi] = read_v128_words(regs, b);
                    let [clo, chi] = read_v128_words(regs, c);
                    write_v128_words(
                        regs,
                        dst,
                        [
                            (-f64::from_bits(alo))
                                .mul_add(f64::from_bits(blo), f64::from_bits(clo))
                                .to_bits(),
                            (-f64::from_bits(ahi))
                                .mul_add(f64::from_bits(bhi), f64::from_bits(chi))
                                .to_bits(),
                        ],
                    );
                }
                RegOp::GlobalGetV128 { .. }
                | RegOp::GlobalSetV128 { .. }
                | RegOp::SimdUnary { .. }
                | RegOp::SimdBinary { .. }
                | RegOp::SimdTernary { .. } => {
                    exec_cold_simd(op, regs, inst_globals, globals, simd_scratch)?;
                }
                // ---- Reference operations (parallel `ref_bank`) ----
                RegOp::MovRef { dst, src } => {
                    refs[dst as usize] = refs[src as usize];
                }
                RegOp::MoveRefRange {
                    dst_base,
                    src_base,
                    count,
                } => {
                    let s = src_base as usize;
                    let d = dst_base as usize;
                    let c = count as usize;
                    refs.copy_within(s..s + c, d);
                }
                RegOp::RefNull { dst, heap_idx } => {
                    refs[dst as usize] = RefValue::Null(cur_func.ref_heaps[heap_idx as usize]);
                }
                RegOp::RefIsNull { dst, src } => {
                    regs[dst as usize] = u64::from(matches!(refs[src as usize], RefValue::Null(_)));
                }
                RegOp::RefFunc { dst, func_idx } => {
                    refs[dst as usize] = RefValue::Func(inst_funcs[func_idx as usize]);
                }
                RegOp::RefEq { dst, a, b } => {
                    let va = refs[a as usize];
                    let vb = refs[b as usize];
                    regs[dst as usize] = u64::from(
                        va == vb || matches!((va, vb), (RefValue::Null(_), RefValue::Null(_))),
                    );
                }
                RegOp::RefAsNonNull { dst, src, src_off } => {
                    let v = refs[src as usize];
                    if matches!(v, RefValue::Null(_)) {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        refund_on_trap!(src_off);
                        return Err(trap("null reference"));
                    }
                    refs[dst as usize] = v;
                }
                RegOp::SelectRef { dst, a, b, cond } => {
                    refs[dst as usize] = if regs[cond as usize] as u32 != 0 {
                        refs[a as usize]
                    } else {
                        refs[b as usize]
                    };
                }
                RegOp::GlobalGetRef { dst, global } => {
                    let gh = inst_globals[global as usize];
                    let Value::Ref(r) = globals[gh.0.index].value else {
                        return Err(trap("global type"));
                    };
                    refs[dst as usize] = r;
                }
                RegOp::GlobalSetRef { src, global } => {
                    let gh = inst_globals[global as usize];
                    let slot = &mut globals[gh.0.index];
                    slot.value = Value::Ref(refs[src as usize]);
                }
                RegOp::TableGet {
                    dst,
                    idx,
                    table,
                    src_off,
                } => {
                    let tab_h = inst_tabs[table as usize];
                    let tab = &tabs[tab_h.0.index];
                    let raw = regs[idx as usize];
                    let ix = if tab.ty.index_type == IndexType::I64 {
                        raw
                    } else {
                        raw as u32 as u64
                    };
                    let Some(&Value::Ref(r)) =
                        usize::try_from(ix).ok().and_then(|i| tab.values.get(i))
                    else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        refund_on_trap!(src_off);
                        return Err(trap("table out of bounds"));
                    };
                    refs[dst as usize] = r;
                }
                RegOp::TableSet {
                    idx,
                    val,
                    table,
                    src_off,
                } => {
                    let tab_h = inst_tabs[table as usize];
                    let tab = &mut tabs[tab_h.0.index];
                    let raw = regs[idx as usize];
                    let ix = if tab.ty.index_type == IndexType::I64 {
                        raw
                    } else {
                        raw as u32 as u64
                    };
                    let Some(slot) = usize::try_from(ix).ok().and_then(|i| tab.values.get_mut(i))
                    else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        refund_on_trap!(src_off);
                        return Err(trap("table out of bounds"));
                    };
                    *slot = Value::Ref(refs[val as usize]);
                }
                RegOp::TableGrow {
                    dst,
                    val,
                    delta,
                    table,
                } => {
                    if FUEL {
                        *fuel = Some(remaining_fuel);
                    }
                    break InnerExit::TableGrow {
                        dst,
                        val: refs[val as usize],
                        delta: regs[delta as usize],
                        table,
                    };
                }
                RegOp::TableFill {
                    dst,
                    val,
                    len,
                    table,
                    src_off,
                } => {
                    let tab_h = inst_tabs[table as usize];
                    let tab = &mut tabs[tab_h.0.index];
                    let is64 = tab.ty.index_type == IndexType::I64;
                    let raw_len = regs[len as usize];
                    let len_u64 = if is64 { raw_len } else { raw_len as u32 as u64 };
                    let raw_dst = regs[dst as usize];
                    let dst_u64 = if is64 { raw_dst } else { raw_dst as u32 as u64 };
                    let res: Result<()> = (|| {
                        let n = usize::try_from(len_u64).map_err(|_| trap("length overflow"))?;
                        let r = crate::table_range(dst_u64, n, tab.values.len())?;
                        tab.values[r].fill(Value::Ref(refs[val as usize]));
                        Ok(())
                    })();
                    if let Err(e) = res {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        refund_on_trap!(src_off);
                        return Err(e);
                    }
                }
                // ---- Fast non-allocating WasmGC operations ----
                RegOp::RefI31 { dst, src } => {
                    let x = regs[src as usize] as u32;
                    refs[dst as usize] = RefValue::I31(((x as i32) << 1) >> 1);
                }
                RegOp::I31Get {
                    signed,
                    src_off,
                    dst,
                    src,
                } => match refs[src as usize] {
                    RefValue::I31(x) => {
                        regs[dst as usize] = if signed {
                            x as u32 as u64
                        } else {
                            (x & 0x7fff_ffff) as u32 as u64
                        };
                    }
                    RefValue::Null(_) => {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        refund_on_trap!(src_off);
                        return Err(trap("null i31 reference"));
                    }
                    _ => {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        refund_on_trap!(src_off);
                        return Err(trap("expected i31"));
                    }
                },
                RegOp::ArrayLen { dst, src, src_off } => {
                    if let Err(e) = exec_array_len(gc, regs, refs, dst, src) {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        refund_on_trap!(src_off);
                        return Err(e);
                    }
                }
                RegOp::StructGet {
                    kind,
                    src_off,
                    dst,
                    obj,
                    field,
                } => {
                    if let Err(e) = exec_struct_get(gc, regs, refs, kind, dst, obj, field) {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        refund_on_trap!(src_off);
                        return Err(e);
                    }
                }
                RegOp::StructSet {
                    kind,
                    src_off,
                    obj,
                    val,
                    field,
                } => {
                    if let Err(e) = exec_struct_set(gc, regs, refs, kind, obj, val, field) {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        refund_on_trap!(src_off);
                        return Err(e);
                    }
                }
                RegOp::ArrayGet {
                    kind,
                    src_off,
                    dst,
                    obj,
                    idx,
                } => {
                    if let Err(e) = exec_array_get(gc, regs, refs, kind, dst, obj, idx) {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        refund_on_trap!(src_off);
                        return Err(e);
                    }
                }
                RegOp::ArraySet {
                    kind,
                    src_off,
                    obj,
                    idx,
                    val,
                } => {
                    if let Err(e) = exec_array_set(gc, regs, refs, kind, obj, idx, val) {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        refund_on_trap!(src_off);
                        return Err(e);
                    }
                }
                RegOp::GcAlloc {
                    kind,
                    src_off,
                    dst,
                    arg_idx,
                } => {
                    let arg = cur_func.gc_alloc_args[arg_idx as usize];
                    if let Err(e) = exec_gc_alloc(
                        kind,
                        dst,
                        arg,
                        cur_inst_ref,
                        gc,
                        funcs,
                        exceptions,
                        canonical_lock,
                        max_type_work,
                        store_id,
                        static_object_count,
                        max_store_objects,
                        max_table_elements,
                        regs,
                        refs,
                    ) {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        refund_on_trap!(src_off);
                        return Err(e);
                    }
                }
                RegOp::ExternConvert {
                    to_extern,
                    src_off,
                    dst,
                    src,
                } => {
                    if let Err(e) = exec_extern_convert(
                        to_extern,
                        dst,
                        src,
                        gc,
                        funcs,
                        exceptions,
                        extern_objects,
                        store_id,
                        refs,
                    ) {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        refund_on_trap!(src_off);
                        return Err(e);
                    }
                }
                RegOp::RefGetDesc { dst, src, src_off } => {
                    if let Err(e) = exec_ref_get_desc(gc, refs, dst, src) {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        refund_on_trap!(src_off);
                        return Err(e);
                    }
                }
                RegOp::RefCastOp {
                    kind,
                    src_off,
                    dst,
                    src,
                    desc,
                    heap_idx,
                } => {
                    let heap = cur_func.ref_heaps[heap_idx as usize];
                    if let Err(e) = exec_ref_cast_op(
                        kind,
                        dst,
                        src,
                        desc,
                        heap,
                        &cur_inst_ref.module,
                        gc,
                        funcs,
                        exceptions,
                        canonical_lock,
                        max_type_work,
                        store_id,
                        regs,
                        refs,
                    ) {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        refund_on_trap!(src_off);
                        return Err(e);
                    }
                }
                RegOp::Throw { site_idx, src_off } => {
                    let alloc_res: Result<crate::ExceptionRef> = (|| {
                        let current_objs = static_object_count + exceptions.live_len() + gc.live();
                        if current_objs
                            .checked_add(1)
                            .is_none_or(|n| n > max_store_objects)
                        {
                            return Err(err(ErrorKind::ResourceLimit, "Store object budget"));
                        }
                        let site = cur_func.throw_sites[site_idx as usize];
                        let tag = cur_inst_ref.tags[site.tag_idx as usize];
                        if tag.0.store != store_id
                            || tags.generation(tag.0.index) != Some(tag.0.generation)
                        {
                            return Err(err(ErrorKind::Host, "foreign or stale handle"));
                        }
                        let ty = &tags[tag.0.index];
                        if !ty.results.is_empty() {
                            return Err(err(ErrorKind::Host, "exception tag must have no results"));
                        }
                        let mut payload = Vec::with_capacity(ty.params.len());
                        let mut off = site.arg_base as usize;
                        let mut roff = site.arg_ref_base as usize;
                        for &pt in &ty.params {
                            let fty = FastType::from_val(pt)
                                .ok_or_else(|| trap("exception payload type"))?;
                            let v = slots_to_value(fty, regs, off, refs, roff);
                            if let Value::Ref(r) = v {
                                validate_ref_fast(
                                    r,
                                    gc,
                                    funcs,
                                    exceptions,
                                    extern_objects,
                                    store_id,
                                )?;
                            }
                            payload.push(v);
                            off += fty.slots() as usize;
                            roff += fty.ref_slots() as usize;
                        }
                        if !crate::exceptions::exception_payload_matches_raw(
                            tag.0.index,
                            &ty.params,
                            &payload,
                            Some(&cur_inst_ref.module),
                            tag_modules,
                            tag_instances,
                            instances,
                            gc,
                            funcs,
                            exceptions,
                            canonical_lock,
                            max_type_work,
                            store_id,
                        ) {
                            return Err(err(ErrorKind::Host, "exception payload type mismatch"));
                        }
                        let (index, generation) =
                            exceptions.insert(crate::exceptions::Exception { tag, payload });
                        Ok(crate::ExceptionRef(crate::Handle {
                            store: store_id,
                            index,
                            generation,
                        }))
                    })();
                    let ex = match alloc_res {
                        Ok(ex) => ex,
                        Err(e) => {
                            if FUEL {
                                *fuel = Some(remaining_fuel);
                            }
                            refund_on_trap!(src_off);
                            return Err(e);
                        }
                    };
                    match unwind_fast_exception(
                        ex,
                        instances,
                        exceptions,
                        store_id,
                        dispatch_inst,
                        &mut cur_inst,
                        &mut cur_body,
                        &mut cur_handle,
                        &mut cur_reg_base,
                        &mut cur_ref_base,
                        &mut cur_logical_base,
                        &mut cur_mem0,
                        &mut ip,
                        &mut active_local_slots,
                        &mut active_labels,
                        call_stack,
                        reg_bank,
                        ref_bank,
                    ) {
                        Ok(FastUnwind::Caught {
                            switched_inst: false,
                        }) => {
                            cur_func = inst_fast[cur_body]
                                .get()
                                .and_then(|o| o.as_deref())
                                .unwrap();
                            ops = &cur_func.ops;
                            consts = &cur_func.consts;
                            regs = &mut reg_bank[cur_reg_base..];
                            refs = &mut ref_bank[cur_ref_base..];
                            continue;
                        }
                        Ok(FastUnwind::Caught {
                            switched_inst: true,
                        }) => {
                            if FUEL {
                                *fuel = Some(remaining_fuel);
                            }
                            break InnerExit::SwitchInst;
                        }
                        Ok(FastUnwind::ReturnTop(values)) => {
                            if FUEL {
                                *fuel = Some(remaining_fuel);
                            }
                            break InnerExit::ReturnExceptionValues(values);
                        }
                        Ok(FastUnwind::Uncaught) => {
                            if FUEL {
                                *fuel = Some(remaining_fuel);
                            }
                            break InnerExit::UncaughtException(ex);
                        }
                        Err(e) => {
                            if FUEL {
                                *fuel = Some(remaining_fuel);
                            }
                            refund_on_trap!(src_off);
                            return Err(e);
                        }
                    }
                }
                RegOp::ThrowRef { src, src_off } => {
                    let RefValue::Exn(ex) = refs[src as usize] else {
                        if FUEL {
                            *fuel = Some(remaining_fuel);
                        }
                        refund_on_trap!(src_off);
                        return Err(trap("null exception reference"));
                    };
                    match unwind_fast_exception(
                        ex,
                        instances,
                        exceptions,
                        store_id,
                        dispatch_inst,
                        &mut cur_inst,
                        &mut cur_body,
                        &mut cur_handle,
                        &mut cur_reg_base,
                        &mut cur_ref_base,
                        &mut cur_logical_base,
                        &mut cur_mem0,
                        &mut ip,
                        &mut active_local_slots,
                        &mut active_labels,
                        call_stack,
                        reg_bank,
                        ref_bank,
                    ) {
                        Ok(FastUnwind::Caught {
                            switched_inst: false,
                        }) => {
                            cur_func = inst_fast[cur_body]
                                .get()
                                .and_then(|o| o.as_deref())
                                .unwrap();
                            ops = &cur_func.ops;
                            consts = &cur_func.consts;
                            regs = &mut reg_bank[cur_reg_base..];
                            refs = &mut ref_bank[cur_ref_base..];
                            continue;
                        }
                        Ok(FastUnwind::Caught {
                            switched_inst: true,
                        }) => {
                            if FUEL {
                                *fuel = Some(remaining_fuel);
                            }
                            break InnerExit::SwitchInst;
                        }
                        Ok(FastUnwind::ReturnTop(values)) => {
                            if FUEL {
                                *fuel = Some(remaining_fuel);
                            }
                            break InnerExit::ReturnExceptionValues(values);
                        }
                        Ok(FastUnwind::Uncaught) => {
                            if FUEL {
                                *fuel = Some(remaining_fuel);
                            }
                            break InnerExit::UncaughtException(ex);
                        }
                        Err(e) => {
                            if FUEL {
                                *fuel = Some(remaining_fuel);
                            }
                            refund_on_trap!(src_off);
                            return Err(e);
                        }
                    }
                }
                RegOp::AtomicOp {
                    op: aop,
                    src_off,
                    dst,
                    arg_idx,
                } => {
                    let arg = if aop == 3 {
                        super::AtomicArg {
                            memory: 0,
                            offset: 0,
                            addr: 0,
                            arg1: 0,
                            arg2: 0,
                        }
                    } else {
                        cur_func.atomic_args[arg_idx as usize]
                    };
                    match exec_atomic_inline(
                        aop,
                        dst,
                        arg,
                        regs,
                        cur_mem0,
                        mem0_split_idx,
                        mems_before,
                        mems_after,
                        inst_mems,
                        store_id,
                        cancellation,
                    ) {
                        Ok(true) => {}
                        Ok(false) => {
                            if FUEL {
                                *fuel = Some(remaining_fuel);
                            }
                            break InnerExit::AtomicSlow {
                                op: aop,
                                dst,
                                arg_idx,
                                src_off,
                            };
                        }
                        Err(e) => {
                            if FUEL {
                                *fuel = Some(remaining_fuel);
                            }
                            refund_on_trap!(src_off);
                            return Err(e);
                        }
                    }
                }
                RegOp::Return {
                    base,
                    count,
                    ref_base,
                    ref_count,
                } => {
                    if let Some(caller) = call_stack.pop() {
                        let released = cur_func.num_locals as usize;
                        let src_start = cur_reg_base + base as usize;
                        let dst_start = caller.reg_base + caller.ret_dst_base as usize;
                        let c = count as usize;
                        if c == 1 {
                            reg_bank[dst_start] = reg_bank[src_start];
                        } else if c == 2 {
                            let lo = reg_bank[src_start];
                            let hi = reg_bank[src_start + 1];
                            reg_bank[dst_start] = lo;
                            reg_bank[dst_start + 1] = hi;
                        } else if c > 2 {
                            reg_bank.copy_within(src_start..src_start + c, dst_start);
                        }
                        let rc = ref_count as usize;
                        if rc > 0 {
                            let rsrc = cur_ref_base + ref_base as usize;
                            let rdst = caller.ref_base + caller.ret_ref_dst_base as usize;
                            if rc == 1 {
                                ref_bank[rdst] = ref_bank[rsrc];
                            } else {
                                ref_bank.copy_within(rsrc..rsrc + rc, rdst);
                            }
                        }
                        active_local_slots = active_local_slots.saturating_sub(released);
                        active_labels = active_labels.saturating_sub(caller.labels_len as usize);
                        cur_body = caller.body;
                        cur_handle = caller.func_handle;
                        cur_reg_base = caller.reg_base;
                        cur_ref_base = caller.ref_base;
                        cur_logical_base = caller.logical_base;
                        ip = caller.ip;
                        if caller.inst_id == cur_inst {
                            cur_func = inst_fast[cur_body]
                                .get()
                                .and_then(|o| o.as_deref())
                                .unwrap();
                            ops = &cur_func.ops;
                            consts = &cur_func.consts;
                            regs = &mut reg_bank[cur_reg_base..];
                            refs = &mut ref_bank[cur_ref_base..];
                            continue;
                        } else {
                            cur_inst = caller.inst_id;
                            cur_mem0 = caller.mem0;
                            if FUEL {
                                *fuel = Some(remaining_fuel);
                            }
                            break InnerExit::SwitchInst;
                        }
                    }
                    if FUEL {
                        *fuel = Some(remaining_fuel);
                    }
                    break InnerExit::ReturnTop {
                        base,
                        count,
                        ref_base,
                        ref_count,
                    };
                }
                RegOp::TrapUnreachable { src_off } => {
                    if FUEL {
                        *fuel = Some(remaining_fuel);
                    }
                    refund_on_trap!(src_off);
                    return Err(trap("unreachable"));
                }
                RegOp::Bail { meta } => {
                    if FUEL {
                        *fuel = Some(remaining_fuel);
                    }
                    break InnerExit::Bail { meta };
                }
            }
        })
    })();

    cursors.inst = cur_inst;
    cursors.body = cur_body;
    cursors.handle = cur_handle;
    cursors.reg_base = cur_reg_base;
    cursors.ref_base = cur_ref_base;
    cursors.logical_base = cur_logical_base;
    cursors.mem0 = cur_mem0;
    cursors.ip = ip;
    cursors.block_fuel = cur_block_fuel;
    cursors.active_local_slots = active_local_slots;
    cursors.active_labels = active_labels;
    exit
}
