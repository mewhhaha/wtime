use super::super::ir;
use super::admission::{
    SimdShape, block_sig, declared_array_storage, declared_func_type, declared_gc_type,
    declared_global_type, declared_memory, declared_struct_field, declared_table,
    declared_tag_type, fast_from_numeric, is_supported_op, mem_sig, simd_op_shape,
};
use super::gc::gc_field_kind;
use super::op::RegOp;
use super::simd::load_v128_kind_code;
use super::{
    AtomicArg, BLOCK_META_NONE, BlockMeta, BulkMemArg, CallIndirectSite, CallRefSite, CallSite,
    FastFunction, FastType, GcAllocArg, MAX_BLOCK_OPS, MAX_FAST_BLOCKS, MAX_FAST_PREFIX_COPIES,
    MAX_FAST_STACK_TYPES, MAX_FAST_STATIC_LABELS, MAX_FN_INSNS, MAX_FN_SLOTS, MemGenArg,
    SimdMemArg, StaticLabel, ThrowSite, TryHandler,
};
use crate::{Immediate, IndexType, Module, ValType};
use std::ops::Range;
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq)]
enum VVal {
    Slot(u16),
    Local(u16),
    Imm32(u32),
    Imm64(u64),
    ImmV128(u32),
    /// Lazy `(local[src] as u32) << shift` (`src < local_reg_slots`, `shift` in `1..=3`).
    ShlImm {
        src: u16,
        shift: u8,
    },
    /// Lazy `(local[base] as u32).wrapping_add((local[idx] as u32) << shift)` (both `< local_reg_slots`).
    AddShl {
        base: u16,
        idx: u16,
        shift: u8,
    },
}

#[derive(Clone, Copy)]
struct VSlot {
    src: VVal,
    slot_off: u16,
    ty: FastType,
}

struct CompileLabel {
    try_table_pc: Option<usize>,
    try_start_ip: u32,
    try_catches: Vec<(TryHandler, Option<usize>)>,
    start: usize,
    end: usize,
    other: Option<usize>,
    loop_: bool,
    base_height: usize,
    base_slot: u16,
    base_ref_slot: u16,
    prefix: Vec<FastType>,
    params: Vec<FastType>,
    results: Vec<FastType>,
    param_slots: u16,
    param_ref_slots: u16,
    result_slots: u16,
    result_ref_slots: u16,
    parent_dead: bool,
}

fn invert_i32_cmp(cmp: u8) -> u8 {
    match cmp {
        0 => 1, // eq <-> ne
        1 => 0,
        2 => 8, // lt_s <-> ge_s
        8 => 2,
        3 => 9, // lt_u <-> ge_u
        9 => 3,
        4 => 6, // gt_s <-> le_s
        6 => 4,
        5 => 7, // gt_u <-> le_u
        7 => 5,
        _ => unreachable!(),
    }
}

fn swap_i32_cmp(cmp: u8) -> u8 {
    match cmp {
        0 => 0, // eq
        1 => 1, // ne
        2 => 4, // lt_s <-> gt_s
        4 => 2,
        3 => 5, // lt_u <-> gt_u
        5 => 3,
        6 => 8, // le_s <-> ge_s
        8 => 6,
        7 => 9, // le_u <-> ge_u
        9 => 7,
        _ => unreachable!(),
    }
}

#[inline(always)]
fn last_inc_step(ops: &[RegOp], reg: u16) -> Option<i32> {
    match ops.last().copied()? {
        RegOp::I32AddImm { dst, src, imm } if dst == reg && src == reg => Some(imm),
        RegOp::I32SubImm { dst, src, imm } if dst == reg && src == reg => imm.checked_neg(),
        _ => None,
    }
}

#[inline(always)]
fn encode_cmp_imm16(cmp: u8, imm: u32) -> Option<u16> {
    match cmp {
        2 | 4 | 6 | 8 => i16::try_from(imm as i32).ok().map(|v| v as u16),
        _ => u16::try_from(imm).ok(),
    }
}

#[inline]
fn push_const(consts: &mut Vec<u64>, val: u64) -> u32 {
    if consts.len() <= 32
        && let Some(idx) = consts.iter().position(|&c| c == val)
    {
        return idx as u32;
    }
    let idx = consts.len() as u32;
    consts.push(val);
    idx
}

fn fold_i32_bin(op: u16, a: u32, b: u32) -> Option<u32> {
    Some(match op {
        0x46 => u32::from(a == b),
        0x47 => u32::from(a != b),
        0x48 => u32::from((a as i32) < (b as i32)),
        0x49 => u32::from(a < b),
        0x4a => u32::from((a as i32) > (b as i32)),
        0x4b => u32::from(a > b),
        0x4c => u32::from((a as i32) <= (b as i32)),
        0x4d => u32::from(a <= b),
        0x4e => u32::from((a as i32) >= (b as i32)),
        0x4f => u32::from(a >= b),
        0x6a => a.wrapping_add(b),
        0x6b => a.wrapping_sub(b),
        0x6c => a.wrapping_mul(b),
        0x71 => a & b,
        0x72 => a | b,
        0x73 => a ^ b,
        0x74 => a.wrapping_shl(b),
        0x75 => ((a as i32).wrapping_shr(b)) as u32,
        0x76 => a.wrapping_shr(b),
        0x77 => a.rotate_left(b),
        0x78 => a.rotate_right(b),
        _ => return None,
    })
}

/// Lazily compiles `body` of `module` to an untyped-`u64` + parallel `RefValue` 3-address `FastFunction`.
/// Supports scalar (`i32`, `i64`, `f32`, `f64`), native SIMD (`v128`, 2 `u64` slots per value),
/// and reference values (`funcref`/`externref`/`anyref`/GC refs in a parallel `RefValue` bank).
/// Returns `None` if the function exceeds per-body limits.
pub(crate) fn compile_fast(module: &Module, body: usize) -> Option<Arc<FastFunction>> {
    let decoded = module.data.inner.decoded();
    let code = decoded.code.get(body)?;
    let n = code.instructions.len();
    if n == 0 || n > MAX_FN_INSNS {
        return None;
    }
    let type_index = decoded.functions.get(body)?.0 as usize;
    let ft = decoded.types.get(type_index)?;
    let bounds = module.data.inner.function_bounds().get(body)?;
    let num_params = ft.params.len();
    let num_locals = num_params.checked_add(code.locals.len())?;

    let mut local_types = Vec::with_capacity(num_locals);
    let mut local_slots = Vec::with_capacity(num_locals);
    let mut local_ref_heaps: Vec<crate::HeapType> = Vec::new();
    let mut local_reg_slots_usize = 0usize;
    let mut local_ref_slots_usize = 0usize;
    for (idx, &t) in ft.params.iter().chain(&code.locals).enumerate() {
        let fty = FastType::from_val(t)?;
        if fty == FastType::Ref {
            local_slots.push(u16::try_from(local_ref_slots_usize).ok()?);
            local_ref_slots_usize = local_ref_slots_usize.checked_add(1)?;
            if idx >= num_params
                && let ValType::Ref(rt) = t
            {
                local_ref_heaps.push(rt.heap);
            }
        } else {
            local_slots.push(u16::try_from(local_reg_slots_usize).ok()?);
            local_reg_slots_usize = local_reg_slots_usize.checked_add(fty.slots() as usize)?;
        }
        local_types.push(fty);
    }
    if local_reg_slots_usize.checked_add(bounds.stack_peak)? > MAX_FN_SLOTS
        || local_ref_slots_usize.checked_add(bounds.stack_peak)? > MAX_FN_SLOTS
    {
        return None;
    }
    let mut result_types = Vec::with_capacity(ft.results.len());
    let mut result_reg_slots_usize = 0usize;
    let mut result_ref_slots_usize = 0usize;
    for &t in &ft.results {
        let fty = FastType::from_val(t)?;
        result_reg_slots_usize = result_reg_slots_usize.checked_add(fty.slots() as usize)?;
        result_ref_slots_usize = result_ref_slots_usize.checked_add(fty.ref_slots() as usize)?;
        result_types.push(fty);
    }
    let result_reg_slots = u16::try_from(result_reg_slots_usize).ok()?;
    let result_ref_slots = u16::try_from(result_ref_slots_usize).ok()?;
    let local_reg_slots = u16::try_from(local_reg_slots_usize).ok()?;
    let local_ref_slots = u16::try_from(local_ref_slots_usize).ok()?;

    // Check block signatures and compute basic-block starts.
    let fuel_blocks = module.data.register_fast_fuel;
    let mut is_block_start = Vec::new();
    is_block_start.try_reserve_exact(n + 1).ok()?;
    is_block_start.resize(n + 1, false);
    let mut is_check_block = Vec::new();
    is_check_block.try_reserve_exact(n + 1).ok()?;
    is_check_block.resize(n + 1, false);
    let mut has_loops_or_calls = false;
    is_block_start[0] = true;
    is_check_block[0] = true;
    for (pc, insn) in code.instructions.iter().enumerate() {
        match insn.opcode {
            0x02..=0x04 => {
                // Unsupported block signatures decline the whole function cleanly.
                block_sig(module, &insn.immediate)?;
                let (end, other) = module.data.control_get(body, pc)?;
                if end >= n {
                    return None;
                }
                if insn.opcode == 0x03 {
                    // Loop header target is pc + 1.
                    is_block_start[pc + 1] = true;
                    is_check_block[pc + 1] = true;
                    has_loops_or_calls = true;
                } else if insn.opcode == 0x04 {
                    is_block_start[pc + 1] = true;
                    if let Some(el) = other {
                        is_block_start[el + 1] = true;
                    }
                    is_block_start[end] = true;
                }
                is_block_start[end + 1] = true;
            }
            0x1f => {
                let Immediate::TryTable(table) = &insn.immediate else {
                    return None;
                };
                block_sig(module, &table.block)?;
                let (end, _) = module.data.control_get(body, pc)?;
                if end >= n {
                    return None;
                }
                is_block_start[end + 1] = true;
            }
            0x05 => {
                is_block_start[pc + 1] = true;
            }
            0x00 | 0x08 | 0x0a | 0x0c..=0x0f | 0xd5 | 0xd6 | 0xfb18 | 0xfb19 | 0xfb25 | 0xfb26 => {
                is_block_start[pc + 1] = true;
            }
            0x10..=0x15 => {
                is_block_start[pc + 1] = true;
                has_loops_or_calls = true;
            }
            _ if !is_supported_op(module, insn) => {
                is_block_start[pc] = true;
                is_block_start[pc + 1] = true;
            }
            _ => {}
        }
    }
    if !fuel_blocks && !has_loops_or_calls && n <= MAX_BLOCK_OPS {
        // Pure bounded leaf function (no loops, no calls, <= 64 ops):
        // cancellation was already checked at caller loop header or invocation entry.
        is_check_block[0] = false;
    }

    let mem0_is_64 = declared_memory(module, 0).is_some_and(|m| m.index_type == IndexType::I64);
    let mem0_unshared = declared_memory(module, 0).is_some_and(|m| !m.shared);

    let mut ops: Vec<RegOp> = Vec::new();
    ops.try_reserve_exact(n).ok()?;
    let mut consts: Vec<u64> = Vec::new();
    let mut v128_consts: Vec<[u64; 2]> = Vec::new();
    let mut simd_masks: Vec<[u8; 16]> = Vec::new();
    let mut ref_heaps: Vec<crate::HeapType> = Vec::new();
    let mut mem_args: Vec<MemGenArg> = Vec::new();
    let mut simd_mem_args: Vec<SimdMemArg> = Vec::new();
    let mut bulk_args: Vec<BulkMemArg> = Vec::new();
    let mut gc_alloc_args: Vec<GcAllocArg> = Vec::new();
    let mut throw_sites: Vec<ThrowSite> = Vec::new();
    let mut try_handlers: Vec<TryHandler> = Vec::new();
    let mut try_handler_patches: Vec<(usize, usize)> = Vec::new();
    let mut atomic_args: Vec<AtomicArg> = Vec::new();
    let mut call_sites: Vec<CallSite> = Vec::new();
    let mut call_indirect_sites: Vec<CallIndirectSite> = Vec::new();
    let mut call_ref_sites: Vec<CallRefSite> = Vec::new();
    let mut table_ranges: Vec<Range<u32>> = Vec::new();
    let mut table_targets: Vec<u32> = Vec::new();
    let mut blocks: Vec<BlockMeta> = Vec::new();
    let mut stack_types: Vec<FastType> = Vec::new();
    let mut static_labels: Vec<StaticLabel> = Vec::new();

    // Map Wasm source_pc -> emitted RegOp ip (for jump targets).
    let mut pc_to_ip: Vec<u32> = Vec::new();
    pc_to_ip.try_reserve_exact(n + 1).ok()?;
    pc_to_ip.resize(n + 1, u32::MAX);
    // (ip_of_branch_op, target_source_pc)
    let mut branch_patches: Vec<(usize, usize)> = Vec::new();
    // (table_targets_index, target_source_pc)
    let mut table_patches: Vec<(usize, usize)> = Vec::new();

    let mut max_slots: usize = local_reg_slots_usize + bounds.stack_peak;
    let mut max_ref_slots: usize = local_ref_slots_usize;
    let mut vstack: Vec<VSlot> = Vec::new();
    vstack.try_reserve_exact(bounds.stack_peak).ok()?;
    let mut labels: Vec<CompileLabel> = Vec::new();
    let mut max_label_depth: usize = 0;
    let mut prefix_copies: usize = 0;
    let mut dead = false;

    let mut in_block = false;
    let mut cur_block_ip: Option<usize> = None;
    let mut cur_block_start_ip: usize = 0;
    let mut cur_block_meta: u32 = BLOCK_META_NONE;
    let mut cur_block_ops: usize = 0;

    let slot_top = |vstack: &[VSlot]| -> u16 {
        vstack
            .iter()
            .rev()
            .find(|s| s.ty != FastType::Ref)
            .map_or(local_reg_slots, |s| s.slot_off + s.ty.slots())
    };

    let ref_top = |vstack: &[VSlot]| -> u16 {
        vstack
            .iter()
            .rev()
            .find(|s| s.ty == FastType::Ref)
            .map_or(local_ref_slots, |s| s.slot_off + 1)
    };

    let copy_prefix = |vstack: &[VSlot],
                       base_height: usize,
                       prefix_copies: &mut usize|
     -> Option<Vec<FastType>> {
        let next = prefix_copies.checked_add(base_height)?;
        if next > MAX_FAST_PREFIX_COPIES {
            return None;
        }
        let mut prefix = Vec::new();
        prefix.try_reserve_exact(base_height).ok()?;
        prefix.extend(vstack[..base_height].iter().map(|s| s.ty));
        *prefix_copies = next;
        Some(prefix)
    };

    let push_meta = |source_pc: usize,
                     vstack: &[VSlot],
                     labels: &[CompileLabel],
                     blocks: &mut Vec<BlockMeta>,
                     stack_types: &mut Vec<FastType>,
                     static_labels: &mut Vec<StaticLabel>|
     -> Option<u32> {
        if blocks.len() >= MAX_FAST_BLOCKS
            || stack_types
                .len()
                .checked_add(vstack.len())
                .is_none_or(|n| n > MAX_FAST_STACK_TYPES)
            || static_labels
                .len()
                .checked_add(labels.len())
                .is_none_or(|n| n > MAX_FAST_STATIC_LABELS)
        {
            return None;
        }
        blocks.try_reserve(1).ok()?;
        stack_types.try_reserve(vstack.len()).ok()?;
        static_labels.try_reserve(labels.len()).ok()?;
        let stack_start = u32::try_from(stack_types.len()).ok()?;
        for s in vstack {
            stack_types.push(s.ty);
        }
        let labels_start = u32::try_from(static_labels.len()).ok()?;
        for l in labels {
            static_labels.push(StaticLabel {
                try_table_pc: l.try_table_pc.map_or(u32::MAX, |p| p as u32),
                start: l.start as u32,
                end: l.end as u32,
                height: l.base_height as u16,
                params: l.params.len() as u16,
                results: l.results.len() as u16,
                loop_: l.loop_,
            });
        }
        let idx = u32::try_from(blocks.len()).ok()?;
        blocks.push(BlockMeta {
            source_pc: source_pc as u32,
            fuel: 0,
            stack_start,
            stack_len: u16::try_from(vstack.len()).ok()?,
            labels_start,
            labels_len: u16::try_from(labels.len()).ok()?,
        });
        Some(idx)
    };

    let close_block = |in_block: &mut bool,
                       cur_block_ip: &mut Option<usize>,
                       cur_block_meta: &mut u32,
                       cur_block_ops: &mut usize,
                       ops: &mut [RegOp],
                       blocks: &mut [BlockMeta]| {
        if let Some(bip) = cur_block_ip.take() {
            let f = *cur_block_ops as u16;
            match &mut ops[bip] {
                RegOp::Block { fuel, .. } | RegOp::CheckBlock { fuel, .. } => *fuel = f,
                _ => {}
            }
            if *cur_block_meta != BLOCK_META_NONE {
                blocks[*cur_block_meta as usize].fuel = f;
            }
        }
        *in_block = false;
        *cur_block_meta = BLOCK_META_NONE;
        *cur_block_ops = 0;
    };

    let flush_local =
        |local_slot: u16, is_ref: bool, vstack: &mut [VSlot], ops: &mut Vec<RegOp>| {
            for slot in vstack.iter_mut() {
                if (slot.ty == FastType::Ref) != is_ref {
                    continue;
                }
                let dst = slot.slot_off;
                match slot.src {
                    VVal::Local(s) if s == local_slot => {
                        if is_ref {
                            ops.push(RegOp::MovRef {
                                dst,
                                src: local_slot,
                            });
                        } else if slot.ty == FastType::V128 {
                            ops.push(RegOp::MovV128 {
                                dst,
                                src: local_slot,
                            });
                        } else {
                            ops.push(RegOp::Mov {
                                dst,
                                src: local_slot,
                            });
                        }
                        slot.src = VVal::Slot(dst);
                    }
                    VVal::ShlImm { src, shift } if !is_ref && src == local_slot => {
                        ops.push(RegOp::I32ShlImm {
                            dst,
                            src,
                            shift: u32::from(shift),
                        });
                        slot.src = VVal::Slot(dst);
                    }
                    VVal::AddShl { base, idx, shift }
                        if !is_ref && (base == local_slot || idx == local_slot) =>
                    {
                        ops.push(RegOp::I32ShlImm {
                            dst,
                            src: idx,
                            shift: u32::from(shift),
                        });
                        ops.push(RegOp::I32Add {
                            dst,
                            a: base,
                            b: dst,
                        });
                        slot.src = VVal::Slot(dst);
                    }
                    _ => {}
                }
            }
        };

    let flush_all = |vstack: &mut [VSlot], ops: &mut Vec<RegOp>, consts: &mut Vec<u64>| {
        for slot in vstack.iter_mut() {
            let dst = slot.slot_off;
            match slot.src {
                VVal::Slot(s) if s == dst => {}
                VVal::Slot(s) | VVal::Local(s) => {
                    if slot.ty == FastType::Ref {
                        ops.push(RegOp::MovRef { dst, src: s });
                    } else if slot.ty == FastType::V128 {
                        ops.push(RegOp::MovV128 { dst, src: s });
                    } else {
                        ops.push(RegOp::Mov { dst, src: s });
                    }
                    slot.src = VVal::Slot(dst);
                }
                VVal::Imm32(val) => {
                    ops.push(RegOp::Const32 { dst, val });
                    slot.src = VVal::Slot(dst);
                }
                VVal::Imm64(val) => {
                    let idx = push_const(consts, val);
                    ops.push(RegOp::Const64 { dst, idx });
                    slot.src = VVal::Slot(dst);
                }
                VVal::ImmV128(idx) => {
                    ops.push(RegOp::ConstV128 { dst, idx });
                    slot.src = VVal::Slot(dst);
                }
                VVal::ShlImm { src, shift } => {
                    ops.push(RegOp::I32ShlImm {
                        dst,
                        src,
                        shift: u32::from(shift),
                    });
                    slot.src = VVal::Slot(dst);
                }
                VVal::AddShl { base, idx, shift } => {
                    ops.push(RegOp::I32ShlImm {
                        dst,
                        src: idx,
                        shift: u32::from(shift),
                    });
                    ops.push(RegOp::I32Add {
                        dst,
                        a: base,
                        b: dst,
                    });
                    slot.src = VVal::Slot(dst);
                }
            }
        }
    };

    let mat = |v: VVal,
               tmp_slot: u16,
               max_slots: &mut usize,
               ops: &mut Vec<RegOp>,
               consts: &mut Vec<u64>|
     -> u16 {
        match v {
            VVal::Slot(s) | VVal::Local(s) => s,
            VVal::Imm32(val) => {
                *max_slots = (*max_slots).max(tmp_slot as usize + 1);
                ops.push(RegOp::Const32 { dst: tmp_slot, val });
                tmp_slot
            }
            VVal::Imm64(val) => {
                *max_slots = (*max_slots).max(tmp_slot as usize + 1);
                let idx = push_const(consts, val);
                ops.push(RegOp::Const64 { dst: tmp_slot, idx });
                tmp_slot
            }
            VVal::ImmV128(idx) => {
                *max_slots = (*max_slots).max(tmp_slot as usize + 2);
                ops.push(RegOp::ConstV128 { dst: tmp_slot, idx });
                tmp_slot
            }
            VVal::ShlImm { src, shift } => {
                *max_slots = (*max_slots).max(tmp_slot as usize + 1);
                ops.push(RegOp::I32ShlImm {
                    dst: tmp_slot,
                    src,
                    shift: u32::from(shift),
                });
                tmp_slot
            }
            VVal::AddShl { base, idx, shift } => {
                *max_slots = (*max_slots).max(tmp_slot as usize + 1);
                ops.push(RegOp::I32ShlImm {
                    dst: tmp_slot,
                    src: idx,
                    shift: u32::from(shift),
                });
                ops.push(RegOp::I32Add {
                    dst: tmp_slot,
                    a: base,
                    b: tmp_slot,
                });
                tmp_slot
            }
        }
    };

    let mut pc = 0usize;
    while pc < n {
        if slot_top(&vstack) as usize + 8 > MAX_FN_SLOTS
            || ref_top(&vstack) as usize + 8 > MAX_FN_SLOTS
        {
            return None;
        }
        let insn = &code.instructions[pc];

        // Handle dead (unreachable) regions up to matching `else` or `end`.
        if dead {
            match insn.opcode {
                0x02..=0x04 | 0x1f => {
                    let (params, results) = if insn.opcode == 0x1f {
                        let Immediate::TryTable(table) = &insn.immediate else {
                            return None;
                        };
                        block_sig(module, &table.block)?
                    } else {
                        block_sig(module, &insn.immediate)?
                    };
                    let param_slots = params.iter().map(|t| t.slots()).sum();
                    let param_ref_slots = params.iter().map(|t| t.ref_slots()).sum();
                    let result_slots = results.iter().map(|t| t.slots()).sum();
                    let result_ref_slots = results.iter().map(|t| t.ref_slots()).sum();
                    let (end, other) = module.data.control_get(body, pc)?;
                    labels.try_reserve(1).ok()?;
                    labels.push(CompileLabel {
                        try_table_pc: (insn.opcode == 0x1f).then_some(pc),
                        try_start_ip: 0,
                        try_catches: Vec::new(),
                        start: pc + 1,
                        end,
                        other,
                        loop_: insn.opcode == 0x03,
                        base_height: 0,
                        base_slot: local_reg_slots,
                        base_ref_slot: local_ref_slots,
                        prefix: Vec::new(),
                        params,
                        results,
                        param_slots,
                        param_ref_slots,
                        result_slots,
                        result_ref_slots,
                        parent_dead: true,
                    });
                    max_label_depth = max_label_depth.max(labels.len());
                }
                0x05 => {
                    let top = labels.last()?;
                    if !top.parent_dead {
                        // Entering live `else` branch!
                        dead = false;
                        vstack.clear();
                        let mut off = local_reg_slots;
                        let mut roff = local_ref_slots;
                        for &ty in top.prefix.iter().chain(&top.params) {
                            let s = if ty == FastType::Ref { roff } else { off };
                            vstack.push(VSlot {
                                src: VVal::Slot(s),
                                slot_off: s,
                                ty,
                            });
                            off += ty.slots();
                            roff += ty.ref_slots();
                        }
                        max_slots = max_slots.max(off as usize);
                        max_ref_slots = max_ref_slots.max(roff as usize);
                    }
                }
                0x0b => {
                    if let Some(label) = labels.pop() {
                        if !label.parent_dead {
                            if !label.try_catches.is_empty() {
                                let end_ip = ops.len() as u32;
                                for (mut h, target_pc_opt) in label.try_catches {
                                    h.start_ip = label.try_start_ip;
                                    h.end_ip = end_ip;
                                    let hi = try_handlers.len();
                                    try_handlers.push(h);
                                    if let Some(tpc) = target_pc_opt {
                                        try_handler_patches.push((hi, tpc));
                                    }
                                }
                            }
                            dead = false;
                            vstack.clear();
                            let mut off = local_reg_slots;
                            let mut roff = local_ref_slots;
                            for &ty in label.prefix.iter().chain(&label.results) {
                                let s = if ty == FastType::Ref { roff } else { off };
                                vstack.push(VSlot {
                                    src: VVal::Slot(s),
                                    slot_off: s,
                                    ty,
                                });
                                off += ty.slots();
                                roff += ty.ref_slots();
                            }
                            max_slots = max_slots.max(off as usize);
                            max_ref_slots = max_ref_slots.max(roff as usize);
                            if is_block_start[pc] {
                                pc_to_ip[pc] = ops.len() as u32;
                                if fuel_blocks {
                                    let meta = push_meta(
                                        pc,
                                        &vstack,
                                        &labels,
                                        &mut blocks,
                                        &mut stack_types,
                                        &mut static_labels,
                                    )?;
                                    if static_labels.len() >= MAX_FAST_STATIC_LABELS {
                                        return None;
                                    }
                                    static_labels.try_reserve(1).ok()?;
                                    blocks[meta as usize].labels_len =
                                        blocks[meta as usize].labels_len.checked_add(1)?;
                                    static_labels.push(StaticLabel {
                                        try_table_pc: label
                                            .try_table_pc
                                            .map_or(u32::MAX, |p| p as u32),
                                        start: label.start as u32,
                                        end: label.end as u32,
                                        height: label.base_height as u16,
                                        params: label.params.len() as u16,
                                        results: label.results.len() as u16,
                                        loop_: label.loop_,
                                    });
                                    cur_block_ip = Some(ops.len());
                                    cur_block_meta = meta;
                                    ops.push(RegOp::Block { meta, fuel: 0 });
                                    cur_block_ops = 1;
                                    close_block(
                                        &mut in_block,
                                        &mut cur_block_ip,
                                        &mut cur_block_meta,
                                        &mut cur_block_ops,
                                        &mut ops,
                                        &mut blocks,
                                    );
                                } else {
                                    cur_block_start_ip = ops.len();
                                }
                            }
                        }
                    } else {
                        dead = false;
                    }
                }
                _ => {}
            }
            pc += 1;
            continue;
        }

        // Start a new basic block if required or if the current block hit MAX_BLOCK_OPS.
        let hit_max_ops = cur_block_ops >= MAX_BLOCK_OPS;
        let need_new_block = !in_block || is_block_start[pc] || hit_max_ops;
        if need_new_block {
            if in_block {
                flush_all(&mut vstack, &mut ops, &mut consts);
                close_block(
                    &mut in_block,
                    &mut cur_block_ip,
                    &mut cur_block_meta,
                    &mut cur_block_ops,
                    &mut ops,
                    &mut blocks,
                );
            }
            pc_to_ip[pc] = ops.len() as u32;
            in_block = true;
            cur_block_ops = 0;
            if fuel_blocks || is_check_block[pc] || hit_max_ops {
                let meta = push_meta(
                    pc,
                    &vstack,
                    &labels,
                    &mut blocks,
                    &mut stack_types,
                    &mut static_labels,
                )?;
                cur_block_ip = Some(ops.len());
                cur_block_meta = meta;
                if is_check_block[pc] || hit_max_ops {
                    ops.push(RegOp::CheckBlock { meta, fuel: 0 });
                } else {
                    ops.push(RegOp::Block { meta, fuel: 0 });
                }
            } else {
                cur_block_ip = None;
                cur_block_meta = BLOCK_META_NONE;
            }
            cur_block_start_ip = ops.len();
        }

        // Unsupported opcode -> emit Bail at this block boundary and end block.
        if !is_supported_op(module, insn) {
            let meta = if cur_block_ip.take().is_some() {
                ops.pop();
                cur_block_meta
            } else {
                push_meta(
                    pc,
                    &vstack,
                    &labels,
                    &mut blocks,
                    &mut stack_types,
                    &mut static_labels,
                )?
            };
            in_block = false;
            cur_block_meta = BLOCK_META_NONE;
            cur_block_ops = 0;
            ops.push(RegOp::Bail { meta });
            if pc + 1 < n {
                break;
            }
            pc += 1;
            continue;
        }

        let src_off = cur_block_ops as u8;
        cur_block_ops += 1;

        // Helper: peek if next instruction is `local.set` / `local.tee` in the same block.
        let try_direct_local_dst = |pc: usize,
                                    cur_block_ops: usize,
                                    vstack: &mut Vec<VSlot>,
                                    ops: &mut Vec<RegOp>,
                                    res_ty: FastType|
         -> (u16, usize, bool) {
            let is_ref = res_ty == FastType::Ref;
            if pc + 1 < n && !is_block_start[pc + 1] && cur_block_ops < MAX_BLOCK_OPS {
                let next = &code.instructions[pc + 1];
                if let Immediate::Index(l) = next.immediate
                    && (next.opcode == 0x21 || next.opcode == 0x22)
                {
                    let l_slot = local_slots[l as usize];
                    flush_local(l_slot, is_ref, vstack, ops);
                    return (l_slot, 1, next.opcode == 0x22);
                }
            }
            (
                if is_ref {
                    ref_top(vstack)
                } else {
                    slot_top(vstack)
                },
                0,
                false,
            )
        };

        let finish_dst = |dst: u16,
                          consumed_next: usize,
                          is_tee: bool,
                          res_ty: FastType,
                          vstack: &mut Vec<VSlot>,
                          max_slots: &mut usize,
                          max_ref_slots: &mut usize,
                          cur_block_ops: &mut usize,
                          pc: &mut usize| {
            let is_ref = res_ty == FastType::Ref;
            if consumed_next > 0 {
                *cur_block_ops += consumed_next;
                *pc += consumed_next;
                if is_tee {
                    let slot_off = if is_ref {
                        ref_top(vstack)
                    } else {
                        slot_top(vstack)
                    };
                    vstack.push(VSlot {
                        src: VVal::Local(dst),
                        slot_off,
                        ty: res_ty,
                    });
                    if is_ref {
                        *max_ref_slots = (*max_ref_slots).max(slot_off as usize + 1);
                    } else {
                        *max_slots = (*max_slots).max(slot_off as usize + res_ty.slots() as usize);
                    }
                }
            } else {
                vstack.push(VSlot {
                    src: VVal::Slot(dst),
                    slot_off: dst,
                    ty: res_ty,
                });
                if is_ref {
                    *max_ref_slots = (*max_ref_slots).max(dst as usize + 1);
                } else {
                    *max_slots = (*max_slots).max(dst as usize + res_ty.slots() as usize);
                }
            }
        };

        match insn.opcode {
            0x00 => {
                // unreachable
                ops.push(RegOp::TrapUnreachable { src_off });
                close_block(
                    &mut in_block,
                    &mut cur_block_ip,
                    &mut cur_block_meta,
                    &mut cur_block_ops,
                    &mut ops,
                    &mut blocks,
                );
                dead = true;
            }
            0x01 => {
                // nop (fuel already counted in cur_block_ops)
            }
            0x02 | 0x03 => {
                // block / loop
                let (params, results) = block_sig(module, &insn.immediate)?;
                let param_slots = params.iter().map(|t| t.slots()).sum();
                let param_ref_slots = params.iter().map(|t| t.ref_slots()).sum();
                let result_slots = results.iter().map(|t| t.slots()).sum();
                let result_ref_slots = results.iter().map(|t| t.ref_slots()).sum();
                let (end, other) = module.data.control_get(body, pc)?;
                if insn.opcode == 0x03 {
                    flush_all(&mut vstack, &mut ops, &mut consts);
                }
                let base_height = vstack.len().checked_sub(params.len())?;
                let base_slot = slot_top(&vstack[..base_height]);
                let base_ref_slot = ref_top(&vstack[..base_height]);
                let prefix = copy_prefix(&vstack, base_height, &mut prefix_copies)?;
                labels.try_reserve(1).ok()?;
                labels.push(CompileLabel {
                    try_table_pc: None,
                    try_start_ip: 0,
                    try_catches: Vec::new(),
                    start: pc + 1,
                    end,
                    other,
                    loop_: insn.opcode == 0x03,
                    base_height,
                    base_slot,
                    base_ref_slot,
                    prefix,
                    params,
                    results,
                    param_slots,
                    param_ref_slots,
                    result_slots,
                    result_ref_slots,
                    parent_dead: false,
                });
                max_label_depth = max_label_depth.max(labels.len());
                if insn.opcode == 0x03 {
                    close_block(
                        &mut in_block,
                        &mut cur_block_ip,
                        &mut cur_block_meta,
                        &mut cur_block_ops,
                        &mut ops,
                        &mut blocks,
                    );
                }
            }
            0x04 => {
                // if
                let cond_slot = vstack.pop()?;
                let (params, results) = block_sig(module, &insn.immediate)?;
                let param_slots = params.iter().map(|t| t.slots()).sum();
                let param_ref_slots = params.iter().map(|t| t.ref_slots()).sum();
                let result_slots = results.iter().map(|t| t.slots()).sum();
                let result_ref_slots = results.iter().map(|t| t.ref_slots()).sum();
                let (end, other) = module.data.control_get(body, pc)?;
                flush_all(&mut vstack, &mut ops, &mut consts);
                let cond_reg = mat(
                    cond_slot.src,
                    slot_top(&vstack),
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let base_height = vstack.len().checked_sub(params.len())?;
                let base_slot = slot_top(&vstack[..base_height]);
                let base_ref_slot = ref_top(&vstack[..base_height]);
                let prefix = copy_prefix(&vstack, base_height, &mut prefix_copies)?;
                labels.try_reserve(1).ok()?;
                labels.push(CompileLabel {
                    try_table_pc: None,
                    try_start_ip: 0,
                    try_catches: Vec::new(),
                    start: pc + 1,
                    end,
                    other,
                    loop_: false,
                    base_height,
                    base_slot,
                    base_ref_slot,
                    prefix,
                    params,
                    results,
                    param_slots,
                    param_ref_slots,
                    result_slots,
                    result_ref_slots,
                    parent_dead: false,
                });
                max_label_depth = max_label_depth.max(labels.len());
                let false_pc = other.map_or(end, |e| e + 1);
                let br_ip = ops.len();
                ops.push(RegOp::BrIfZero {
                    cond: cond_reg,
                    target: 0,
                });
                branch_patches.push((br_ip, false_pc));
                close_block(
                    &mut in_block,
                    &mut cur_block_ip,
                    &mut cur_block_meta,
                    &mut cur_block_ops,
                    &mut ops,
                    &mut blocks,
                );
            }
            0x05 => {
                // else: end of then-branch -> jump to `end`, then start else-branch at `pc + 1`
                let top = labels.last()?;
                flush_all(&mut vstack, &mut ops, &mut consts);
                let jmp_ip = ops.len();
                ops.push(RegOp::Jump { target: 0 });
                branch_patches.push((jmp_ip, top.end));
                close_block(
                    &mut in_block,
                    &mut cur_block_ip,
                    &mut cur_block_meta,
                    &mut cur_block_ops,
                    &mut ops,
                    &mut blocks,
                );
                vstack.clear();
                let mut off = local_reg_slots;
                let mut roff = local_ref_slots;
                for &ty in top.prefix.iter().chain(&top.params) {
                    let s = if ty == FastType::Ref { roff } else { off };
                    vstack.push(VSlot {
                        src: VVal::Slot(s),
                        slot_off: s,
                        ty,
                    });
                    off += ty.slots();
                    roff += ty.ref_slots();
                }
                max_slots = max_slots.max(off as usize);
                max_ref_slots = max_ref_slots.max(roff as usize);
            }
            0x08 => {
                // throw tag_idx
                let Immediate::Index(tag_idx) = insn.immediate else {
                    return None;
                };
                let tag_ft = declared_tag_type(module, tag_idx)?;
                flush_all(&mut vstack, &mut ops, &mut consts);
                let arg_start = vstack.len().checked_sub(tag_ft.params.len())?;
                let arg_base = slot_top(&vstack[..arg_start]);
                let arg_ref_base = ref_top(&vstack[..arg_start]);
                let site_idx = u32::try_from(throw_sites.len()).ok()?;
                throw_sites.push(ThrowSite {
                    tag_idx,
                    arg_base,
                    arg_ref_base,
                });
                ops.push(RegOp::Throw { site_idx, src_off });
                close_block(
                    &mut in_block,
                    &mut cur_block_ip,
                    &mut cur_block_meta,
                    &mut cur_block_ops,
                    &mut ops,
                    &mut blocks,
                );
                dead = true;
            }
            0x0a => {
                // throw_ref
                let exn_v = vstack.pop()?;
                let (VVal::Slot(src) | VVal::Local(src)) = exn_v.src else {
                    return None;
                };
                ops.push(RegOp::ThrowRef { src, src_off });
                close_block(
                    &mut in_block,
                    &mut cur_block_ip,
                    &mut cur_block_meta,
                    &mut cur_block_ops,
                    &mut ops,
                    &mut blocks,
                );
                dead = true;
            }
            0x1f => {
                // try_table
                let Immediate::TryTable(table) = &insn.immediate else {
                    return None;
                };
                let (params, results) = block_sig(module, &table.block)?;
                let param_slots = params.iter().map(|t| t.slots()).sum();
                let param_ref_slots = params.iter().map(|t| t.ref_slots()).sum();
                let result_slots = results.iter().map(|t| t.slots()).sum();
                let result_ref_slots = results.iter().map(|t| t.ref_slots()).sum();
                let (end, other) = module.data.control_get(body, pc)?;
                flush_all(&mut vstack, &mut ops, &mut consts);
                let base_height = vstack.len().checked_sub(params.len())?;
                let base_slot = slot_top(&vstack[..base_height]);
                let base_ref_slot = ref_top(&vstack[..base_height]);
                let prefix = copy_prefix(&vstack, base_height, &mut prefix_copies)?;
                let mut try_catches = Vec::with_capacity(table.catches.len());
                for catch in &table.catches {
                    let depth = catch.label as usize;
                    let tag_idx = catch.tag.unwrap_or(u32::MAX);
                    if depth == labels.len() {
                        try_catches.push((
                            TryHandler {
                                start_ip: 0,
                                end_ip: 0,
                                kind: catch.kind,
                                is_return: true,
                                dst_reg_base: 0,
                                dst_ref_base: 0,
                                tag_idx,
                                target_ip: 0,
                            },
                            None,
                        ));
                    } else {
                        let target_idx = labels.len().checked_sub(depth + 1)?;
                        let target_label = &labels[target_idx];
                        let target_pc = if target_label.loop_ {
                            target_label.start
                        } else {
                            target_label.end + 1
                        };
                        let (c_reg, c_ref) = if target_label.loop_ {
                            (target_label.param_slots, target_label.param_ref_slots)
                        } else {
                            (target_label.result_slots, target_label.result_ref_slots)
                        };
                        max_slots = max_slots.max(target_label.base_slot as usize + c_reg as usize);
                        max_ref_slots =
                            max_ref_slots.max(target_label.base_ref_slot as usize + c_ref as usize);
                        try_catches.push((
                            TryHandler {
                                start_ip: 0,
                                end_ip: 0,
                                kind: catch.kind,
                                is_return: false,
                                dst_reg_base: target_label.base_slot,
                                dst_ref_base: target_label.base_ref_slot,
                                tag_idx,
                                target_ip: 0,
                            },
                            Some(target_pc),
                        ));
                    }
                }
                let try_start_ip = ops.len() as u32;
                labels.try_reserve(1).ok()?;
                labels.push(CompileLabel {
                    try_table_pc: Some(pc),
                    try_start_ip,
                    try_catches,
                    start: pc + 1,
                    end,
                    other,
                    loop_: false,
                    base_height,
                    base_slot,
                    base_ref_slot,
                    prefix,
                    params,
                    results,
                    param_slots,
                    param_ref_slots,
                    result_slots,
                    result_ref_slots,
                    parent_dead: false,
                });
                max_label_depth = max_label_depth.max(labels.len());
            }
            0x0b => {
                // end
                if let Some(label) = labels.pop() {
                    // Block end: finalize try_table handlers if present, then fallthrough.
                    if !label.parent_dead && !label.try_catches.is_empty() {
                        let end_ip = ops.len() as u32;
                        for (mut h, target_pc_opt) in label.try_catches {
                            h.start_ip = label.try_start_ip;
                            h.end_ip = end_ip;
                            let hi = try_handlers.len();
                            try_handlers.push(h);
                            if let Some(tpc) = target_pc_opt {
                                try_handler_patches.push((hi, tpc));
                            }
                        }
                    }
                } else {
                    flush_all(&mut vstack, &mut ops, &mut consts);
                    let count = result_types.len();
                    let start = vstack.len().checked_sub(count)?;
                    let base = slot_top(&vstack[..start]);
                    let ref_base = ref_top(&vstack[..start]);
                    ops.push(RegOp::Return {
                        base,
                        count: result_reg_slots,
                        ref_base,
                        ref_count: result_ref_slots,
                    });
                    close_block(
                        &mut in_block,
                        &mut cur_block_ip,
                        &mut cur_block_meta,
                        &mut cur_block_ops,
                        &mut ops,
                        &mut blocks,
                    );
                }
            }
            0x0c => {
                // br depth
                let Immediate::Index(depth) = insn.immediate else {
                    return None;
                };
                let depth = depth as usize;
                flush_all(&mut vstack, &mut ops, &mut consts);
                if depth == labels.len() {
                    let count = result_types.len();
                    let start = vstack.len().checked_sub(count)?;
                    let base = slot_top(&vstack[..start]);
                    let ref_base = ref_top(&vstack[..start]);
                    ops.push(RegOp::Return {
                        base,
                        count: result_reg_slots,
                        ref_base,
                        ref_count: result_ref_slots,
                    });
                } else {
                    let idx = labels.len().checked_sub(depth + 1)?;
                    let label = &labels[idx];
                    let target_pc = if label.loop_ {
                        label.start
                    } else {
                        label.end + 1
                    };
                    let (arity, arity_slots, arity_ref_slots) = if label.loop_ {
                        (label.params.len(), label.param_slots, label.param_ref_slots)
                    } else {
                        (
                            label.results.len(),
                            label.result_slots,
                            label.result_ref_slots,
                        )
                    };
                    let src_start = vstack.len().checked_sub(arity)?;
                    let src_base = slot_top(&vstack[..src_start]);
                    let src_ref_base = ref_top(&vstack[..src_start]);
                    let dst_base = label.base_slot;
                    let dst_ref_base = label.base_ref_slot;
                    let move_reg = arity_slots > 0 && src_base != dst_base;
                    let move_ref = arity_ref_slots > 0 && src_ref_base != dst_ref_base;
                    if move_reg || move_ref {
                        if move_reg {
                            ops.push(RegOp::MoveRange {
                                dst_base,
                                src_base,
                                count: arity_slots,
                            });
                        }
                        if move_ref {
                            ops.push(RegOp::MoveRefRange {
                                dst_base: dst_ref_base,
                                src_base: src_ref_base,
                                count: arity_ref_slots,
                            });
                        }
                        let jmp_ip = ops.len();
                        ops.push(RegOp::Jump { target: 0 });
                        branch_patches.push((jmp_ip, target_pc));
                    } else if ops.len() > cur_block_start_ip
                        && let Some((reg, imm)) = match ops.last().copied() {
                            Some(RegOp::I32AddImm { dst, src, imm }) if dst == src => {
                                Some((dst, imm))
                            }
                            Some(RegOp::I32SubImm { dst, src, imm }) if dst == src => {
                                imm.checked_neg().map(|step| (dst, step))
                            }
                            _ => None,
                        }
                    {
                        // Fuse `r = r + imm; br target` (common top-tested loop backedge).
                        ops.pop();
                        let jmp_ip = ops.len();
                        ops.push(RegOp::I32AddImmJump {
                            reg,
                            imm,
                            target: 0,
                        });
                        branch_patches.push((jmp_ip, target_pc));
                    } else {
                        let jmp_ip = ops.len();
                        ops.push(RegOp::Jump { target: 0 });
                        branch_patches.push((jmp_ip, target_pc));
                    }
                }
                close_block(
                    &mut in_block,
                    &mut cur_block_ip,
                    &mut cur_block_meta,
                    &mut cur_block_ops,
                    &mut ops,
                    &mut blocks,
                );
                dead = true;
            }
            0x0d => {
                // br_if depth
                let Immediate::Index(depth) = insn.immediate else {
                    return None;
                };
                let depth = depth as usize;
                let cond_slot = vstack.pop()?;
                flush_all(&mut vstack, &mut ops, &mut consts);
                let cond_reg = mat(
                    cond_slot.src,
                    slot_top(&vstack),
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                if depth == labels.len() {
                    let count = result_types.len();
                    let start = vstack.len().checked_sub(count)?;
                    let base = slot_top(&vstack[..start]);
                    let ref_base = ref_top(&vstack[..start]);
                    let skip_ip = ops.len();
                    ops.push(RegOp::BrIfZero {
                        cond: cond_reg,
                        target: (skip_ip + 2) as u32,
                    });
                    ops.push(RegOp::Return {
                        base,
                        count: result_reg_slots,
                        ref_base,
                        ref_count: result_ref_slots,
                    });
                } else {
                    let idx = labels.len().checked_sub(depth + 1)?;
                    let label = &labels[idx];
                    let target_pc = if label.loop_ {
                        label.start
                    } else {
                        label.end + 1
                    };
                    let (arity, arity_slots, arity_ref_slots) = if label.loop_ {
                        (label.params.len(), label.param_slots, label.param_ref_slots)
                    } else {
                        (
                            label.results.len(),
                            label.result_slots,
                            label.result_ref_slots,
                        )
                    };
                    let src_start = vstack.len().checked_sub(arity)?;
                    let src_base = slot_top(&vstack[..src_start]);
                    let src_ref_base = ref_top(&vstack[..src_start]);
                    let dst_base = label.base_slot;
                    let dst_ref_base = label.base_ref_slot;
                    let move_reg = arity_slots > 0 && src_base != dst_base;
                    let move_ref = arity_ref_slots > 0 && src_ref_base != dst_ref_base;
                    if move_reg || move_ref {
                        let skip_ip = ops.len();
                        let skip_count = 1 + usize::from(move_reg) + usize::from(move_ref) + 1;
                        ops.push(RegOp::BrIfZero {
                            cond: cond_reg,
                            target: (skip_ip + skip_count) as u32,
                        });
                        if move_reg {
                            ops.push(RegOp::MoveRange {
                                dst_base,
                                src_base,
                                count: arity_slots,
                            });
                        }
                        if move_ref {
                            ops.push(RegOp::MoveRefRange {
                                dst_base: dst_ref_base,
                                src_base: src_ref_base,
                                count: arity_ref_slots,
                            });
                        }
                        let jmp_ip = ops.len();
                        ops.push(RegOp::Jump { target: 0 });
                        branch_patches.push((jmp_ip, target_pc));
                    } else if ops.len() > cur_block_start_ip
                        && let Some(step) = last_inc_step(&ops, cond_reg)
                    {
                        // Fuse countdown / step loops: `r = r + step; br_if target`.
                        ops.pop();
                        let br_ip = ops.len();
                        ops.push(RegOp::I32IncBrIfNonZero {
                            reg: cond_reg,
                            step,
                            target: 0,
                        });
                        branch_patches.push((br_ip, target_pc));
                    } else {
                        let br_ip = ops.len();
                        ops.push(RegOp::BrIf {
                            cond: cond_reg,
                            target: 0,
                        });
                        branch_patches.push((br_ip, target_pc));
                    }
                }
                close_block(
                    &mut in_block,
                    &mut cur_block_ip,
                    &mut cur_block_meta,
                    &mut cur_block_ops,
                    &mut ops,
                    &mut blocks,
                );
            }
            0x0e => {
                // br_table
                let Immediate::BrTable(depths, default) = &insn.immediate else {
                    return None;
                };
                let sel_slot = vstack.pop()?;
                flush_all(&mut vstack, &mut ops, &mut consts);
                let sel_reg = mat(
                    sel_slot.src,
                    slot_top(&vstack),
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let table_idx = table_ranges.len() as u32;
                let t_start = table_targets.len() as u32;
                ops.push(RegOp::BrTable {
                    selector: sel_reg,
                    table_idx,
                });
                close_block(
                    &mut in_block,
                    &mut cur_block_ip,
                    &mut cur_block_meta,
                    &mut cur_block_ops,
                    &mut ops,
                    &mut blocks,
                );
                for &d in depths.iter().chain(std::iter::once(default)) {
                    let depth = d as usize;
                    if depth == labels.len() {
                        let count = result_types.len();
                        let start = vstack.len().checked_sub(count)?;
                        let base = slot_top(&vstack[..start]);
                        let ref_base = ref_top(&vstack[..start]);
                        let tramp_ip = ops.len() as u32;
                        ops.push(RegOp::Return {
                            base,
                            count: result_reg_slots,
                            ref_base,
                            ref_count: result_ref_slots,
                        });
                        table_targets.push(tramp_ip);
                    } else {
                        let idx = labels.len().checked_sub(depth + 1)?;
                        let label = &labels[idx];
                        let target_pc = if label.loop_ {
                            label.start
                        } else {
                            label.end + 1
                        };
                        let (arity, arity_slots, arity_ref_slots) = if label.loop_ {
                            (label.params.len(), label.param_slots, label.param_ref_slots)
                        } else {
                            (
                                label.results.len(),
                                label.result_slots,
                                label.result_ref_slots,
                            )
                        };
                        let src_start = vstack.len().checked_sub(arity)?;
                        let src_base = slot_top(&vstack[..src_start]);
                        let src_ref_base = ref_top(&vstack[..src_start]);
                        let dst_base = label.base_slot;
                        let dst_ref_base = label.base_ref_slot;
                        let move_reg = arity_slots > 0 && src_base != dst_base;
                        let move_ref = arity_ref_slots > 0 && src_ref_base != dst_ref_base;
                        if move_reg || move_ref {
                            let tramp_ip = ops.len() as u32;
                            if move_reg {
                                ops.push(RegOp::MoveRange {
                                    dst_base,
                                    src_base,
                                    count: arity_slots,
                                });
                            }
                            if move_ref {
                                ops.push(RegOp::MoveRefRange {
                                    dst_base: dst_ref_base,
                                    src_base: src_ref_base,
                                    count: arity_ref_slots,
                                });
                            }
                            let jmp_ip = ops.len();
                            ops.push(RegOp::Jump { target: 0 });
                            branch_patches.push((jmp_ip, target_pc));
                            table_targets.push(tramp_ip);
                        } else {
                            let ti = table_targets.len();
                            table_targets.push(0);
                            table_patches.push((ti, target_pc));
                        }
                    }
                }
                let t_end = table_targets.len() as u32;
                table_ranges.push(t_start..t_end);
                dead = true;
            }
            0x0f => {
                // return
                flush_all(&mut vstack, &mut ops, &mut consts);
                let count = result_types.len();
                let start = vstack.len().checked_sub(count)?;
                let base = slot_top(&vstack[..start]);
                let ref_base = ref_top(&vstack[..start]);
                ops.push(RegOp::Return {
                    base,
                    count: result_reg_slots,
                    ref_base,
                    ref_count: result_ref_slots,
                });
                close_block(
                    &mut in_block,
                    &mut cur_block_ip,
                    &mut cur_block_meta,
                    &mut cur_block_ops,
                    &mut ops,
                    &mut blocks,
                );
                dead = true;
            }
            0x10 => {
                // direct call
                let Immediate::Index(fi) = insn.immediate else {
                    return None;
                };
                let callee_ft = declared_func_type(module, fi)?;
                let arg_count = callee_ft.params.len();
                let mut arg_slots = 0u16;
                let mut arg_ref_slots = 0u16;
                for &t in &callee_ft.params {
                    let fty = FastType::from_val(t)?;
                    arg_slots = arg_slots.checked_add(fty.slots())?;
                    arg_ref_slots = arg_ref_slots.checked_add(fty.ref_slots())?;
                }
                flush_all(&mut vstack, &mut ops, &mut consts);
                let meta_at_call = push_meta(
                    pc,
                    &vstack,
                    &labels,
                    &mut blocks,
                    &mut stack_types,
                    &mut static_labels,
                )?;
                let arg_start = vstack.len().checked_sub(arg_count)?;
                let arg_base = slot_top(&vstack[..arg_start]);
                let arg_ref_base = ref_top(&vstack[..arg_start]);
                vstack.truncate(arg_start);
                let meta_after_call = push_meta(
                    pc + 1,
                    &vstack,
                    &labels,
                    &mut blocks,
                    &mut stack_types,
                    &mut static_labels,
                )?;
                let call_idx = call_sites.len() as u32;
                call_sites.push(CallSite {
                    func_idx: fi,
                    arg_base,
                    arg_slots,
                    arg_ref_base,
                    arg_ref_slots,
                    logical_arg_start: arg_start as u16,
                    meta_at_call,
                    meta_after_call,
                });
                ops.push(RegOp::Call { call_idx, src_off });
                let mut off = arg_base;
                let mut roff = arg_ref_base;
                for &rt in &callee_ft.results {
                    let ty = FastType::from_val(rt)?;
                    let s = if ty == FastType::Ref { roff } else { off };
                    vstack.push(VSlot {
                        src: VVal::Slot(s),
                        slot_off: s,
                        ty,
                    });
                    off += ty.slots();
                    roff += ty.ref_slots();
                }
                max_slots = max_slots.max(off as usize);
                max_ref_slots = max_ref_slots.max(roff as usize);
                close_block(
                    &mut in_block,
                    &mut cur_block_ip,
                    &mut cur_block_meta,
                    &mut cur_block_ops,
                    &mut ops,
                    &mut blocks,
                );
            }
            0x11 => {
                // call_indirect (type_idx, table_idx)
                let Immediate::Pair(type_idx, table_idx) = insn.immediate else {
                    return None;
                };
                let callee_ft = decoded.types.get(type_idx as usize)?;
                let table_is_64 = declared_table(module, table_idx)?.index_type == IndexType::I64;
                let arg_count = callee_ft.params.len();
                let mut arg_slots = 0u16;
                let mut arg_ref_slots = 0u16;
                for &t in &callee_ft.params {
                    let fty = FastType::from_val(t)?;
                    arg_slots = arg_slots.checked_add(fty.slots())?;
                    arg_ref_slots = arg_ref_slots.checked_add(fty.ref_slots())?;
                }
                // Flush before popping the table index so `meta_at_call` preserves
                // `[args..., table_index]` on the canonical stack if this call bails!
                flush_all(&mut vstack, &mut ops, &mut consts);
                let meta_at_call = push_meta(
                    pc,
                    &vstack,
                    &labels,
                    &mut blocks,
                    &mut stack_types,
                    &mut static_labels,
                )?;
                let idx_slot = vstack.pop()?;
                let index_reg = idx_slot.slot_off;
                let arg_start = vstack.len().checked_sub(arg_count)?;
                let arg_base = slot_top(&vstack[..arg_start]);
                let arg_ref_base = ref_top(&vstack[..arg_start]);
                vstack.truncate(arg_start);
                let meta_after_call = push_meta(
                    pc + 1,
                    &vstack,
                    &labels,
                    &mut blocks,
                    &mut stack_types,
                    &mut static_labels,
                )?;
                let call_idx = call_indirect_sites.len() as u32;
                call_indirect_sites.push(CallIndirectSite {
                    type_idx,
                    table_idx,
                    index_reg,
                    arg_base,
                    arg_slots,
                    arg_ref_base,
                    arg_ref_slots,
                    logical_arg_start: arg_start as u16,
                    table_is_64,
                    meta_at_call,
                    meta_after_call,
                });
                ops.push(RegOp::CallIndirect { call_idx, src_off });
                let mut off = arg_base;
                let mut roff = arg_ref_base;
                for &rt in &callee_ft.results {
                    let ty = FastType::from_val(rt)?;
                    let s = if ty == FastType::Ref { roff } else { off };
                    vstack.push(VSlot {
                        src: VVal::Slot(s),
                        slot_off: s,
                        ty,
                    });
                    off += ty.slots();
                    roff += ty.ref_slots();
                }
                max_slots = max_slots.max(off as usize);
                max_ref_slots = max_ref_slots.max(roff as usize);
                close_block(
                    &mut in_block,
                    &mut cur_block_ip,
                    &mut cur_block_meta,
                    &mut cur_block_ops,
                    &mut ops,
                    &mut blocks,
                );
            }
            0x12 => {
                // return_call (O(1) tail call reusing current frame in-place)
                let Immediate::Index(fi) = insn.immediate else {
                    return None;
                };
                let callee_ft = declared_func_type(module, fi)?;
                let arg_count = callee_ft.params.len();
                let mut arg_slots = 0u16;
                let mut arg_ref_slots = 0u16;
                for &t in &callee_ft.params {
                    let fty = FastType::from_val(t)?;
                    arg_slots = arg_slots.checked_add(fty.slots())?;
                    arg_ref_slots = arg_ref_slots.checked_add(fty.ref_slots())?;
                }
                flush_all(&mut vstack, &mut ops, &mut consts);
                let meta_at_call = push_meta(
                    pc,
                    &vstack,
                    &labels,
                    &mut blocks,
                    &mut stack_types,
                    &mut static_labels,
                )?;
                let arg_start = vstack.len().checked_sub(arg_count)?;
                let arg_base = slot_top(&vstack[..arg_start]);
                let arg_ref_base = ref_top(&vstack[..arg_start]);
                let call_idx = call_sites.len() as u32;
                call_sites.push(CallSite {
                    func_idx: fi,
                    arg_base,
                    arg_slots,
                    arg_ref_base,
                    arg_ref_slots,
                    logical_arg_start: arg_start as u16,
                    meta_at_call,
                    meta_after_call: BLOCK_META_NONE,
                });
                ops.push(RegOp::ReturnCall { call_idx, src_off });
                close_block(
                    &mut in_block,
                    &mut cur_block_ip,
                    &mut cur_block_meta,
                    &mut cur_block_ops,
                    &mut ops,
                    &mut blocks,
                );
                dead = true;
            }
            0x13 => {
                // return_call_indirect (type_idx, table_idx)
                let Immediate::Pair(type_idx, table_idx) = insn.immediate else {
                    return None;
                };
                let callee_ft = decoded.types.get(type_idx as usize)?;
                let table_is_64 = declared_table(module, table_idx)?.index_type == IndexType::I64;
                let arg_count = callee_ft.params.len();
                let mut arg_slots = 0u16;
                let mut arg_ref_slots = 0u16;
                for &t in &callee_ft.params {
                    let fty = FastType::from_val(t)?;
                    arg_slots = arg_slots.checked_add(fty.slots())?;
                    arg_ref_slots = arg_ref_slots.checked_add(fty.ref_slots())?;
                }
                flush_all(&mut vstack, &mut ops, &mut consts);
                let meta_at_call = push_meta(
                    pc,
                    &vstack,
                    &labels,
                    &mut blocks,
                    &mut stack_types,
                    &mut static_labels,
                )?;
                let idx_slot = vstack.pop()?;
                let index_reg = idx_slot.slot_off;
                let arg_start = vstack.len().checked_sub(arg_count)?;
                let arg_base = slot_top(&vstack[..arg_start]);
                let arg_ref_base = ref_top(&vstack[..arg_start]);
                let call_idx = call_indirect_sites.len() as u32;
                call_indirect_sites.push(CallIndirectSite {
                    type_idx,
                    table_idx,
                    index_reg,
                    arg_base,
                    arg_slots,
                    arg_ref_base,
                    arg_ref_slots,
                    logical_arg_start: arg_start as u16,
                    table_is_64,
                    meta_at_call,
                    meta_after_call: BLOCK_META_NONE,
                });
                ops.push(RegOp::ReturnCallIndirect { call_idx, src_off });
                close_block(
                    &mut in_block,
                    &mut cur_block_ip,
                    &mut cur_block_meta,
                    &mut cur_block_ops,
                    &mut ops,
                    &mut blocks,
                );
                dead = true;
            }
            0x14 => {
                // call_ref type_idx
                let Immediate::Index(type_idx) = insn.immediate else {
                    return None;
                };
                let callee_ft = decoded.types.get(type_idx as usize)?;
                let arg_count = callee_ft.params.len();
                let mut arg_slots = 0u16;
                let mut arg_ref_slots = 0u16;
                for &t in &callee_ft.params {
                    let fty = FastType::from_val(t)?;
                    arg_slots = arg_slots.checked_add(fty.slots())?;
                    arg_ref_slots = arg_ref_slots.checked_add(fty.ref_slots())?;
                }
                // Flush before popping the funcref so `meta_at_call` preserves
                // `[args..., funcref]` on the canonical stack if this call bails.
                flush_all(&mut vstack, &mut ops, &mut consts);
                let meta_at_call = push_meta(
                    pc,
                    &vstack,
                    &labels,
                    &mut blocks,
                    &mut stack_types,
                    &mut static_labels,
                )?;
                let ref_slot = vstack.pop()?;
                if ref_slot.ty != FastType::Ref {
                    return None;
                }
                let callee_ref_reg = ref_slot.slot_off;
                let arg_start = vstack.len().checked_sub(arg_count)?;
                let arg_base = slot_top(&vstack[..arg_start]);
                let arg_ref_base = ref_top(&vstack[..arg_start]);
                vstack.truncate(arg_start);
                let meta_after_call = push_meta(
                    pc + 1,
                    &vstack,
                    &labels,
                    &mut blocks,
                    &mut stack_types,
                    &mut static_labels,
                )?;
                let call_idx = call_ref_sites.len() as u32;
                call_ref_sites.push(CallRefSite {
                    type_idx,
                    callee_ref_reg,
                    arg_base,
                    arg_slots,
                    arg_ref_base,
                    arg_ref_slots,
                    logical_arg_start: arg_start as u16,
                    meta_at_call,
                    meta_after_call,
                });
                ops.push(RegOp::CallRef { call_idx, src_off });
                let mut off = arg_base;
                let mut roff = arg_ref_base;
                for &rt in &callee_ft.results {
                    let ty = FastType::from_val(rt)?;
                    let s = if ty == FastType::Ref { roff } else { off };
                    vstack.push(VSlot {
                        src: VVal::Slot(s),
                        slot_off: s,
                        ty,
                    });
                    off += ty.slots();
                    roff += ty.ref_slots();
                }
                max_slots = max_slots.max(off as usize);
                max_ref_slots = max_ref_slots.max(roff as usize);
                close_block(
                    &mut in_block,
                    &mut cur_block_ip,
                    &mut cur_block_meta,
                    &mut cur_block_ops,
                    &mut ops,
                    &mut blocks,
                );
            }
            0x15 => {
                // return_call_ref type_idx
                let Immediate::Index(type_idx) = insn.immediate else {
                    return None;
                };
                let callee_ft = decoded.types.get(type_idx as usize)?;
                let arg_count = callee_ft.params.len();
                let mut arg_slots = 0u16;
                let mut arg_ref_slots = 0u16;
                for &t in &callee_ft.params {
                    let fty = FastType::from_val(t)?;
                    arg_slots = arg_slots.checked_add(fty.slots())?;
                    arg_ref_slots = arg_ref_slots.checked_add(fty.ref_slots())?;
                }
                flush_all(&mut vstack, &mut ops, &mut consts);
                let meta_at_call = push_meta(
                    pc,
                    &vstack,
                    &labels,
                    &mut blocks,
                    &mut stack_types,
                    &mut static_labels,
                )?;
                let ref_slot = vstack.pop()?;
                if ref_slot.ty != FastType::Ref {
                    return None;
                }
                let callee_ref_reg = ref_slot.slot_off;
                let arg_start = vstack.len().checked_sub(arg_count)?;
                let arg_base = slot_top(&vstack[..arg_start]);
                let arg_ref_base = ref_top(&vstack[..arg_start]);
                let call_idx = call_ref_sites.len() as u32;
                call_ref_sites.push(CallRefSite {
                    type_idx,
                    callee_ref_reg,
                    arg_base,
                    arg_slots,
                    arg_ref_base,
                    arg_ref_slots,
                    logical_arg_start: arg_start as u16,
                    meta_at_call,
                    meta_after_call: BLOCK_META_NONE,
                });
                ops.push(RegOp::ReturnCallRef { call_idx, src_off });
                close_block(
                    &mut in_block,
                    &mut cur_block_ip,
                    &mut cur_block_meta,
                    &mut cur_block_ops,
                    &mut ops,
                    &mut blocks,
                );
                dead = true;
            }
            0x1a => {
                // drop
                vstack.pop()?;
            }
            0x1b | 0x1c => {
                // select (scalar, v128, or ref)
                let cond_v = vstack.pop()?;
                let b_v = vstack.pop()?;
                let a_v = vstack.pop()?;
                let base_tmp = slot_top(&vstack);
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, a_v.ty);
                if a_v.ty == FastType::Ref {
                    let (VVal::Slot(ra) | VVal::Local(ra)) = a_v.src else {
                        return None;
                    };
                    let (VVal::Slot(rb) | VVal::Local(rb)) = b_v.src else {
                        return None;
                    };
                    let rc = mat(cond_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                    ops.push(RegOp::SelectRef {
                        dst,
                        a: ra,
                        b: rb,
                        cond: rc,
                    });
                } else {
                    let w = a_v.ty.slots();
                    let ra = mat(a_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                    let rb = mat(b_v.src, base_tmp + w, &mut max_slots, &mut ops, &mut consts);
                    let rc = mat(
                        cond_v.src,
                        base_tmp + 2 * w,
                        &mut max_slots,
                        &mut ops,
                        &mut consts,
                    );
                    if a_v.ty == FastType::V128 {
                        ops.push(RegOp::SelectV128 {
                            dst,
                            a: ra,
                            b: rb,
                            cond: rc,
                        });
                    } else {
                        ops.push(RegOp::Select {
                            dst,
                            a: ra,
                            b: rb,
                            cond: rc,
                        });
                    }
                }
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    a_v.ty,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0x20 => {
                // local.get
                let Immediate::Index(l) = insn.immediate else {
                    return None;
                };
                let l = l as usize;
                let ty = *local_types.get(l)?;
                let l_slot = *local_slots.get(l)?;
                let slot_off = if ty == FastType::Ref {
                    ref_top(&vstack)
                } else {
                    slot_top(&vstack)
                };
                vstack.push(VSlot {
                    src: VVal::Local(l_slot),
                    slot_off,
                    ty,
                });
                if ty == FastType::Ref {
                    max_ref_slots = max_ref_slots.max(slot_off as usize + 1);
                } else {
                    max_slots = max_slots.max(slot_off as usize + ty.slots() as usize);
                }
            }
            0x21 | 0x22 => {
                // local.set / local.tee
                let Immediate::Index(l) = insn.immediate else {
                    return None;
                };
                let l_slot = *local_slots.get(l as usize)?;
                let val = vstack.pop()?;
                let is_ref = val.ty == FastType::Ref;
                flush_local(l_slot, is_ref, &mut vstack, &mut ops);
                match val.src {
                    VVal::Local(s) if s == l_slot => {}
                    VVal::Slot(s) | VVal::Local(s) => {
                        if is_ref {
                            ops.push(RegOp::MovRef {
                                dst: l_slot,
                                src: s,
                            });
                        } else if val.ty == FastType::V128 {
                            ops.push(RegOp::MovV128 {
                                dst: l_slot,
                                src: s,
                            });
                        } else {
                            ops.push(RegOp::Mov {
                                dst: l_slot,
                                src: s,
                            });
                        }
                    }
                    VVal::Imm32(v) => ops.push(RegOp::Const32 {
                        dst: l_slot,
                        val: v,
                    }),
                    VVal::Imm64(v) => {
                        let idx = push_const(&mut consts, v);
                        ops.push(RegOp::Const64 { dst: l_slot, idx });
                    }
                    VVal::ImmV128(idx) => {
                        ops.push(RegOp::ConstV128 { dst: l_slot, idx });
                    }
                    VVal::ShlImm { src, shift } => {
                        ops.push(RegOp::I32ShlImm {
                            dst: l_slot,
                            src,
                            shift: u32::from(shift),
                        });
                    }
                    VVal::AddShl { base, idx, shift } => {
                        let tmp = slot_top(&vstack);
                        max_slots = max_slots.max(tmp as usize + 1);
                        ops.push(RegOp::I32ShlImm {
                            dst: tmp,
                            src: idx,
                            shift: u32::from(shift),
                        });
                        ops.push(RegOp::I32Add {
                            dst: l_slot,
                            a: base,
                            b: tmp,
                        });
                    }
                }
                if insn.opcode == 0x22 {
                    let slot_off = if is_ref {
                        ref_top(&vstack)
                    } else {
                        slot_top(&vstack)
                    };
                    vstack.push(VSlot {
                        src: VVal::Local(l_slot),
                        slot_off,
                        ty: val.ty,
                    });
                    if is_ref {
                        max_ref_slots = max_ref_slots.max(slot_off as usize + 1);
                    } else {
                        max_slots = max_slots.max(slot_off as usize + val.ty.slots() as usize);
                    }
                }
            }
            0x23 => {
                // global.get
                let Immediate::Index(gi) = insn.immediate else {
                    return None;
                };
                let ty = FastType::from_val(declared_global_type(module, gi)?)?;
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, ty);
                if ty == FastType::Ref {
                    ops.push(RegOp::GlobalGetRef { dst, global: gi });
                } else if ty == FastType::V128 {
                    ops.push(RegOp::GlobalGetV128 { dst, global: gi });
                } else {
                    ops.push(RegOp::GlobalGet { dst, global: gi });
                }
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    ty,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0x24 => {
                // global.set
                let Immediate::Index(gi) = insn.immediate else {
                    return None;
                };
                let val = vstack.pop()?;
                if val.ty == FastType::Ref {
                    let (VVal::Slot(src) | VVal::Local(src)) = val.src else {
                        return None;
                    };
                    ops.push(RegOp::GlobalSetRef { src, global: gi });
                } else {
                    let src = mat(
                        val.src,
                        slot_top(&vstack),
                        &mut max_slots,
                        &mut ops,
                        &mut consts,
                    );
                    if val.ty == FastType::V128 {
                        ops.push(RegOp::GlobalSetV128 { src, global: gi });
                    } else {
                        ops.push(RegOp::GlobalSet { src, global: gi });
                    }
                }
            }
            0x25 => {
                // table.get
                let Immediate::Index(table) = insn.immediate else {
                    return None;
                };
                let idx_v = vstack.pop()?;
                let r_idx = mat(
                    idx_v.src,
                    slot_top(&vstack),
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, FastType::Ref);
                ops.push(RegOp::TableGet {
                    dst,
                    idx: r_idx,
                    table,
                    src_off,
                });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    FastType::Ref,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0x26 => {
                // table.set
                let Immediate::Index(table) = insn.immediate else {
                    return None;
                };
                let val_v = vstack.pop()?;
                let idx_v = vstack.pop()?;
                let (VVal::Slot(r_val) | VVal::Local(r_val)) = val_v.src else {
                    return None;
                };
                let r_idx = mat(
                    idx_v.src,
                    slot_top(&vstack),
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                ops.push(RegOp::TableSet {
                    idx: r_idx,
                    val: r_val,
                    table,
                    src_off,
                });
            }
            0xd0 => {
                // ref.null heap
                let Immediate::Heap(heap) = insn.immediate else {
                    return None;
                };
                let heap_idx = if let Some(pos) = ref_heaps.iter().position(|&h| h == heap) {
                    pos as u32
                } else {
                    let idx = u32::try_from(ref_heaps.len()).ok()?;
                    ref_heaps.push(heap);
                    idx
                };
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, FastType::Ref);
                ops.push(RegOp::RefNull { dst, heap_idx });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    FastType::Ref,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xd1 => {
                // ref.is_null
                let val_v = vstack.pop()?;
                let (VVal::Slot(src) | VVal::Local(src)) = val_v.src else {
                    return None;
                };
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, FastType::I32);
                ops.push(RegOp::RefIsNull { dst, src });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    FastType::I32,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xd2 => {
                // ref.func idx
                let Immediate::Index(func_idx) = insn.immediate else {
                    return None;
                };
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, FastType::Ref);
                ops.push(RegOp::RefFunc { dst, func_idx });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    FastType::Ref,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xd3 => {
                // ref.eq
                let b_v = vstack.pop()?;
                let a_v = vstack.pop()?;
                let (VVal::Slot(ra) | VVal::Local(ra)) = a_v.src else {
                    return None;
                };
                let (VVal::Slot(rb) | VVal::Local(rb)) = b_v.src else {
                    return None;
                };
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, FastType::I32);
                ops.push(RegOp::RefEq { dst, a: ra, b: rb });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    FastType::I32,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xd4 => {
                // ref.as_non_null
                let val_v = vstack.pop()?;
                let (VVal::Slot(src) | VVal::Local(src)) = val_v.src else {
                    return None;
                };
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, FastType::Ref);
                ops.push(RegOp::RefAsNonNull { dst, src, src_off });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    FastType::Ref,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xd5 | 0xd6 => {
                // br_on_null / br_on_non_null depth
                let Immediate::Index(depth) = insn.immediate else {
                    return None;
                };
                let depth = depth as usize;
                let on_null = insn.opcode == 0xd5;
                flush_all(&mut vstack, &mut ops, &mut consts);
                let ref_slot = *vstack.last()?;
                if ref_slot.ty != FastType::Ref {
                    return None;
                }
                let r_ref = ref_slot.slot_off;
                let branch_stack: &[VSlot] = if on_null {
                    &vstack[..vstack.len() - 1]
                } else {
                    &vstack[..]
                };
                if depth == labels.len() {
                    let count = result_types.len();
                    let start = branch_stack.len().checked_sub(count)?;
                    let base = slot_top(&branch_stack[..start]);
                    let ref_base = ref_top(&branch_stack[..start]);
                    let skip_ip = ops.len();
                    ops.push(if on_null {
                        RegOp::BrIfNonNull {
                            r: r_ref,
                            target: (skip_ip + 2) as u32,
                        }
                    } else {
                        RegOp::BrIfNull {
                            r: r_ref,
                            target: (skip_ip + 2) as u32,
                        }
                    });
                    ops.push(RegOp::Return {
                        base,
                        count: result_reg_slots,
                        ref_base,
                        ref_count: result_ref_slots,
                    });
                } else {
                    let idx = labels.len().checked_sub(depth + 1)?;
                    let label = &labels[idx];
                    let target_pc = if label.loop_ {
                        label.start
                    } else {
                        label.end + 1
                    };
                    let (arity, arity_slots, arity_ref_slots) = if label.loop_ {
                        (label.params.len(), label.param_slots, label.param_ref_slots)
                    } else {
                        (
                            label.results.len(),
                            label.result_slots,
                            label.result_ref_slots,
                        )
                    };
                    let src_start = branch_stack.len().checked_sub(arity)?;
                    let src_base = slot_top(&branch_stack[..src_start]);
                    let src_ref_base = ref_top(&branch_stack[..src_start]);
                    let dst_base = label.base_slot;
                    let dst_ref_base = label.base_ref_slot;
                    let move_reg = arity_slots > 0 && src_base != dst_base;
                    let move_ref = arity_ref_slots > 0 && src_ref_base != dst_ref_base;
                    if move_reg || move_ref {
                        let skip_ip = ops.len();
                        let skip_count = 1 + usize::from(move_reg) + usize::from(move_ref) + 1;
                        ops.push(if on_null {
                            RegOp::BrIfNonNull {
                                r: r_ref,
                                target: (skip_ip + skip_count) as u32,
                            }
                        } else {
                            RegOp::BrIfNull {
                                r: r_ref,
                                target: (skip_ip + skip_count) as u32,
                            }
                        });
                        if move_reg {
                            ops.push(RegOp::MoveRange {
                                dst_base,
                                src_base,
                                count: arity_slots,
                            });
                        }
                        if move_ref {
                            ops.push(RegOp::MoveRefRange {
                                dst_base: dst_ref_base,
                                src_base: src_ref_base,
                                count: arity_ref_slots,
                            });
                        }
                        let jmp_ip = ops.len();
                        ops.push(RegOp::Jump { target: 0 });
                        branch_patches.push((jmp_ip, target_pc));
                    } else {
                        let br_ip = ops.len();
                        ops.push(if on_null {
                            RegOp::BrIfNull {
                                r: r_ref,
                                target: 0,
                            }
                        } else {
                            RegOp::BrIfNonNull {
                                r: r_ref,
                                target: 0,
                            }
                        });
                        branch_patches.push((br_ip, target_pc));
                    }
                }
                if !on_null {
                    vstack.pop()?;
                }
                close_block(
                    &mut in_block,
                    &mut cur_block_ip,
                    &mut cur_block_meta,
                    &mut cur_block_ops,
                    &mut ops,
                    &mut blocks,
                );
            }
            0x28..=0x3e => {
                // scalar memory load / store
                let Immediate::MemArg { memory, offset, .. } = insn.immediate else {
                    return None;
                };
                let (ty, _, is_store) = mem_sig(insn.opcode)?;
                if is_store {
                    let val_v = vstack.pop()?;
                    let addr_v = vstack.pop()?;
                    let base_tmp = slot_top(&vstack);
                    let fast_mem32 = memory == 0 && mem0_unshared && !mem0_is_64;
                    let off32_opt = u32::try_from(offset).ok();
                    // Fast path for lazy `VVal::AddShl` / `VVal::ShlImm` scaled store addresses!
                    let fused_scaled_store = if fast_mem32 && let Some(off32) = off32_opt {
                        match (insn.opcode, addr_v.src) {
                            (0x36 | 0x38, VVal::ShlImm { src: idx, shift: 2 }) => {
                                let r_val =
                                    mat(val_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                                ops.push(RegOp::StoreI32Shl2 {
                                    idx,
                                    val: r_val,
                                    offset: off32,
                                    src_off,
                                });
                                true
                            }
                            (
                                0x36 | 0x38,
                                VVal::AddShl {
                                    base,
                                    idx,
                                    shift: 2,
                                },
                            ) => {
                                let r_val =
                                    mat(val_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                                ops.push(RegOp::StoreI32Shl2Add {
                                    base,
                                    idx,
                                    val: r_val,
                                    offset: off32,
                                    src_off,
                                });
                                true
                            }
                            (
                                0x37 | 0x39,
                                VVal::AddShl {
                                    base,
                                    idx,
                                    shift: 3,
                                },
                            ) => {
                                let r_val =
                                    mat(val_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                                ops.push(RegOp::StoreI64Shl3Add {
                                    base,
                                    idx,
                                    val: r_val,
                                    offset: off32,
                                    src_off,
                                });
                                true
                            }
                            _ => false,
                        }
                    } else {
                        false
                    };
                    if fused_scaled_store {
                        // already emitted
                    } else {
                        // Peephole: fuse preceding `I32AddImm` or `I32ShlImm(shift=2)` on addr slot.
                        let fused_shl2_op = if fast_mem32
                            && let Some(off32) = off32_opt
                            && matches!(insn.opcode, 0x36 | 0x38)
                            && let VVal::Slot(r_addr) = addr_v.src
                            && r_addr >= local_reg_slots
                            && val_v.src != VVal::Slot(r_addr)
                            && ops.len() > cur_block_start_ip
                            && let Some(RegOp::I32ShlImm { dst, src, shift: 2 }) =
                                ops.last().copied()
                            && dst == r_addr
                        {
                            ops.pop();
                            Some((src, off32))
                        } else {
                            None
                        };
                        let fused_add_imm = if fused_shl2_op.is_none()
                            && fast_mem32
                            && offset == 0
                            && matches!(insn.opcode, 0x36 | 0x38 | 0x3a)
                            && let VVal::Slot(r_addr) = addr_v.src
                            && r_addr >= local_reg_slots
                            && val_v.src != VVal::Slot(r_addr)
                            && ops.len() > cur_block_start_ip
                            && let Some(RegOp::I32AddImm { dst, src, imm }) = ops.last().copied()
                            && dst == r_addr
                        {
                            ops.pop();
                            Some((src, imm as u32))
                        } else {
                            None
                        };
                        if let Some((idx, off32)) = fused_shl2_op {
                            let val_tmp = base_tmp.max(idx) + 1;
                            let r_val =
                                mat(val_v.src, val_tmp, &mut max_slots, &mut ops, &mut consts);
                            ops.push(RegOp::StoreI32Shl2 {
                                idx,
                                val: r_val,
                                offset: off32,
                                src_off,
                            });
                        } else if let Some((base_reg, imm)) = fused_add_imm {
                            let val_tmp = base_tmp.max(base_reg) + 1;
                            let r_val =
                                mat(val_v.src, val_tmp, &mut max_slots, &mut ops, &mut consts);
                            match insn.opcode {
                                0x36 | 0x38 => ops.push(RegOp::StoreI32AddImm {
                                    addr: base_reg,
                                    val: r_val,
                                    imm,
                                    src_off,
                                }),
                                _ => ops.push(RegOp::StoreI32_8AddImm {
                                    addr: base_reg,
                                    val: r_val,
                                    imm,
                                    src_off,
                                }),
                            }
                        } else {
                            let r_addr =
                                mat(addr_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                            let fused_store_imm = if memory == 0
                                && mem0_unshared
                                && let VVal::Imm32(imm_val) = val_v.src
                            {
                                if matches!(insn.opcode, 0x36 | 0x38)
                                    && let Ok(off16) = u16::try_from(offset)
                                {
                                    ops.push(RegOp::StoreI32Imm {
                                        addr: r_addr,
                                        val: imm_val,
                                        offset: off16,
                                        src_off,
                                    });
                                    true
                                } else if insn.opcode == 0x3a
                                    && let Some(off32) = off32_opt
                                {
                                    ops.push(RegOp::StoreI32_8Imm {
                                        addr: r_addr,
                                        val: imm_val as u8,
                                        offset: off32,
                                        src_off,
                                    });
                                    true
                                } else {
                                    false
                                }
                            } else {
                                false
                            };
                            if !fused_store_imm {
                                let r_val = mat(
                                    val_v.src,
                                    base_tmp + 1,
                                    &mut max_slots,
                                    &mut ops,
                                    &mut consts,
                                );
                                if memory == 0
                                    && mem0_unshared
                                    && let Some(off32) = off32_opt
                                {
                                    match insn.opcode {
                                        0x36 | 0x38 => ops.push(RegOp::StoreI32 {
                                            addr: r_addr,
                                            val: r_val,
                                            offset: off32,
                                            src_off,
                                        }),
                                        0x37 | 0x39 => ops.push(RegOp::StoreI64 {
                                            addr: r_addr,
                                            val: r_val,
                                            offset: off32,
                                            src_off,
                                        }),
                                        0x3a => ops.push(RegOp::StoreI32_8 {
                                            addr: r_addr,
                                            val: r_val,
                                            offset: off32,
                                            src_off,
                                        }),
                                        0x3b => ops.push(RegOp::StoreI32_16 {
                                            addr: r_addr,
                                            val: r_val,
                                            offset: off32,
                                            src_off,
                                        }),
                                        _ => {
                                            let arg_idx = mem_args.len() as u32;
                                            mem_args.push(MemGenArg { memory, offset });
                                            ops.push(RegOp::MemGen {
                                                op: insn.opcode,
                                                addr: r_addr,
                                                val: r_val,
                                                arg_idx,
                                                src_off,
                                            });
                                        }
                                    }
                                } else {
                                    let arg_idx = mem_args.len() as u32;
                                    mem_args.push(MemGenArg { memory, offset });
                                    ops.push(RegOp::MemGen {
                                        op: insn.opcode,
                                        addr: r_addr,
                                        val: r_val,
                                        arg_idx,
                                        src_off,
                                    });
                                }
                            }
                        }
                    }
                } else {
                    let addr_v = vstack.pop()?;
                    let base_tmp = slot_top(&vstack);
                    let fast_mem32 = memory == 0 && mem0_unshared && !mem0_is_64;
                    let off32_opt = u32::try_from(offset).ok();
                    let lazy_fused = if fast_mem32 && let Some(off32) = off32_opt {
                        match (insn.opcode, addr_v.src) {
                            (0x28 | 0x2a, VVal::ShlImm { src: idx, shift: 2 }) => {
                                let (dst, consumed, is_tee) = try_direct_local_dst(
                                    pc,
                                    cur_block_ops,
                                    &mut vstack,
                                    &mut ops,
                                    ty,
                                );
                                ops.push(RegOp::LoadI32Shl2 {
                                    dst,
                                    idx,
                                    offset: off32,
                                    src_off,
                                });
                                Some((dst, consumed, is_tee))
                            }
                            (
                                0x28 | 0x2a,
                                VVal::AddShl {
                                    base,
                                    idx,
                                    shift: 2,
                                },
                            ) => {
                                let (dst, consumed, is_tee) = try_direct_local_dst(
                                    pc,
                                    cur_block_ops,
                                    &mut vstack,
                                    &mut ops,
                                    ty,
                                );
                                ops.push(RegOp::LoadI32Shl2Add {
                                    dst,
                                    base,
                                    idx,
                                    offset: off32,
                                    src_off,
                                });
                                Some((dst, consumed, is_tee))
                            }
                            (
                                0x29 | 0x2b,
                                VVal::AddShl {
                                    base,
                                    idx,
                                    shift: 3,
                                },
                            ) => {
                                let (dst, consumed, is_tee) = try_direct_local_dst(
                                    pc,
                                    cur_block_ops,
                                    &mut vstack,
                                    &mut ops,
                                    ty,
                                );
                                ops.push(RegOp::LoadI64Shl3Add {
                                    dst,
                                    base,
                                    idx,
                                    offset: off32,
                                    src_off,
                                });
                                Some((dst, consumed, is_tee))
                            }
                            _ => None,
                        }
                    } else {
                        None
                    };
                    let (dst, consumed, is_tee) = if let Some(res) = lazy_fused {
                        res
                    } else {
                        let r_addr =
                            mat(addr_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                        let (dst, consumed, is_tee) =
                            try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, ty);
                        if memory == 0
                            && mem0_unshared
                            && let Some(off32) = off32_opt
                        {
                            let can_fuse_addr = !mem0_is_64
                                && matches!(insn.opcode, 0x28 | 0x29 | 0x2a | 0x2b | 0x2d)
                                && r_addr >= local_reg_slots
                                && ops.len() > cur_block_start_ip;
                            let fused_shl2 = if can_fuse_addr
                                && matches!(insn.opcode, 0x28 | 0x2a)
                                && let Some(RegOp::I32ShlImm {
                                    dst: shl_dst,
                                    src: idx,
                                    shift: 2,
                                }) = ops.last().copied()
                                && shl_dst == r_addr
                            {
                                ops.pop();
                                Some(idx)
                            } else {
                                None
                            };
                            let fused_addr = if fused_shl2.is_none()
                                && can_fuse_addr
                                && let Some(RegOp::I32Add { dst: add_dst, a, b }) =
                                    ops.last().copied()
                                && add_dst == r_addr
                            {
                                ops.pop();
                                Some((a, b))
                            } else {
                                None
                            };
                            let fused_imm = if fused_shl2.is_none()
                                && fused_addr.is_none()
                                && can_fuse_addr
                                && matches!(insn.opcode, 0x28 | 0x2a | 0x2d)
                                && off32 == 0
                                && let Some(RegOp::I32AddImm {
                                    dst: add_dst,
                                    src,
                                    imm,
                                }) = ops.last().copied()
                                && add_dst == r_addr
                            {
                                ops.pop();
                                Some((src, imm as u32))
                            } else {
                                None
                            };
                            match (insn.opcode, fused_shl2, fused_addr, fused_imm) {
                                (0x28 | 0x2a, Some(idx), _, _) => ops.push(RegOp::LoadI32Shl2 {
                                    dst,
                                    idx,
                                    offset: off32,
                                    src_off,
                                }),
                                (0x28 | 0x2a, None, Some((a, b)), _) => {
                                    ops.push(RegOp::LoadI32AddAddr {
                                        dst,
                                        a,
                                        b,
                                        offset: off32,
                                        src_off,
                                    })
                                }
                                (0x29 | 0x2b, None, Some((a, b)), _) => {
                                    ops.push(RegOp::LoadI64AddAddr {
                                        dst,
                                        a,
                                        b,
                                        offset: off32,
                                        src_off,
                                    })
                                }
                                (0x2d, None, Some((a, b)), _) => ops.push(RegOp::LoadU8AddAddr {
                                    dst,
                                    a,
                                    b,
                                    offset: off32,
                                    src_off,
                                }),
                                (0x28 | 0x2a, None, None, Some((base, imm))) => {
                                    ops.push(RegOp::LoadI32AddImm {
                                        dst,
                                        addr: base,
                                        imm,
                                        src_off,
                                    })
                                }
                                (0x2d, None, None, Some((base, imm))) => {
                                    ops.push(RegOp::LoadU8AddImm {
                                        dst,
                                        addr: base,
                                        imm,
                                        src_off,
                                    })
                                }
                                (0x28 | 0x2a, None, None, None) => ops.push(RegOp::LoadI32 {
                                    dst,
                                    addr: r_addr,
                                    offset: off32,
                                    src_off,
                                }),
                                (0x29 | 0x2b, None, None, None) => ops.push(RegOp::LoadI64 {
                                    dst,
                                    addr: r_addr,
                                    offset: off32,
                                    src_off,
                                }),
                                (0x2d, None, None, None) => ops.push(RegOp::LoadI32U8 {
                                    dst,
                                    addr: r_addr,
                                    offset: off32,
                                    src_off,
                                }),
                                (0x2f, None, None, None) => ops.push(RegOp::LoadI32U16 {
                                    dst,
                                    addr: r_addr,
                                    offset: off32,
                                    src_off,
                                }),
                                _ => {
                                    let arg_idx = mem_args.len() as u32;
                                    mem_args.push(MemGenArg { memory, offset });
                                    ops.push(RegOp::MemGen {
                                        op: insn.opcode,
                                        addr: r_addr,
                                        val: dst,
                                        arg_idx,
                                        src_off,
                                    });
                                }
                            }
                        } else {
                            let arg_idx = mem_args.len() as u32;
                            mem_args.push(MemGenArg { memory, offset });
                            ops.push(RegOp::MemGen {
                                op: insn.opcode,
                                addr: r_addr,
                                val: dst,
                                arg_idx,
                                src_off,
                            });
                        }
                        (dst, consumed, is_tee)
                    };
                    finish_dst(
                        dst,
                        consumed,
                        is_tee,
                        ty,
                        &mut vstack,
                        &mut max_slots,
                        &mut max_ref_slots,
                        &mut cur_block_ops,
                        &mut pc,
                    );
                }
            }
            0x3f => {
                // memory.size
                let Immediate::Index(mem) = insn.immediate else {
                    return None;
                };
                let is64 = declared_memory(module, mem)?.index_type == IndexType::I64;
                let ty = if is64 { FastType::I64 } else { FastType::I32 };
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, ty);
                ops.push(RegOp::MemSize { dst, mem });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    ty,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0x40 => {
                // memory.grow
                let Immediate::Index(mem) = insn.immediate else {
                    return None;
                };
                let is64 = declared_memory(module, mem)?.index_type == IndexType::I64;
                let ty = if is64 { FastType::I64 } else { FastType::I32 };
                let delta_v = vstack.pop()?;
                let r_delta = mat(
                    delta_v.src,
                    slot_top(&vstack),
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, ty);
                ops.push(RegOp::MemGrow {
                    dst,
                    delta: r_delta,
                    mem,
                    src_off,
                });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    ty,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xfc08 => {
                // memory.init data_seg mem
                let Immediate::Pair(seg, mem) = insn.immediate else {
                    return None;
                };
                let len_v = vstack.pop()?;
                let src_v = vstack.pop()?;
                let dst_v = vstack.pop()?;
                let base_tmp = slot_top(&vstack);
                let r_dst = mat(dst_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                let r_src = mat(
                    src_v.src,
                    base_tmp + 1,
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let r_len = mat(
                    len_v.src,
                    base_tmp + 2,
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let arg_idx = u16::try_from(bulk_args.len()).ok()?;
                bulk_args.push(BulkMemArg {
                    dst_mem: mem,
                    src_mem: seg,
                });
                ops.push(RegOp::MemBulkGen {
                    kind: 2,
                    src_off,
                    dst: r_dst,
                    src_or_val: r_src,
                    len: r_len,
                    arg_idx,
                });
            }
            0xfc09 => {
                // data.drop data_seg
                let Immediate::Index(seg) = insn.immediate else {
                    return None;
                };
                let arg_idx = u16::try_from(bulk_args.len()).ok()?;
                bulk_args.push(BulkMemArg {
                    dst_mem: seg,
                    src_mem: 0,
                });
                ops.push(RegOp::MemBulkGen {
                    kind: 3,
                    src_off,
                    dst: 0,
                    src_or_val: 0,
                    len: 0,
                    arg_idx,
                });
            }
            0xfc0a => {
                // memory.copy dst_mem src_mem
                let Immediate::Pair(dst_mem, src_mem) = insn.immediate else {
                    return None;
                };
                let len_v = vstack.pop()?;
                let src_v = vstack.pop()?;
                let dst_v = vstack.pop()?;
                let base_tmp = slot_top(&vstack);
                let r_dst = mat(dst_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                let r_src = mat(
                    src_v.src,
                    base_tmp + 1,
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let r_len = mat(
                    len_v.src,
                    base_tmp + 2,
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                if dst_mem == 0 && src_mem == 0 && mem0_unshared {
                    ops.push(RegOp::MemCopy0 {
                        dst: r_dst,
                        src: r_src,
                        len: r_len,
                        src_off,
                    });
                } else {
                    let arg_idx = u16::try_from(bulk_args.len()).ok()?;
                    bulk_args.push(BulkMemArg { dst_mem, src_mem });
                    ops.push(RegOp::MemBulkGen {
                        kind: 0,
                        src_off,
                        dst: r_dst,
                        src_or_val: r_src,
                        len: r_len,
                        arg_idx,
                    });
                }
            }
            0xfc0b => {
                // memory.fill mem
                let Immediate::Index(mem) = insn.immediate else {
                    return None;
                };
                let len_v = vstack.pop()?;
                let val_v = vstack.pop()?;
                let dst_v = vstack.pop()?;
                let base_tmp = slot_top(&vstack);
                let r_dst = mat(dst_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                let r_val = mat(
                    val_v.src,
                    base_tmp + 1,
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let r_len = mat(
                    len_v.src,
                    base_tmp + 2,
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                if mem == 0 && mem0_unshared {
                    ops.push(RegOp::MemFill0 {
                        dst: r_dst,
                        val: r_val,
                        len: r_len,
                        src_off,
                    });
                } else {
                    let arg_idx = u16::try_from(bulk_args.len()).ok()?;
                    bulk_args.push(BulkMemArg {
                        dst_mem: mem,
                        src_mem: mem,
                    });
                    ops.push(RegOp::MemBulkGen {
                        kind: 1,
                        src_off,
                        dst: r_dst,
                        src_or_val: r_val,
                        len: r_len,
                        arg_idx,
                    });
                }
            }
            0xfc0c => {
                // table.init elem_seg table
                let Immediate::Pair(elem, tbl) = insn.immediate else {
                    return None;
                };
                let len_v = vstack.pop()?;
                let src_v = vstack.pop()?;
                let dst_v = vstack.pop()?;
                let base_tmp = slot_top(&vstack);
                let r_dst = mat(dst_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                let r_src = mat(
                    src_v.src,
                    base_tmp + 1,
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let r_len = mat(
                    len_v.src,
                    base_tmp + 2,
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let arg_idx = u16::try_from(bulk_args.len()).ok()?;
                bulk_args.push(BulkMemArg {
                    dst_mem: tbl,
                    src_mem: elem,
                });
                ops.push(RegOp::MemBulkGen {
                    kind: 4,
                    src_off,
                    dst: r_dst,
                    src_or_val: r_src,
                    len: r_len,
                    arg_idx,
                });
            }
            0xfc0d => {
                // elem.drop elem_seg
                let Immediate::Index(elem) = insn.immediate else {
                    return None;
                };
                let arg_idx = u16::try_from(bulk_args.len()).ok()?;
                bulk_args.push(BulkMemArg {
                    dst_mem: elem,
                    src_mem: 0,
                });
                ops.push(RegOp::MemBulkGen {
                    kind: 5,
                    src_off,
                    dst: 0,
                    src_or_val: 0,
                    len: 0,
                    arg_idx,
                });
            }
            0xfc0e => {
                // table.copy dst_tbl src_tbl
                let Immediate::Pair(dst_tbl, src_tbl) = insn.immediate else {
                    return None;
                };
                let len_v = vstack.pop()?;
                let src_v = vstack.pop()?;
                let dst_v = vstack.pop()?;
                let base_tmp = slot_top(&vstack);
                let r_dst = mat(dst_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                let r_src = mat(
                    src_v.src,
                    base_tmp + 1,
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let r_len = mat(
                    len_v.src,
                    base_tmp + 2,
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let arg_idx = u16::try_from(bulk_args.len()).ok()?;
                bulk_args.push(BulkMemArg {
                    dst_mem: dst_tbl,
                    src_mem: src_tbl,
                });
                ops.push(RegOp::MemBulkGen {
                    kind: 6,
                    src_off,
                    dst: r_dst,
                    src_or_val: r_src,
                    len: r_len,
                    arg_idx,
                });
            }
            0xfc0f => {
                // table.grow table
                let Immediate::Index(table) = insn.immediate else {
                    return None;
                };
                let is64 = declared_table(module, table)?.index_type == IndexType::I64;
                let ty = if is64 { FastType::I64 } else { FastType::I32 };
                let delta_v = vstack.pop()?;
                let val_v = vstack.pop()?;
                let (VVal::Slot(r_val) | VVal::Local(r_val)) = val_v.src else {
                    return None;
                };
                let r_delta = mat(
                    delta_v.src,
                    slot_top(&vstack),
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, ty);
                ops.push(RegOp::TableGrow {
                    dst,
                    val: r_val,
                    delta: r_delta,
                    table,
                });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    ty,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xfc10 => {
                // table.size table
                let Immediate::Index(table) = insn.immediate else {
                    return None;
                };
                let is64 = declared_table(module, table)?.index_type == IndexType::I64;
                let ty = if is64 { FastType::I64 } else { FastType::I32 };
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, ty);
                ops.push(RegOp::TableSize { dst, table });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    ty,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xfc11 => {
                // table.fill table
                let Immediate::Index(table) = insn.immediate else {
                    return None;
                };
                let len_v = vstack.pop()?;
                let val_v = vstack.pop()?;
                let dst_v = vstack.pop()?;
                let (VVal::Slot(r_val) | VVal::Local(r_val)) = val_v.src else {
                    return None;
                };
                let base_tmp = slot_top(&vstack);
                let r_dst = mat(dst_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                let r_len = mat(
                    len_v.src,
                    base_tmp + 1,
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                ops.push(RegOp::TableFill {
                    dst: r_dst,
                    val: r_val,
                    len: r_len,
                    table,
                    src_off,
                });
            }
            0xfc13..=0xfc16 => {
                // wide-arithmetic: i64.add128, i64.sub128, i64.mul_wide_s, i64.mul_wide_u
                let kind = (insn.opcode - 0xfc13) as u8;
                let argc = if kind < 2 { 4usize } else { 2usize };
                flush_all(&mut vstack, &mut ops, &mut consts);
                let arg_start = vstack.len().checked_sub(argc)?;
                let base = vstack[arg_start].slot_off;
                vstack.truncate(arg_start);
                ops.push(RegOp::WideArith { kind, base });
                vstack.push(VSlot {
                    src: VVal::Slot(base),
                    slot_off: base,
                    ty: FastType::I64,
                });
                vstack.push(VSlot {
                    src: VVal::Slot(base + 1),
                    slot_off: base + 1,
                    ty: FastType::I64,
                });
                max_slots = max_slots.max(base as usize + 2);
            }
            0x41 => {
                let Immediate::I32(v) = insn.immediate else {
                    return None;
                };
                let slot_off = slot_top(&vstack);
                vstack.push(VSlot {
                    src: VVal::Imm32(v as u32),
                    slot_off,
                    ty: FastType::I32,
                });
                max_slots = max_slots.max(slot_off as usize + 1);
            }
            0x42 => {
                let Immediate::I64(v) = insn.immediate else {
                    return None;
                };
                let slot_off = slot_top(&vstack);
                vstack.push(VSlot {
                    src: VVal::Imm64(v as u64),
                    slot_off,
                    ty: FastType::I64,
                });
                max_slots = max_slots.max(slot_off as usize + 1);
            }
            0x43 => {
                let Immediate::F32(v) = insn.immediate else {
                    return None;
                };
                let slot_off = slot_top(&vstack);
                vstack.push(VSlot {
                    src: VVal::Imm32(v),
                    slot_off,
                    ty: FastType::F32,
                });
                max_slots = max_slots.max(slot_off as usize + 1);
            }
            0x44 => {
                let Immediate::F64(v) = insn.immediate else {
                    return None;
                };
                let slot_off = slot_top(&vstack);
                vstack.push(VSlot {
                    src: VVal::Imm64(v),
                    slot_off,
                    ty: FastType::F64,
                });
                max_slots = max_slots.max(slot_off as usize + 1);
            }
            0x45..=0xc4 | 0xfc00..=0xfc07 => {
                let (_in_ty, raw_res_ty, is_binary) = ir::numeric_signature(insn.opcode)?;
                let res_ty = fast_from_numeric(raw_res_ty);
                if !is_binary {
                    let a_v = vstack.pop()?;
                    // Peephole: `i32.eqz` followed by `br_if` (arity 0) or `if`!
                    if insn.opcode == 0x45
                        && pc + 1 < n
                        && !is_block_start[pc + 1]
                        && cur_block_ops < MAX_BLOCK_OPS
                    {
                        let next_insn = &code.instructions[pc + 1];
                        if next_insn.opcode == 0x0d
                            && let Immediate::Index(depth) = next_insn.immediate
                            && (depth as usize) < labels.len()
                        {
                            let l_idx = labels.len() - 1 - depth as usize;
                            let arity = if labels[l_idx].loop_ {
                                labels[l_idx].params.len()
                            } else {
                                labels[l_idx].results.len()
                            };
                            if arity == 0 {
                                let target_pc = if labels[l_idx].loop_ {
                                    labels[l_idx].start
                                } else {
                                    labels[l_idx].end + 1
                                };
                                flush_all(&mut vstack, &mut ops, &mut consts);
                                let ra = mat(
                                    a_v.src,
                                    slot_top(&vstack),
                                    &mut max_slots,
                                    &mut ops,
                                    &mut consts,
                                );
                                let br_ip = ops.len();
                                ops.push(RegOp::BrIfZero {
                                    cond: ra,
                                    target: 0,
                                });
                                branch_patches.push((br_ip, target_pc));
                                cur_block_ops += 1;
                                pc += 1;
                                close_block(
                                    &mut in_block,
                                    &mut cur_block_ip,
                                    &mut cur_block_meta,
                                    &mut cur_block_ops,
                                    &mut ops,
                                    &mut blocks,
                                );
                                pc += 1;
                                continue;
                            }
                        } else if next_insn.opcode == 0x04 {
                            let (params, results) = block_sig(module, &next_insn.immediate)?;
                            let param_slots = params.iter().map(|t| t.slots()).sum();
                            let param_ref_slots = params.iter().map(|t| t.ref_slots()).sum();
                            let result_slots = results.iter().map(|t| t.slots()).sum();
                            let result_ref_slots = results.iter().map(|t| t.ref_slots()).sum();
                            let (end, other) = module.data.control_get(body, pc + 1)?;
                            flush_all(&mut vstack, &mut ops, &mut consts);
                            let ra = mat(
                                a_v.src,
                                slot_top(&vstack),
                                &mut max_slots,
                                &mut ops,
                                &mut consts,
                            );
                            let br_ip = ops.len();
                            // `if (i32.eqz ra)` jumps to false branch when `ra != 0`!
                            ops.push(RegOp::BrIf {
                                cond: ra,
                                target: 0,
                            });
                            let base_height = vstack.len().checked_sub(params.len())?;
                            let base_slot = slot_top(&vstack[..base_height]);
                            let base_ref_slot = ref_top(&vstack[..base_height]);
                            let prefix = copy_prefix(&vstack, base_height, &mut prefix_copies)?;
                            labels.try_reserve(1).ok()?;
                            labels.push(CompileLabel {
                                try_table_pc: None,
                                try_start_ip: 0,
                                try_catches: Vec::new(),
                                start: pc + 2,
                                end,
                                other,
                                loop_: false,
                                base_height,
                                base_slot,
                                base_ref_slot,
                                prefix,
                                params,
                                results,
                                param_slots,
                                param_ref_slots,
                                result_slots,
                                result_ref_slots,
                                parent_dead: false,
                            });
                            max_label_depth = max_label_depth.max(labels.len());
                            let false_pc = other.map_or(end, |e| e + 1);
                            branch_patches.push((br_ip, false_pc));
                            cur_block_ops += 1;
                            pc += 1;
                            close_block(
                                &mut in_block,
                                &mut cur_block_ip,
                                &mut cur_block_meta,
                                &mut cur_block_ops,
                                &mut ops,
                                &mut blocks,
                            );
                            pc += 1;
                            continue;
                        }
                    }
                    let ra = mat(
                        a_v.src,
                        slot_top(&vstack),
                        &mut max_slots,
                        &mut ops,
                        &mut consts,
                    );
                    let (dst, consumed, is_tee) =
                        try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, res_ty);
                    match insn.opcode {
                        0x45 => ops.push(RegOp::I32Eqz { dst, src: ra }),
                        0xa7 | 0xad => ops.push(RegOp::I32WrapI64 { dst, src: ra }),
                        0xac => ops.push(RegOp::I64ExtendI32S { dst, src: ra }),
                        _ => ops.push(RegOp::Unary {
                            op: insn.opcode,
                            dst,
                            src: ra,
                            src_off,
                        }),
                    }
                    finish_dst(
                        dst,
                        consumed,
                        is_tee,
                        res_ty,
                        &mut vstack,
                        &mut max_slots,
                        &mut max_ref_slots,
                        &mut cur_block_ops,
                        &mut pc,
                    );
                } else {
                    let b_v = vstack.pop()?;
                    let a_v = vstack.pop()?;

                    // Peephole 1: `i32` compare (`0x46..=0x4f`) or `i64` compare (`0x51..=0x5a`)
                    // + `br_if` (arity 0) or `if`!
                    if ((0x46..=0x4f).contains(&insn.opcode)
                        || (0x51..=0x5a).contains(&insn.opcode))
                        && pc + 1 < n
                        && !is_block_start[pc + 1]
                        && cur_block_ops < MAX_BLOCK_OPS
                    {
                        let is_i64_cmp = insn.opcode >= 0x51;
                        let cmp = (insn.opcode - if is_i64_cmp { 0x51 } else { 0x46 }) as u8;
                        let next_insn = &code.instructions[pc + 1];
                        if next_insn.opcode == 0x0d
                            && let Immediate::Index(depth) = next_insn.immediate
                            && (depth as usize) < labels.len()
                        {
                            let l_idx = labels.len() - 1 - depth as usize;
                            let arity = if labels[l_idx].loop_ {
                                labels[l_idx].params.len()
                            } else {
                                labels[l_idx].results.len()
                            };
                            if arity == 0 {
                                let target_pc = if labels[l_idx].loop_ {
                                    labels[l_idx].start
                                } else {
                                    labels[l_idx].end + 1
                                };
                                flush_all(&mut vstack, &mut ops, &mut consts);
                                let base_tmp = slot_top(&vstack);
                                let br_ip = if is_i64_cmp {
                                    let ra = mat(
                                        a_v.src,
                                        base_tmp,
                                        &mut max_slots,
                                        &mut ops,
                                        &mut consts,
                                    );
                                    let rb = mat(
                                        b_v.src,
                                        base_tmp + 1,
                                        &mut max_slots,
                                        &mut ops,
                                        &mut consts,
                                    );
                                    let ip = ops.len();
                                    ops.push(RegOp::I64CmpBrIf {
                                        cmp,
                                        a: ra,
                                        b: rb,
                                        target: 0,
                                    });
                                    ip
                                } else if let Some((var_src, eff_cmp, imm)) =
                                    if let VVal::Imm32(imm) = b_v.src {
                                        Some((a_v.src, cmp, imm))
                                    } else if let VVal::Imm32(imm) = a_v.src {
                                        Some((b_v.src, swap_i32_cmp(cmp), imm))
                                    } else {
                                        None
                                    }
                                {
                                    let ra = mat(
                                        var_src,
                                        base_tmp,
                                        &mut max_slots,
                                        &mut ops,
                                        &mut consts,
                                    );
                                    if ops.len() > cur_block_start_ip
                                        && let Some(step) = last_inc_step(&ops, ra)
                                    {
                                        if eff_cmp == 1 && imm == 0 {
                                            ops.pop();
                                            let ip = ops.len();
                                            ops.push(RegOp::I32IncBrIfNonZero {
                                                reg: ra,
                                                step,
                                                target: 0,
                                            });
                                            ip
                                        } else if let Ok(step8) = i8::try_from(step)
                                            && let Some(imm16) = encode_cmp_imm16(eff_cmp, imm)
                                        {
                                            ops.pop();
                                            let ip = ops.len();
                                            ops.push(RegOp::I32IncCmpImmBrIf {
                                                cmp: eff_cmp,
                                                step: step8,
                                                reg: ra,
                                                imm: imm16,
                                                target: 0,
                                            });
                                            ip
                                        } else {
                                            let ip = ops.len();
                                            ops.push(RegOp::I32CmpImmBrIf {
                                                cmp: eff_cmp,
                                                a: ra,
                                                imm: imm as i32,
                                                target: 0,
                                            });
                                            ip
                                        }
                                    } else {
                                        let ip = ops.len();
                                        ops.push(RegOp::I32CmpImmBrIf {
                                            cmp: eff_cmp,
                                            a: ra,
                                            imm: imm as i32,
                                            target: 0,
                                        });
                                        ip
                                    }
                                } else {
                                    let ra = mat(
                                        a_v.src,
                                        base_tmp,
                                        &mut max_slots,
                                        &mut ops,
                                        &mut consts,
                                    );
                                    let rb = mat(
                                        b_v.src,
                                        base_tmp + 1,
                                        &mut max_slots,
                                        &mut ops,
                                        &mut consts,
                                    );
                                    if matches!(cmp, 1..=3)
                                        && rb != ra
                                        && ops.len() > cur_block_start_ip
                                        && let Some(step_i32) = last_inc_step(&ops, ra)
                                        && let Ok(step) = i16::try_from(step_i32)
                                    {
                                        ops.pop();
                                        let ip = ops.len();
                                        match cmp {
                                            3 => ops.push(RegOp::I32IncLtUBrIf {
                                                reg: ra,
                                                limit: rb,
                                                step,
                                                target: 0,
                                            }),
                                            2 => ops.push(RegOp::I32IncLtSBrIf {
                                                reg: ra,
                                                limit: rb,
                                                step,
                                                target: 0,
                                            }),
                                            _ => ops.push(RegOp::I32IncNeBrIf {
                                                reg: ra,
                                                limit: rb,
                                                step,
                                                target: 0,
                                            }),
                                        }
                                        ip
                                    } else {
                                        let ip = ops.len();
                                        ops.push(RegOp::I32CmpBrIf {
                                            cmp,
                                            a: ra,
                                            b: rb,
                                            target: 0,
                                        });
                                        ip
                                    }
                                };
                                branch_patches.push((br_ip, target_pc));
                                cur_block_ops += 1;
                                pc += 1;
                                close_block(
                                    &mut in_block,
                                    &mut cur_block_ip,
                                    &mut cur_block_meta,
                                    &mut cur_block_ops,
                                    &mut ops,
                                    &mut blocks,
                                );
                                pc += 1;
                                continue;
                            }
                        } else if next_insn.opcode == 0x04 {
                            let (params, results) = block_sig(module, &next_insn.immediate)?;
                            let param_slots = params.iter().map(|t| t.slots()).sum();
                            let param_ref_slots = params.iter().map(|t| t.ref_slots()).sum();
                            let result_slots = results.iter().map(|t| t.slots()).sum();
                            let result_ref_slots = results.iter().map(|t| t.ref_slots()).sum();
                            let (end, other) = module.data.control_get(body, pc + 1)?;
                            flush_all(&mut vstack, &mut ops, &mut consts);
                            let base_tmp = slot_top(&vstack);
                            let inv = invert_i32_cmp(cmp);
                            let br_ip = if is_i64_cmp {
                                let ra =
                                    mat(a_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                                let rb = mat(
                                    b_v.src,
                                    base_tmp + 1,
                                    &mut max_slots,
                                    &mut ops,
                                    &mut consts,
                                );
                                let ip = ops.len();
                                ops.push(RegOp::I64CmpBrIf {
                                    cmp: inv,
                                    a: ra,
                                    b: rb,
                                    target: 0,
                                });
                                ip
                            } else if let VVal::Imm32(imm) = b_v.src {
                                let ra =
                                    mat(a_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                                let ip = ops.len();
                                ops.push(RegOp::I32CmpImmBrIf {
                                    cmp: inv,
                                    a: ra,
                                    imm: imm as i32,
                                    target: 0,
                                });
                                ip
                            } else {
                                let ra =
                                    mat(a_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                                let rb = mat(
                                    b_v.src,
                                    base_tmp + 1,
                                    &mut max_slots,
                                    &mut ops,
                                    &mut consts,
                                );
                                let ip = ops.len();
                                ops.push(RegOp::I32CmpBrIf {
                                    cmp: inv,
                                    a: ra,
                                    b: rb,
                                    target: 0,
                                });
                                ip
                            };
                            let base_height = vstack.len().checked_sub(params.len())?;
                            let base_slot = slot_top(&vstack[..base_height]);
                            let base_ref_slot = ref_top(&vstack[..base_height]);
                            let prefix = copy_prefix(&vstack, base_height, &mut prefix_copies)?;
                            labels.try_reserve(1).ok()?;
                            labels.push(CompileLabel {
                                try_table_pc: None,
                                try_start_ip: 0,
                                try_catches: Vec::new(),
                                start: pc + 2,
                                end,
                                other,
                                loop_: false,
                                base_height,
                                base_slot,
                                base_ref_slot,
                                prefix,
                                params,
                                results,
                                param_slots,
                                param_ref_slots,
                                result_slots,
                                result_ref_slots,
                                parent_dead: false,
                            });
                            max_label_depth = max_label_depth.max(labels.len());
                            let false_pc = other.map_or(end, |e| e + 1);
                            branch_patches.push((br_ip, false_pc));
                            cur_block_ops += 1;
                            pc += 1;
                            close_block(
                                &mut in_block,
                                &mut cur_block_ip,
                                &mut cur_block_meta,
                                &mut cur_block_ops,
                                &mut ops,
                                &mut blocks,
                            );
                            pc += 1;
                            continue;
                        }
                    }

                    // Constant-fold pure i32-i32 constant operations at compile time!
                    if let (VVal::Imm32(ca), VVal::Imm32(cb)) = (a_v.src, b_v.src)
                        && let Some(folded) = fold_i32_bin(insn.opcode, ca, cb)
                    {
                        let slot_off = slot_top(&vstack);
                        vstack.push(VSlot {
                            src: VVal::Imm32(folded),
                            slot_off,
                            ty: FastType::I32,
                        });
                        max_slots = max_slots.max(slot_off as usize + 1);
                        pc += 1;
                        continue;
                    }

                    // Lazy scaled-address expressions over local registers (`local << 2|3` and
                    // `local_base + (local_idx << 2|3)`) for zero-overhead fused indexed loads/stores!
                    let next_is_local_set = pc + 1 < n
                        && !is_block_start[pc + 1]
                        && cur_block_ops < MAX_BLOCK_OPS
                        && matches!(code.instructions[pc + 1].opcode, 0x21 | 0x22);
                    if !next_is_local_set {
                        let lazy_expr = match (insn.opcode, a_v.src, b_v.src) {
                            (0x74, VVal::Local(src), VVal::Imm32(c)) if matches!(c & 31, 2 | 3) => {
                                Some(VVal::ShlImm {
                                    src,
                                    shift: (c & 31) as u8,
                                })
                            }
                            (0x6c, VVal::Local(src), VVal::Imm32(4 | 8))
                            | (0x6c, VVal::Imm32(4 | 8), VVal::Local(src)) => {
                                let shift = if matches!(b_v.src, VVal::Imm32(4))
                                    || matches!(a_v.src, VVal::Imm32(4))
                                {
                                    2u8
                                } else {
                                    3u8
                                };
                                Some(VVal::ShlImm { src, shift })
                            }
                            (
                                0x6a,
                                VVal::Local(base),
                                VVal::ShlImm {
                                    src: idx,
                                    shift: shift @ (2 | 3),
                                },
                            )
                            | (
                                0x6a,
                                VVal::ShlImm {
                                    src: idx,
                                    shift: shift @ (2 | 3),
                                },
                                VVal::Local(base),
                            ) => Some(VVal::AddShl { base, idx, shift }),
                            _ => None,
                        };
                        if let Some(expr) = lazy_expr {
                            let slot_off = slot_top(&vstack);
                            vstack.push(VSlot {
                                src: expr,
                                slot_off,
                                ty: FastType::I32,
                            });
                            max_slots = max_slots.max(slot_off as usize + 1);
                            pc += 1;
                            continue;
                        }
                    }

                    let (dst, consumed, is_tee) =
                        try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, res_ty);
                    let base_tmp = slot_top(&vstack);

                    // Immediate-RHS (or commutative LHS) superinstructions for i32/i64/f64 ALU!
                    let emitted_imm = match (insn.opcode, a_v.src, b_v.src) {
                        (0x6a, a, VVal::Imm32(c)) | (0x6a, VVal::Imm32(c), a) => {
                            let ra = mat(a, base_tmp, &mut max_slots, &mut ops, &mut consts);
                            ops.push(RegOp::I32AddImm {
                                dst,
                                src: ra,
                                imm: c as i32,
                            });
                            true
                        }
                        (0x6b, a, VVal::Imm32(c)) => {
                            let ra = mat(a, base_tmp, &mut max_slots, &mut ops, &mut consts);
                            ops.push(RegOp::I32SubImm {
                                dst,
                                src: ra,
                                imm: c as i32,
                            });
                            true
                        }
                        (0x6c, a, VVal::Imm32(c)) | (0x6c, VVal::Imm32(c), a) => {
                            let ra = mat(a, base_tmp, &mut max_slots, &mut ops, &mut consts);
                            if c > 1 && c.is_power_of_two() {
                                ops.push(RegOp::I32ShlImm {
                                    dst,
                                    src: ra,
                                    shift: c.trailing_zeros(),
                                });
                            } else {
                                ops.push(RegOp::I32MulImm {
                                    dst,
                                    src: ra,
                                    imm: c as i32,
                                });
                            }
                            true
                        }
                        (0x6e, a, VVal::Imm32(c)) if c != 0 => {
                            let ra = mat(a, base_tmp, &mut max_slots, &mut ops, &mut consts);
                            if c == 1 {
                                if dst != ra {
                                    ops.push(RegOp::Mov { dst, src: ra });
                                }
                            } else if c.is_power_of_two() {
                                ops.push(RegOp::I32ShrUImm {
                                    dst,
                                    src: ra,
                                    shift: c.trailing_zeros(),
                                });
                            } else {
                                // Exact Lemire 64-bit reciprocal for all `u32 / c` (non-power-of-two c >= 3).
                                let magic = (u64::MAX / u64::from(c)) + 1;
                                let cidx = push_const(&mut consts, magic);
                                ops.push(RegOp::I32DivUConst { dst, src: ra, cidx });
                            }
                            true
                        }
                        (0x70, a, VVal::Imm32(c)) if c != 0 => {
                            let ra = mat(a, base_tmp, &mut max_slots, &mut ops, &mut consts);
                            if c == 1 {
                                ops.push(RegOp::Const32 { dst, val: 0 });
                            } else if c.is_power_of_two() {
                                ops.push(RegOp::I32AndImm {
                                    dst,
                                    src: ra,
                                    imm: c - 1,
                                });
                            } else {
                                ops.push(RegOp::I32RemUImm {
                                    dst,
                                    src: ra,
                                    imm: c,
                                });
                            }
                            true
                        }
                        (0x71, a, VVal::Imm32(c)) | (0x71, VVal::Imm32(c), a) => {
                            let ra = mat(a, base_tmp, &mut max_slots, &mut ops, &mut consts);
                            ops.push(RegOp::I32AndImm {
                                dst,
                                src: ra,
                                imm: c,
                            });
                            true
                        }
                        (0x72, a, VVal::Imm32(c)) | (0x72, VVal::Imm32(c), a) => {
                            let ra = mat(a, base_tmp, &mut max_slots, &mut ops, &mut consts);
                            ops.push(RegOp::I32OrImm {
                                dst,
                                src: ra,
                                imm: c,
                            });
                            true
                        }
                        (0x73, a, VVal::Imm32(c)) | (0x73, VVal::Imm32(c), a) => {
                            let ra = mat(a, base_tmp, &mut max_slots, &mut ops, &mut consts);
                            ops.push(RegOp::I32XorImm {
                                dst,
                                src: ra,
                                imm: c,
                            });
                            true
                        }
                        (0x74, a, VVal::Imm32(c)) => {
                            let ra = mat(a, base_tmp, &mut max_slots, &mut ops, &mut consts);
                            ops.push(RegOp::I32ShlImm {
                                dst,
                                src: ra,
                                shift: c,
                            });
                            true
                        }
                        (0x75, a, VVal::Imm32(c)) => {
                            let ra = mat(a, base_tmp, &mut max_slots, &mut ops, &mut consts);
                            ops.push(RegOp::I32ShrSImm {
                                dst,
                                src: ra,
                                shift: c,
                            });
                            true
                        }
                        (0x76, a, VVal::Imm32(c)) => {
                            let ra = mat(a, base_tmp, &mut max_slots, &mut ops, &mut consts);
                            ops.push(RegOp::I32ShrUImm {
                                dst,
                                src: ra,
                                shift: c,
                            });
                            true
                        }
                        (0x77, a, VVal::Imm32(c)) => {
                            let ra = mat(a, base_tmp, &mut max_slots, &mut ops, &mut consts);
                            ops.push(RegOp::I32RotlImm {
                                dst,
                                src: ra,
                                shift: c,
                            });
                            true
                        }
                        (0x78, a, VVal::Imm32(c)) => {
                            let ra = mat(a, base_tmp, &mut max_slots, &mut ops, &mut consts);
                            ops.push(RegOp::I32RotrImm {
                                dst,
                                src: ra,
                                shift: c,
                            });
                            true
                        }
                        (op @ 0x46..=0x4f, a, VVal::Imm32(c)) => {
                            let ra = mat(a, base_tmp, &mut max_slots, &mut ops, &mut consts);
                            ops.push(RegOp::I32CmpImm {
                                cmp: (op - 0x46) as u8,
                                dst,
                                a: ra,
                                imm: c as i32,
                            });
                            true
                        }
                        (0x7c, a, VVal::Imm64(c)) | (0x7c, VVal::Imm64(c), a)
                            if i32::try_from(c as i64).is_ok() =>
                        {
                            let ra = mat(a, base_tmp, &mut max_slots, &mut ops, &mut consts);
                            ops.push(RegOp::I64AddImm {
                                dst,
                                src: ra,
                                imm: c as i64 as i32,
                            });
                            true
                        }
                        (0xa0, a, VVal::Imm64(c)) | (0xa0, VVal::Imm64(c), a) => {
                            let ra = mat(a, base_tmp, &mut max_slots, &mut ops, &mut consts);
                            let cidx = push_const(&mut consts, c);
                            ops.push(RegOp::F64AddConst { dst, src: ra, cidx });
                            true
                        }
                        (0xa1, a, VVal::Imm64(c)) => {
                            let ra = mat(a, base_tmp, &mut max_slots, &mut ops, &mut consts);
                            let cidx = push_const(&mut consts, c);
                            ops.push(RegOp::F64SubConst { dst, src: ra, cidx });
                            true
                        }
                        (0xa2, a, VVal::Imm64(c)) | (0xa2, VVal::Imm64(c), a) => {
                            let ra = mat(a, base_tmp, &mut max_slots, &mut ops, &mut consts);
                            let cidx = push_const(&mut consts, c);
                            ops.push(RegOp::F64MulConst { dst, src: ra, cidx });
                            true
                        }
                        (0xa4, a, VVal::Imm64(c)) | (0xa4, VVal::Imm64(c), a) => {
                            let ra = mat(a, base_tmp, &mut max_slots, &mut ops, &mut consts);
                            let cidx = push_const(&mut consts, c);
                            ops.push(RegOp::F64MinConst { dst, src: ra, cidx });
                            true
                        }
                        (0xa5, a, VVal::Imm64(c)) | (0xa5, VVal::Imm64(c), a) => {
                            let ra = mat(a, base_tmp, &mut max_slots, &mut ops, &mut consts);
                            let cidx = push_const(&mut consts, c);
                            ops.push(RegOp::F64MaxConst { dst, src: ra, cidx });
                            true
                        }
                        _ => false,
                    };

                    if !emitted_imm {
                        let ra = mat(a_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                        let rb = mat(b_v.src, base_tmp + 1, &mut max_slots, &mut ops, &mut consts);
                        let in_cur_block = ops.len() > cur_block_start_ip;
                        let fused_load_add = if in_cur_block && insn.opcode == 0x6a {
                            match ops.last().copied() {
                                Some(RegOp::LoadI32U8 {
                                    dst: ldst,
                                    addr,
                                    offset,
                                    src_off: l_src_off,
                                }) if ldst >= local_reg_slots
                                    && ((rb == ldst && ra == dst) || (ra == ldst && rb == dst))
                                    && addr != dst =>
                                {
                                    ops.pop();
                                    ops.push(RegOp::LoadU8Add {
                                        acc: dst,
                                        addr,
                                        offset,
                                        src_off: l_src_off,
                                    });
                                    true
                                }
                                Some(RegOp::LoadU8AddImm {
                                    dst: ldst,
                                    addr,
                                    imm,
                                    src_off: l_src_off,
                                }) if ldst >= local_reg_slots
                                    && ((rb == ldst && ra == dst) || (ra == ldst && rb == dst))
                                    && addr != dst =>
                                {
                                    ops.pop();
                                    ops.push(RegOp::LoadU8AddImmAcc {
                                        acc: dst,
                                        addr,
                                        imm,
                                        src_off: l_src_off,
                                    });
                                    true
                                }
                                Some(RegOp::LoadI32 {
                                    dst: ldst,
                                    addr,
                                    offset,
                                    src_off: l_src_off,
                                }) if ldst >= local_reg_slots
                                    && ((rb == ldst && ra == dst) || (ra == ldst && rb == dst))
                                    && addr != dst =>
                                {
                                    ops.pop();
                                    ops.push(RegOp::LoadI32Add {
                                        acc: dst,
                                        addr,
                                        offset,
                                        src_off: l_src_off,
                                    });
                                    true
                                }
                                Some(RegOp::LoadI32Shl2Add {
                                    dst: ldst,
                                    base,
                                    idx,
                                    offset,
                                    src_off: l_src_off,
                                }) if ldst >= local_reg_slots
                                    && ((rb == ldst && ra == dst) || (ra == ldst && rb == dst))
                                    && base != dst
                                    && idx != dst =>
                                {
                                    ops.pop();
                                    ops.push(RegOp::LoadI32Shl2AddAcc {
                                        acc: dst,
                                        base,
                                        idx,
                                        offset,
                                        src_off: l_src_off,
                                    });
                                    true
                                }
                                _ => false,
                            }
                        } else if in_cur_block && insn.opcode == 0x92 {
                            match ops.last().copied() {
                                Some(RegOp::F32Mul {
                                    dst: mtmp,
                                    a: ma,
                                    b: mb,
                                }) if mtmp >= local_reg_slots && rb == mtmp && ra != mtmp => {
                                    ops.pop();
                                    ops.push(RegOp::F32MulAdd {
                                        dst,
                                        acc: ra,
                                        a: ma,
                                        b: mb,
                                    });
                                    true
                                }
                                Some(RegOp::LoadI32 {
                                    dst: ldst,
                                    addr,
                                    offset,
                                    src_off: l_src_off,
                                }) if ldst >= local_reg_slots
                                    && rb == ldst
                                    && ra == dst
                                    && addr != dst =>
                                {
                                    ops.pop();
                                    ops.push(RegOp::LoadF32Add {
                                        acc: dst,
                                        addr,
                                        offset,
                                        src_off: l_src_off,
                                    });
                                    true
                                }
                                _ => false,
                            }
                        } else if in_cur_block && insn.opcode == 0xa0 {
                            match ops.last().copied() {
                                Some(RegOp::F64Mul {
                                    dst: mtmp,
                                    a: ma,
                                    b: mb,
                                }) if mtmp >= local_reg_slots && rb == mtmp && ra != mtmp => {
                                    ops.pop();
                                    ops.push(RegOp::F64MulAdd {
                                        dst,
                                        acc: ra,
                                        a: ma,
                                        b: mb,
                                    });
                                    true
                                }
                                Some(RegOp::LoadI64 {
                                    dst: ldst,
                                    addr,
                                    offset,
                                    src_off: l_src_off,
                                }) if ldst >= local_reg_slots
                                    && rb == ldst
                                    && ra == dst
                                    && addr != dst =>
                                {
                                    ops.pop();
                                    ops.push(RegOp::LoadF64Add {
                                        acc: dst,
                                        addr,
                                        offset,
                                        src_off: l_src_off,
                                    });
                                    true
                                }
                                Some(RegOp::LoadI64Shl3Add {
                                    dst: ldst,
                                    base,
                                    idx,
                                    offset,
                                    src_off: l_src_off,
                                }) if ldst >= local_reg_slots
                                    && rb == ldst
                                    && ra == dst
                                    && base != dst
                                    && idx != dst =>
                                {
                                    ops.pop();
                                    ops.push(RegOp::LoadF64Shl3AddAcc {
                                        acc: dst,
                                        base,
                                        idx,
                                        offset,
                                        src_off: l_src_off,
                                    });
                                    true
                                }
                                _ => false,
                            }
                        } else {
                            false
                        };
                        if !fused_load_add {
                            let rop = match insn.opcode {
                                0x46..=0x4f => RegOp::I32Cmp {
                                    cmp: (insn.opcode - 0x46) as u8,
                                    dst,
                                    a: ra,
                                    b: rb,
                                },
                                0x51..=0x5a => RegOp::I64Cmp {
                                    cmp: (insn.opcode - 0x51) as u8,
                                    dst,
                                    a: ra,
                                    b: rb,
                                },
                                0x61..=0x66 => RegOp::F64Cmp {
                                    cmp: (insn.opcode - 0x61) as u8,
                                    dst,
                                    a: ra,
                                    b: rb,
                                },
                                0x6a => RegOp::I32Add { dst, a: ra, b: rb },
                                0x6b => RegOp::I32Sub { dst, a: ra, b: rb },
                                0x6c => RegOp::I32Mul { dst, a: ra, b: rb },
                                0x6d => RegOp::I32DivS {
                                    dst,
                                    a: ra,
                                    b: rb,
                                    src_off,
                                },
                                0x6e => RegOp::I32DivU {
                                    dst,
                                    a: ra,
                                    b: rb,
                                    src_off,
                                },
                                0x6f => RegOp::I32RemS {
                                    dst,
                                    a: ra,
                                    b: rb,
                                    src_off,
                                },
                                0x70 => RegOp::I32RemU {
                                    dst,
                                    a: ra,
                                    b: rb,
                                    src_off,
                                },
                                0x71 => RegOp::I32And { dst, a: ra, b: rb },
                                0x72 => RegOp::I32Or { dst, a: ra, b: rb },
                                0x73 => RegOp::I32Xor { dst, a: ra, b: rb },
                                0x74 => RegOp::I32Shl { dst, a: ra, b: rb },
                                0x75 => RegOp::I32ShrS { dst, a: ra, b: rb },
                                0x76 => RegOp::I32ShrU { dst, a: ra, b: rb },
                                0x77 => RegOp::I32Rotl { dst, a: ra, b: rb },
                                0x78 => RegOp::I32Rotr { dst, a: ra, b: rb },
                                0x7c => RegOp::I64Add { dst, a: ra, b: rb },
                                0x7d => RegOp::I64Sub { dst, a: ra, b: rb },
                                0x7e => RegOp::I64Mul { dst, a: ra, b: rb },
                                0x83 => RegOp::I64And { dst, a: ra, b: rb },
                                0x84 => RegOp::I64Or { dst, a: ra, b: rb },
                                0x85 => RegOp::I64Xor { dst, a: ra, b: rb },
                                0x86 => RegOp::I64Shl { dst, a: ra, b: rb },
                                0x87 => RegOp::I64ShrS { dst, a: ra, b: rb },
                                0x88 => RegOp::I64ShrU { dst, a: ra, b: rb },
                                0x92 => RegOp::F32Add { dst, a: ra, b: rb },
                                0x93 => RegOp::F32Sub { dst, a: ra, b: rb },
                                0x94 => RegOp::F32Mul { dst, a: ra, b: rb },
                                0x95 => RegOp::F32Div { dst, a: ra, b: rb },
                                0xa0 => RegOp::F64Add { dst, a: ra, b: rb },
                                0xa1 => RegOp::F64Sub { dst, a: ra, b: rb },
                                0xa2 => RegOp::F64Mul { dst, a: ra, b: rb },
                                0xa3 => RegOp::F64Div { dst, a: ra, b: rb },
                                0xa4 => RegOp::F64Min { dst, a: ra, b: rb },
                                0xa5 => RegOp::F64Max { dst, a: ra, b: rb },
                                _ => RegOp::Binary {
                                    op: insn.opcode,
                                    dst,
                                    a: ra,
                                    b: rb,
                                    src_off,
                                },
                            };
                            ops.push(rop);
                        }
                    }
                    finish_dst(
                        dst,
                        consumed,
                        is_tee,
                        res_ty,
                        &mut vstack,
                        &mut max_slots,
                        &mut max_ref_slots,
                        &mut cur_block_ops,
                        &mut pc,
                    );
                }
            }
            0xfb00 => {
                // struct.new type_idx
                let Immediate::Index(type_idx) = insn.immediate else {
                    return None;
                };
                let crate::CompositeType::Struct(st) =
                    &declared_gc_type(module, type_idx)?.composite
                else {
                    return None;
                };
                flush_all(&mut vstack, &mut ops, &mut consts);
                let arg_start = vstack.len().checked_sub(st.fields.len())?;
                let arg_base = slot_top(&vstack[..arg_start]);
                let arg_ref_base = ref_top(&vstack[..arg_start]);
                vstack.truncate(arg_start);
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, FastType::Ref);
                let arg_idx = u32::try_from(gc_alloc_args.len()).ok()?;
                gc_alloc_args.push(GcAllocArg {
                    type_idx,
                    extra: 0,
                    a: arg_base,
                    b: arg_ref_base,
                    c: 0,
                    d: 0,
                    e: 0,
                });
                ops.push(RegOp::GcAlloc {
                    kind: 0,
                    src_off,
                    dst,
                    arg_idx,
                });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    FastType::Ref,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xfb01 => {
                // struct.new_default type_idx
                let Immediate::Index(type_idx) = insn.immediate else {
                    return None;
                };
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, FastType::Ref);
                let arg_idx = u32::try_from(gc_alloc_args.len()).ok()?;
                gc_alloc_args.push(GcAllocArg {
                    type_idx,
                    extra: 0,
                    a: 0,
                    b: 0,
                    c: 0,
                    d: 0,
                    e: 0,
                });
                ops.push(RegOp::GcAlloc {
                    kind: 1,
                    src_off,
                    dst,
                    arg_idx,
                });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    FastType::Ref,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xfb02..=0xfb04 => {
                // struct.get / struct.get_s / struct.get_u
                let Immediate::Pair(type_idx, field_idx) = insn.immediate else {
                    return None;
                };
                let storage = declared_struct_field(module, type_idx, field_idx)?;
                let field = u16::try_from(field_idx).ok()?;
                let res_ty = FastType::from_val(storage.unpacked())?;
                let kind = gc_field_kind(storage, insn.opcode == 0xfb03);
                let obj_v = vstack.pop()?;
                let (VVal::Slot(r_obj) | VVal::Local(r_obj)) = obj_v.src else {
                    return None;
                };
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, res_ty);
                ops.push(RegOp::StructGet {
                    kind,
                    src_off,
                    dst,
                    obj: r_obj,
                    field,
                });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    res_ty,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xfb05 => {
                // struct.set
                let Immediate::Pair(type_idx, field_idx) = insn.immediate else {
                    return None;
                };
                let storage = declared_struct_field(module, type_idx, field_idx)?;
                let field = u16::try_from(field_idx).ok()?;
                let kind = gc_field_kind(storage, false);
                let val_v = vstack.pop()?;
                let obj_v = vstack.pop()?;
                let (VVal::Slot(r_obj) | VVal::Local(r_obj)) = obj_v.src else {
                    return None;
                };
                let r_val = if val_v.ty == FastType::Ref {
                    let (VVal::Slot(s) | VVal::Local(s)) = val_v.src else {
                        return None;
                    };
                    s
                } else {
                    mat(
                        val_v.src,
                        slot_top(&vstack),
                        &mut max_slots,
                        &mut ops,
                        &mut consts,
                    )
                };
                ops.push(RegOp::StructSet {
                    kind,
                    src_off,
                    obj: r_obj,
                    val: r_val,
                    field,
                });
            }
            0xfb06 => {
                // array.new type_idx
                let Immediate::Index(type_idx) = insn.immediate else {
                    return None;
                };
                let storage = declared_array_storage(module, type_idx)?;
                let fkind = gc_field_kind(storage, false);
                let len_v = vstack.pop()?;
                let val_v = vstack.pop()?;
                let r_val = if val_v.ty == FastType::Ref {
                    let (VVal::Slot(s) | VVal::Local(s)) = val_v.src else {
                        return None;
                    };
                    s
                } else {
                    mat(
                        val_v.src,
                        val_v.slot_off,
                        &mut max_slots,
                        &mut ops,
                        &mut consts,
                    )
                };
                let r_len = mat(
                    len_v.src,
                    len_v.slot_off,
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, FastType::Ref);
                let arg_idx = u32::try_from(gc_alloc_args.len()).ok()?;
                gc_alloc_args.push(GcAllocArg {
                    type_idx,
                    extra: u32::from(fkind),
                    a: r_val,
                    b: r_len,
                    c: 0,
                    d: 0,
                    e: 0,
                });
                ops.push(RegOp::GcAlloc {
                    kind: 2,
                    src_off,
                    dst,
                    arg_idx,
                });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    FastType::Ref,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xfb07 => {
                // array.new_default type_idx
                let Immediate::Index(type_idx) = insn.immediate else {
                    return None;
                };
                let len_v = vstack.pop()?;
                let r_len = mat(
                    len_v.src,
                    slot_top(&vstack),
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, FastType::Ref);
                let arg_idx = u32::try_from(gc_alloc_args.len()).ok()?;
                gc_alloc_args.push(GcAllocArg {
                    type_idx,
                    extra: 0,
                    a: 0,
                    b: r_len,
                    c: 0,
                    d: 0,
                    e: 0,
                });
                ops.push(RegOp::GcAlloc {
                    kind: 3,
                    src_off,
                    dst,
                    arg_idx,
                });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    FastType::Ref,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xfb08 => {
                // array.new_fixed type_idx len
                let Immediate::Pair(type_idx, len) = insn.immediate else {
                    return None;
                };
                flush_all(&mut vstack, &mut ops, &mut consts);
                let arg_start = vstack.len().checked_sub(len as usize)?;
                let arg_base = slot_top(&vstack[..arg_start]);
                let arg_ref_base = ref_top(&vstack[..arg_start]);
                vstack.truncate(arg_start);
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, FastType::Ref);
                let arg_idx = u32::try_from(gc_alloc_args.len()).ok()?;
                gc_alloc_args.push(GcAllocArg {
                    type_idx,
                    extra: len,
                    a: arg_base,
                    b: arg_ref_base,
                    c: 0,
                    d: 0,
                    e: 0,
                });
                ops.push(RegOp::GcAlloc {
                    kind: 4,
                    src_off,
                    dst,
                    arg_idx,
                });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    FastType::Ref,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xfb09 | 0xfb0a => {
                // array.new_data / array.new_elem
                let Immediate::Pair(type_idx, seg) = insn.immediate else {
                    return None;
                };
                let len_v = vstack.pop()?;
                let from_v = vstack.pop()?;
                let base_tmp = slot_top(&vstack);
                let r_from = mat(from_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                let r_len = mat(
                    len_v.src,
                    base_tmp + 1,
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, FastType::Ref);
                let arg_idx = u32::try_from(gc_alloc_args.len()).ok()?;
                gc_alloc_args.push(GcAllocArg {
                    type_idx,
                    extra: seg,
                    a: r_from,
                    b: r_len,
                    c: 0,
                    d: 0,
                    e: 0,
                });
                ops.push(RegOp::GcAlloc {
                    kind: if insn.opcode == 0xfb09 { 5 } else { 6 },
                    src_off,
                    dst,
                    arg_idx,
                });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    FastType::Ref,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xfb0b..=0xfb0d => {
                // array.get / array.get_s / array.get_u
                let Immediate::Index(type_idx) = insn.immediate else {
                    return None;
                };
                let storage = declared_array_storage(module, type_idx)?;
                let res_ty = FastType::from_val(storage.unpacked())?;
                let kind = gc_field_kind(storage, insn.opcode == 0xfb0c);
                let idx_v = vstack.pop()?;
                let obj_v = vstack.pop()?;
                let (VVal::Slot(r_obj) | VVal::Local(r_obj)) = obj_v.src else {
                    return None;
                };
                let r_idx = mat(
                    idx_v.src,
                    slot_top(&vstack),
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, res_ty);
                ops.push(RegOp::ArrayGet {
                    kind,
                    src_off,
                    dst,
                    obj: r_obj,
                    idx: r_idx,
                });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    res_ty,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xfb0e => {
                // array.set
                let Immediate::Index(type_idx) = insn.immediate else {
                    return None;
                };
                let storage = declared_array_storage(module, type_idx)?;
                let kind = gc_field_kind(storage, false);
                let val_v = vstack.pop()?;
                let idx_v = vstack.pop()?;
                let obj_v = vstack.pop()?;
                let (VVal::Slot(r_obj) | VVal::Local(r_obj)) = obj_v.src else {
                    return None;
                };
                let base_tmp = slot_top(&vstack);
                let r_idx = mat(idx_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                let r_val = if val_v.ty == FastType::Ref {
                    let (VVal::Slot(s) | VVal::Local(s)) = val_v.src else {
                        return None;
                    };
                    s
                } else {
                    mat(
                        val_v.src,
                        base_tmp + 1,
                        &mut max_slots,
                        &mut ops,
                        &mut consts,
                    )
                };
                ops.push(RegOp::ArraySet {
                    kind,
                    src_off,
                    obj: r_obj,
                    idx: r_idx,
                    val: r_val,
                });
            }
            0xfb0f => {
                // array.len
                let obj_v = vstack.pop()?;
                let (VVal::Slot(r_obj) | VVal::Local(r_obj)) = obj_v.src else {
                    return None;
                };
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, FastType::I32);
                ops.push(RegOp::ArrayLen {
                    dst,
                    src: r_obj,
                    src_off,
                });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    FastType::I32,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xfb10 => {
                // array.fill type_idx
                let Immediate::Index(type_idx) = insn.immediate else {
                    return None;
                };
                let storage = declared_array_storage(module, type_idx)?;
                let fkind = gc_field_kind(storage, false);
                let len_v = vstack.pop()?;
                let val_v = vstack.pop()?;
                let at_v = vstack.pop()?;
                let obj_v = vstack.pop()?;
                let (VVal::Slot(r_obj) | VVal::Local(r_obj)) = obj_v.src else {
                    return None;
                };
                let r_at = mat(
                    at_v.src,
                    at_v.slot_off,
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let r_val = if val_v.ty == FastType::Ref {
                    let (VVal::Slot(s) | VVal::Local(s)) = val_v.src else {
                        return None;
                    };
                    s
                } else {
                    mat(
                        val_v.src,
                        val_v.slot_off,
                        &mut max_slots,
                        &mut ops,
                        &mut consts,
                    )
                };
                let r_len = mat(
                    len_v.src,
                    len_v.slot_off,
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let arg_idx = u32::try_from(gc_alloc_args.len()).ok()?;
                gc_alloc_args.push(GcAllocArg {
                    type_idx,
                    extra: u32::from(fkind),
                    a: r_obj,
                    b: r_at,
                    c: r_val,
                    d: r_len,
                    e: 0,
                });
                ops.push(RegOp::GcAlloc {
                    kind: 7,
                    src_off,
                    dst: 0,
                    arg_idx,
                });
            }
            0xfb11 => {
                // array.copy dst_ty src_ty
                let Immediate::Pair(dst_ty, _src_ty) = insn.immediate else {
                    return None;
                };
                let len_v = vstack.pop()?;
                let from_v = vstack.pop()?;
                let src_v = vstack.pop()?;
                let to_v = vstack.pop()?;
                let dst_v = vstack.pop()?;
                let (VVal::Slot(r_dst) | VVal::Local(r_dst)) = dst_v.src else {
                    return None;
                };
                let (VVal::Slot(r_src) | VVal::Local(r_src)) = src_v.src else {
                    return None;
                };
                let base_tmp = slot_top(&vstack);
                let r_to = mat(to_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                let r_from = mat(
                    from_v.src,
                    base_tmp + 1,
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let r_len = mat(
                    len_v.src,
                    base_tmp + 2,
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let arg_idx = u32::try_from(gc_alloc_args.len()).ok()?;
                gc_alloc_args.push(GcAllocArg {
                    type_idx: dst_ty,
                    extra: 0,
                    a: r_dst,
                    b: r_to,
                    c: r_src,
                    d: r_from,
                    e: r_len,
                });
                ops.push(RegOp::GcAlloc {
                    kind: 8,
                    src_off,
                    dst: 0,
                    arg_idx,
                });
            }
            0xfb12 | 0xfb13 => {
                // array.init_data / array.init_elem
                let Immediate::Pair(type_idx, seg) = insn.immediate else {
                    return None;
                };
                let len_v = vstack.pop()?;
                let from_v = vstack.pop()?;
                let at_v = vstack.pop()?;
                let dst_v = vstack.pop()?;
                let (VVal::Slot(r_dst) | VVal::Local(r_dst)) = dst_v.src else {
                    return None;
                };
                let base_tmp = slot_top(&vstack);
                let r_at = mat(at_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                let r_from = mat(
                    from_v.src,
                    base_tmp + 1,
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let r_len = mat(
                    len_v.src,
                    base_tmp + 2,
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let arg_idx = u32::try_from(gc_alloc_args.len()).ok()?;
                gc_alloc_args.push(GcAllocArg {
                    type_idx,
                    extra: seg,
                    a: r_dst,
                    b: r_at,
                    c: r_from,
                    d: r_len,
                    e: 0,
                });
                ops.push(RegOp::GcAlloc {
                    kind: if insn.opcode == 0xfb12 { 9 } else { 10 },
                    src_off,
                    dst: 0,
                    arg_idx,
                });
            }
            0xfb14..=0xfb17 => {
                // ref.test / ref.test null / ref.cast / ref.cast null
                let Immediate::Heap(heap) = insn.immediate else {
                    return None;
                };
                let heap_idx = if let Some(pos) = ref_heaps.iter().position(|&h| h == heap) {
                    u16::try_from(pos).ok()?
                } else {
                    let idx = u16::try_from(ref_heaps.len()).ok()?;
                    ref_heaps.push(heap);
                    idx
                };
                let val_v = vstack.pop()?;
                let (VVal::Slot(r_src) | VVal::Local(r_src)) = val_v.src else {
                    return None;
                };
                let is_cast = insn.opcode >= 0xfb16;
                let nullable = (insn.opcode & 1) == 1;
                let res_ty = if is_cast {
                    FastType::Ref
                } else {
                    FastType::I32
                };
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, res_ty);
                let kind = (u8::from(is_cast) << 1) | u8::from(nullable);
                ops.push(RegOp::RefCastOp {
                    kind,
                    src_off,
                    dst,
                    src: r_src,
                    desc: 0,
                    heap_idx,
                });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    res_ty,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xfb18 | 0xfb19 | 0xfb25 | 0xfb26 => {
                // br_on_cast / br_on_cast_fail / br_on_cast_desc_eq / br_on_cast_desc_eq_fail
                let Immediate::Cast {
                    flags, label, to, ..
                } = insn.immediate
                else {
                    return None;
                };
                let depth = label as usize;
                let nullable = (flags & 2) != 0;
                let heap_idx = if let Some(pos) = ref_heaps.iter().position(|&h| h == to) {
                    u16::try_from(pos).ok()?
                } else {
                    let idx = u16::try_from(ref_heaps.len()).ok()?;
                    ref_heaps.push(to);
                    idx
                };
                let with_desc = insn.opcode >= 0xfb25;
                let branch_on_match = insn.opcode == 0xfb18 || insn.opcode == 0xfb25;
                flush_all(&mut vstack, &mut ops, &mut consts);
                let r_desc = if with_desc {
                    let ds = vstack.pop()?;
                    if ds.ty != FastType::Ref {
                        return None;
                    }
                    ds.slot_off
                } else {
                    0
                };
                let val_slot = *vstack.last()?;
                if val_slot.ty != FastType::Ref {
                    return None;
                }
                let r_val = val_slot.slot_off;
                let cond_reg = slot_top(&vstack);
                max_slots = max_slots.max(cond_reg as usize + 1);
                let mode = if with_desc { 3u8 } else { 0u8 };
                let kind = (mode << 1) | u8::from(nullable);
                ops.push(RegOp::RefCastOp {
                    kind,
                    src_off,
                    dst: cond_reg,
                    src: r_val,
                    desc: r_desc,
                    heap_idx,
                });
                if depth == labels.len() {
                    let count = result_types.len();
                    let start = vstack.len().checked_sub(count)?;
                    let base = slot_top(&vstack[..start]);
                    let ref_base = ref_top(&vstack[..start]);
                    let skip_ip = ops.len();
                    ops.push(if branch_on_match {
                        RegOp::BrIfZero {
                            cond: cond_reg,
                            target: (skip_ip + 2) as u32,
                        }
                    } else {
                        RegOp::BrIf {
                            cond: cond_reg,
                            target: (skip_ip + 2) as u32,
                        }
                    });
                    ops.push(RegOp::Return {
                        base,
                        count: result_reg_slots,
                        ref_base,
                        ref_count: result_ref_slots,
                    });
                } else {
                    let idx = labels.len().checked_sub(depth + 1)?;
                    let label = &labels[idx];
                    let target_pc = if label.loop_ {
                        label.start
                    } else {
                        label.end + 1
                    };
                    let (arity, arity_slots, arity_ref_slots) = if label.loop_ {
                        (label.params.len(), label.param_slots, label.param_ref_slots)
                    } else {
                        (
                            label.results.len(),
                            label.result_slots,
                            label.result_ref_slots,
                        )
                    };
                    let src_start = vstack.len().checked_sub(arity)?;
                    let src_base = slot_top(&vstack[..src_start]);
                    let src_ref_base = ref_top(&vstack[..src_start]);
                    let dst_base = label.base_slot;
                    let dst_ref_base = label.base_ref_slot;
                    let move_reg = arity_slots > 0 && src_base != dst_base;
                    let move_ref = arity_ref_slots > 0 && src_ref_base != dst_ref_base;
                    if move_reg || move_ref {
                        let skip_ip = ops.len();
                        let skip_count = 1 + usize::from(move_reg) + usize::from(move_ref) + 1;
                        ops.push(if branch_on_match {
                            RegOp::BrIfZero {
                                cond: cond_reg,
                                target: (skip_ip + skip_count) as u32,
                            }
                        } else {
                            RegOp::BrIf {
                                cond: cond_reg,
                                target: (skip_ip + skip_count) as u32,
                            }
                        });
                        if move_reg {
                            ops.push(RegOp::MoveRange {
                                dst_base,
                                src_base,
                                count: arity_slots,
                            });
                        }
                        if move_ref {
                            ops.push(RegOp::MoveRefRange {
                                dst_base: dst_ref_base,
                                src_base: src_ref_base,
                                count: arity_ref_slots,
                            });
                        }
                        let jmp_ip = ops.len();
                        ops.push(RegOp::Jump { target: 0 });
                        branch_patches.push((jmp_ip, target_pc));
                    } else {
                        let br_ip = ops.len();
                        ops.push(if branch_on_match {
                            RegOp::BrIf {
                                cond: cond_reg,
                                target: 0,
                            }
                        } else {
                            RegOp::BrIfZero {
                                cond: cond_reg,
                                target: 0,
                            }
                        });
                        branch_patches.push((br_ip, target_pc));
                    }
                }
                close_block(
                    &mut in_block,
                    &mut cur_block_ip,
                    &mut cur_block_meta,
                    &mut cur_block_ops,
                    &mut ops,
                    &mut blocks,
                );
            }
            0xfb1a | 0xfb1b => {
                // any.convert_extern / extern.convert_any
                let val_v = vstack.pop()?;
                let (VVal::Slot(r_src) | VVal::Local(r_src)) = val_v.src else {
                    return None;
                };
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, FastType::Ref);
                ops.push(RegOp::ExternConvert {
                    to_extern: insn.opcode == 0xfb1b,
                    src_off,
                    dst,
                    src: r_src,
                });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    FastType::Ref,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xfb1c => {
                // ref.i31
                let val_v = vstack.pop()?;
                let r_src = mat(
                    val_v.src,
                    slot_top(&vstack),
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, FastType::Ref);
                ops.push(RegOp::RefI31 { dst, src: r_src });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    FastType::Ref,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xfb1d | 0xfb1e => {
                // i31.get_s / i31.get_u
                let ref_v = vstack.pop()?;
                let (VVal::Slot(r_src) | VVal::Local(r_src)) = ref_v.src else {
                    return None;
                };
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, FastType::I32);
                ops.push(RegOp::I31Get {
                    signed: insn.opcode == 0xfb1d,
                    src_off,
                    dst,
                    src: r_src,
                });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    FastType::I32,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xfb20 => {
                // struct.new_desc type_idx
                let Immediate::Index(type_idx) = insn.immediate else {
                    return None;
                };
                let crate::CompositeType::Struct(st) =
                    &declared_gc_type(module, type_idx)?.composite
                else {
                    return None;
                };
                flush_all(&mut vstack, &mut ops, &mut consts);
                let desc_slot = vstack.pop()?;
                if desc_slot.ty != FastType::Ref {
                    return None;
                }
                let r_desc = desc_slot.slot_off;
                let arg_start = vstack.len().checked_sub(st.fields.len())?;
                let arg_base = slot_top(&vstack[..arg_start]);
                let arg_ref_base = ref_top(&vstack[..arg_start]);
                vstack.truncate(arg_start);
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, FastType::Ref);
                let arg_idx = u32::try_from(gc_alloc_args.len()).ok()?;
                gc_alloc_args.push(GcAllocArg {
                    type_idx,
                    extra: 0,
                    a: arg_base,
                    b: arg_ref_base,
                    c: r_desc,
                    d: 0,
                    e: 0,
                });
                ops.push(RegOp::GcAlloc {
                    kind: 11,
                    src_off,
                    dst,
                    arg_idx,
                });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    FastType::Ref,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xfb21 => {
                // struct.new_default_desc type_idx
                let Immediate::Index(type_idx) = insn.immediate else {
                    return None;
                };
                let desc_v = vstack.pop()?;
                let (VVal::Slot(r_desc) | VVal::Local(r_desc)) = desc_v.src else {
                    return None;
                };
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, FastType::Ref);
                let arg_idx = u32::try_from(gc_alloc_args.len()).ok()?;
                gc_alloc_args.push(GcAllocArg {
                    type_idx,
                    extra: 0,
                    a: 0,
                    b: 0,
                    c: r_desc,
                    d: 0,
                    e: 0,
                });
                ops.push(RegOp::GcAlloc {
                    kind: 12,
                    src_off,
                    dst,
                    arg_idx,
                });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    FastType::Ref,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xfb22 => {
                // ref.get_desc type_idx
                let obj_v = vstack.pop()?;
                let (VVal::Slot(r_src) | VVal::Local(r_src)) = obj_v.src else {
                    return None;
                };
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, FastType::Ref);
                ops.push(RegOp::RefGetDesc {
                    dst,
                    src: r_src,
                    src_off,
                });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    FastType::Ref,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xfb23 | 0xfb24 => {
                // ref.cast_desc_eq / ref.cast_desc_eq null
                let Immediate::Heap(heap) = insn.immediate else {
                    return None;
                };
                let heap_idx = if let Some(pos) = ref_heaps.iter().position(|&h| h == heap) {
                    u16::try_from(pos).ok()?
                } else {
                    let idx = u16::try_from(ref_heaps.len()).ok()?;
                    ref_heaps.push(heap);
                    idx
                };
                let desc_v = vstack.pop()?;
                let val_v = vstack.pop()?;
                let (VVal::Slot(r_desc) | VVal::Local(r_desc)) = desc_v.src else {
                    return None;
                };
                let (VVal::Slot(r_src) | VVal::Local(r_src)) = val_v.src else {
                    return None;
                };
                let nullable = insn.opcode == 0xfb24;
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, FastType::Ref);
                let kind = (2u8 << 1) | u8::from(nullable);
                ops.push(RegOp::RefCastOp {
                    kind,
                    src_off,
                    dst,
                    src: r_src,
                    desc: r_desc,
                    heap_idx,
                });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    FastType::Ref,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xfd00..=0xfdff | 0xfa00..=0xfa13 => match simd_op_shape(insn.opcode)? {
                SimdShape::Mem => {
                    let (memory, offset, lane) = match insn.immediate {
                        Immediate::MemArg { memory, offset, .. } => (memory, offset, 0u8),
                        Immediate::MemLane {
                            memory,
                            offset,
                            lane,
                            ..
                        } => (memory, offset, lane),
                        _ => return None,
                    };
                    let sub = insn.opcode & 0xff;
                    let lane_op = (0x54..=0x5b).contains(&sub);
                    let is_store = sub == 11 || (0x58..=0x5b).contains(&sub);
                    if is_store {
                        let val_v = vstack.pop()?;
                        let addr_v = vstack.pop()?;
                        let base_tmp = slot_top(&vstack);
                        let r_addr =
                            mat(addr_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                        let r_val = mat(
                            val_v.src,
                            base_tmp + 1,
                            &mut max_slots,
                            &mut ops,
                            &mut consts,
                        );
                        if insn.opcode == 0xfd0b
                            && memory == 0
                            && mem0_unshared
                            && let Ok(off32) = u32::try_from(offset)
                        {
                            ops.push(RegOp::StoreV128 {
                                addr: r_addr,
                                val: r_val,
                                offset: off32,
                                src_off,
                            });
                        } else if (0xfd58..=0xfd5b).contains(&insn.opcode)
                            && memory == 0
                            && mem0_unshared
                            && let Ok(off32) = u32::try_from(offset)
                            && {
                                let wkind = (insn.opcode - 0xfd58) as u8;
                                lane < (16u8 >> wkind)
                            }
                        {
                            let wkind = (insn.opcode - 0xfd58) as u8;
                            ops.push(RegOp::StoreV128Lane {
                                kind_lane: (wkind << 4) | lane,
                                src_off,
                                addr: r_addr,
                                src_vec: r_val,
                                offset: off32,
                            });
                        } else {
                            let arg_idx = simd_mem_args.len() as u32;
                            simd_mem_args.push(SimdMemArg {
                                memory,
                                offset,
                                src_vec: r_val,
                                lane,
                            });
                            ops.push(RegOp::SimdMemGen {
                                op: insn.opcode,
                                addr: r_addr,
                                val: r_val,
                                arg_idx,
                                src_off,
                            });
                        }
                    } else if lane_op {
                        let vec_v = vstack.pop()?;
                        let addr_v = vstack.pop()?;
                        let base_tmp = slot_top(&vstack);
                        let r_addr =
                            mat(addr_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                        let r_vec = mat(
                            vec_v.src,
                            base_tmp + 1,
                            &mut max_slots,
                            &mut ops,
                            &mut consts,
                        );
                        let (dst, consumed, is_tee) = try_direct_local_dst(
                            pc,
                            cur_block_ops,
                            &mut vstack,
                            &mut ops,
                            FastType::V128,
                        );
                        let wkind = (insn.opcode - 0xfd54) as u8;
                        if memory == 0
                            && mem0_unshared
                            && lane < (16u8 >> wkind)
                            && let Ok(off16) = u16::try_from(offset)
                        {
                            ops.push(RegOp::LoadV128Lane {
                                kind_lane: (wkind << 4) | lane,
                                src_off,
                                dst,
                                addr: r_addr,
                                src_vec: r_vec,
                                offset: off16,
                            });
                        } else {
                            let arg_idx = simd_mem_args.len() as u32;
                            simd_mem_args.push(SimdMemArg {
                                memory,
                                offset,
                                src_vec: r_vec,
                                lane,
                            });
                            ops.push(RegOp::SimdMemGen {
                                op: insn.opcode,
                                addr: r_addr,
                                val: dst,
                                arg_idx,
                                src_off,
                            });
                        }
                        finish_dst(
                            dst,
                            consumed,
                            is_tee,
                            FastType::V128,
                            &mut vstack,
                            &mut max_slots,
                            &mut max_ref_slots,
                            &mut cur_block_ops,
                            &mut pc,
                        );
                    } else {
                        let addr_v = vstack.pop()?;
                        let r_addr = mat(
                            addr_v.src,
                            slot_top(&vstack),
                            &mut max_slots,
                            &mut ops,
                            &mut consts,
                        );
                        let (dst, consumed, is_tee) = try_direct_local_dst(
                            pc,
                            cur_block_ops,
                            &mut vstack,
                            &mut ops,
                            FastType::V128,
                        );
                        if insn.opcode == 0xfd00
                            && memory == 0
                            && mem0_unshared
                            && let Ok(off32) = u32::try_from(offset)
                        {
                            ops.push(RegOp::LoadV128 {
                                dst,
                                addr: r_addr,
                                offset: off32,
                                src_off,
                            });
                        } else if memory == 0
                            && mem0_unshared
                            && let Some(kind) = load_v128_kind_code(insn.opcode)
                            && let Ok(off32) = u32::try_from(offset)
                        {
                            ops.push(RegOp::LoadV128Kind {
                                kind,
                                src_off,
                                dst,
                                addr: r_addr,
                                offset: off32,
                            });
                        } else {
                            let arg_idx = simd_mem_args.len() as u32;
                            simd_mem_args.push(SimdMemArg {
                                memory,
                                offset,
                                src_vec: dst,
                                lane: 0,
                            });
                            ops.push(RegOp::SimdMemGen {
                                op: insn.opcode,
                                addr: r_addr,
                                val: dst,
                                arg_idx,
                                src_off,
                            });
                        }
                        finish_dst(
                            dst,
                            consumed,
                            is_tee,
                            FastType::V128,
                            &mut vstack,
                            &mut max_slots,
                            &mut max_ref_slots,
                            &mut cur_block_ops,
                            &mut pc,
                        );
                    }
                }
                SimdShape::Const => {
                    let Immediate::Bytes(b) = &insn.immediate else {
                        return None;
                    };
                    if b.len() != 16 {
                        return None;
                    }
                    let lo = u64::from_le_bytes(b[0..8].try_into().ok()?);
                    let hi = u64::from_le_bytes(b[8..16].try_into().ok()?);
                    let pair = [lo, hi];
                    let idx = if v128_consts.len() <= 32
                        && let Some(pos) = v128_consts.iter().position(|&c| c == pair)
                    {
                        pos as u32
                    } else {
                        let i = v128_consts.len() as u32;
                        v128_consts.push(pair);
                        i
                    };
                    let slot_off = slot_top(&vstack);
                    vstack.push(VSlot {
                        src: VVal::ImmV128(idx),
                        slot_off,
                        ty: FastType::V128,
                    });
                    max_slots = max_slots.max(slot_off as usize + 2);
                }
                SimdShape::Shuffle => {
                    let Immediate::Bytes(b) = &insn.immediate else {
                        return None;
                    };
                    let mask: [u8; 16] = b.as_ref().try_into().ok()?;
                    if mask.iter().any(|&m| m >= 32) {
                        return None;
                    }
                    let mask_idx = if simd_masks.len() <= 32
                        && let Some(pos) = simd_masks.iter().position(|&m| m == mask)
                    {
                        pos as u16
                    } else {
                        let i = u16::try_from(simd_masks.len()).ok()?;
                        simd_masks.push(mask);
                        i
                    };
                    let b_v = vstack.pop()?;
                    let a_v = vstack.pop()?;
                    let base_tmp = slot_top(&vstack);
                    let ra = mat(a_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                    let rb = mat(b_v.src, base_tmp + 2, &mut max_slots, &mut ops, &mut consts);
                    let (dst, consumed, is_tee) = try_direct_local_dst(
                        pc,
                        cur_block_ops,
                        &mut vstack,
                        &mut ops,
                        FastType::V128,
                    );
                    ops.push(RegOp::SimdShuffle {
                        dst,
                        a: ra,
                        b: rb,
                        mask_idx,
                    });
                    finish_dst(
                        dst,
                        consumed,
                        is_tee,
                        FastType::V128,
                        &mut vstack,
                        &mut max_slots,
                        &mut max_ref_slots,
                        &mut cur_block_ops,
                        &mut pc,
                    );
                }
                SimdShape::Unary { out_ty, has_lane } => {
                    let lane = if has_lane {
                        let Immediate::Index(l) = insn.immediate else {
                            return None;
                        };
                        u8::try_from(l).ok()?
                    } else {
                        0
                    };
                    let a_v = vstack.pop()?;
                    let ra = mat(
                        a_v.src,
                        slot_top(&vstack),
                        &mut max_slots,
                        &mut ops,
                        &mut consts,
                    );
                    let (dst, consumed, is_tee) =
                        try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, out_ty);
                    let rop = match insn.opcode {
                        0xfd0f => RegOp::V128Splat8 { dst, src: ra },
                        0xfd10 => RegOp::V128Splat16 { dst, src: ra },
                        0xfd11 | 0xfd13 => RegOp::V128Splat32 { dst, src: ra },
                        0xfd12 | 0xfd14 => RegOp::V128Splat64 { dst, src: ra },
                        0xfd1b | 0xfd1f if lane < 4 => RegOp::SimdExtract32 { dst, src: ra, lane },
                        0xfd4d => RegOp::V128Not { dst, src: ra },
                        0xfd53 => RegOp::V128AnyTrue { dst, src: ra },
                        0xfd64 => RegOp::I8x16Bitmask { dst, src: ra },
                        0xfda4 => RegOp::I32x4Bitmask { dst, src: ra },
                        0xfde0 => RegOp::F32x4Abs { dst, src: ra },
                        0xfde1 => RegOp::F32x4Neg { dst, src: ra },
                        0xfde3 => RegOp::F32x4Sqrt { dst, src: ra },
                        0xfdec => RegOp::F64x2Abs { dst, src: ra },
                        0xfded => RegOp::F64x2Neg { dst, src: ra },
                        0xfdef => RegOp::F64x2Sqrt { dst, src: ra },
                        0xfdfa => RegOp::F32x4ConvertI32x4S { dst, src: ra },
                        0xfdfb => RegOp::F32x4ConvertI32x4U { dst, src: ra },
                        _ => RegOp::SimdUnary {
                            op: insn.opcode,
                            dst,
                            src: ra,
                            lane,
                        },
                    };
                    ops.push(rop);
                    finish_dst(
                        dst,
                        consumed,
                        is_tee,
                        out_ty,
                        &mut vstack,
                        &mut max_slots,
                        &mut max_ref_slots,
                        &mut cur_block_ops,
                        &mut pc,
                    );
                }
                SimdShape::Binary { has_lane } => {
                    let lane = if has_lane {
                        let Immediate::Index(l) = insn.immediate else {
                            return None;
                        };
                        u8::try_from(l).ok()?
                    } else {
                        0
                    };
                    let b_v = vstack.pop()?;
                    let a_v = vstack.pop()?;
                    let base_tmp = slot_top(&vstack);
                    let ra = mat(a_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                    let rb = mat(
                        b_v.src,
                        base_tmp + a_v.ty.slots(),
                        &mut max_slots,
                        &mut ops,
                        &mut consts,
                    );
                    let (dst, consumed, is_tee) = try_direct_local_dst(
                        pc,
                        cur_block_ops,
                        &mut vstack,
                        &mut ops,
                        FastType::V128,
                    );
                    if insn.opcode == 0xfde4
                        && ops.len() > cur_block_start_ip
                        && let Some(RegOp::F32x4Mul {
                            dst: mtmp,
                            a: ma,
                            b: mb,
                        }) = ops.last().copied()
                        && mtmp >= local_reg_slots
                        && rb == mtmp
                        && ra != mtmp
                    {
                        ops.pop();
                        ops.push(RegOp::F32x4MulAdd {
                            dst,
                            acc: ra,
                            a: ma,
                            b: mb,
                        });
                    } else if insn.opcode == 0xfdf0
                        && ops.len() > cur_block_start_ip
                        && let Some(RegOp::F64x2Mul {
                            dst: mtmp,
                            a: ma,
                            b: mb,
                        }) = ops.last().copied()
                        && mtmp >= local_reg_slots
                        && rb == mtmp
                        && ra != mtmp
                    {
                        ops.pop();
                        ops.push(RegOp::F64x2MulAdd {
                            dst,
                            acc: ra,
                            a: ma,
                            b: mb,
                        });
                    } else {
                        let rop = match insn.opcode {
                            0xfd37..=0xfd40 => RegOp::I32x4Cmp {
                                cmp: (insn.opcode - 0xfd37) as u8,
                                dst,
                                a: ra,
                                b: rb,
                            },
                            0xfd41..=0xfd46 => RegOp::F32x4Cmp {
                                cmp: (insn.opcode - 0xfd41) as u8,
                                dst,
                                a: ra,
                                b: rb,
                            },
                            0xfd47..=0xfd4c => RegOp::F64x2Cmp {
                                cmp: (insn.opcode - 0xfd47) as u8,
                                dst,
                                a: ra,
                                b: rb,
                            },
                            0xfd4e => RegOp::V128And { dst, a: ra, b: rb },
                            0xfd4f => RegOp::V128AndNot { dst, a: ra, b: rb },
                            0xfd50 => RegOp::V128Or { dst, a: ra, b: rb },
                            0xfd51 => RegOp::V128Xor { dst, a: ra, b: rb },
                            0xfd6e => RegOp::I8x16Add { dst, a: ra, b: rb },
                            0xfd71 => RegOp::I8x16Sub { dst, a: ra, b: rb },
                            0xfd8e => RegOp::I16x8Add { dst, a: ra, b: rb },
                            0xfd91 => RegOp::I16x8Sub { dst, a: ra, b: rb },
                            0xfd95 => RegOp::I16x8Mul { dst, a: ra, b: rb },
                            0xfdab..=0xfdad => RegOp::I32x4Shift {
                                kind: (insn.opcode - 0xfdab) as u8,
                                dst,
                                a: ra,
                                sh: rb,
                            },
                            0xfdae => RegOp::I32x4Add { dst, a: ra, b: rb },
                            0xfdb1 => RegOp::I32x4Sub { dst, a: ra, b: rb },
                            0xfdb5 => RegOp::I32x4Mul { dst, a: ra, b: rb },
                            0xfdce => RegOp::I64x2Add { dst, a: ra, b: rb },
                            0xfdd1 => RegOp::I64x2Sub { dst, a: ra, b: rb },
                            0xfdd5 => RegOp::I64x2Mul { dst, a: ra, b: rb },
                            0xfde4 => RegOp::F32x4Add { dst, a: ra, b: rb },
                            0xfde5 => RegOp::F32x4Sub { dst, a: ra, b: rb },
                            0xfde6 => RegOp::F32x4Mul { dst, a: ra, b: rb },
                            0xfde7 => RegOp::F32x4Div { dst, a: ra, b: rb },
                            0xfde8 | 0xfa0d => RegOp::F32x4Min { dst, a: ra, b: rb },
                            0xfde9 | 0xfa0e => RegOp::F32x4Max { dst, a: ra, b: rb },
                            0xfdea => RegOp::F32x4PMin { dst, a: ra, b: rb },
                            0xfdeb => RegOp::F32x4PMax { dst, a: ra, b: rb },
                            0xfdf0 => RegOp::F64x2Add { dst, a: ra, b: rb },
                            0xfdf1 => RegOp::F64x2Sub { dst, a: ra, b: rb },
                            0xfdf2 => RegOp::F64x2Mul { dst, a: ra, b: rb },
                            0xfdf3 => RegOp::F64x2Div { dst, a: ra, b: rb },
                            0xfdf4 | 0xfa0f => RegOp::F64x2Min { dst, a: ra, b: rb },
                            0xfdf5 | 0xfa10 => RegOp::F64x2Max { dst, a: ra, b: rb },
                            0xfdf6 => RegOp::F64x2PMin { dst, a: ra, b: rb },
                            0xfdf7 => RegOp::F64x2PMax { dst, a: ra, b: rb },
                            _ => RegOp::SimdBinary {
                                op: insn.opcode,
                                dst,
                                a: ra,
                                b: rb,
                                lane,
                            },
                        };
                        ops.push(rop);
                    }
                    finish_dst(
                        dst,
                        consumed,
                        is_tee,
                        FastType::V128,
                        &mut vstack,
                        &mut max_slots,
                        &mut max_ref_slots,
                        &mut cur_block_ops,
                        &mut pc,
                    );
                }
                SimdShape::Ternary => {
                    let c_v = vstack.pop()?;
                    let b_v = vstack.pop()?;
                    let a_v = vstack.pop()?;
                    let base_tmp = slot_top(&vstack);
                    let ra = mat(a_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                    let rb = mat(b_v.src, base_tmp + 2, &mut max_slots, &mut ops, &mut consts);
                    let rc = mat(c_v.src, base_tmp + 4, &mut max_slots, &mut ops, &mut consts);
                    let (dst, consumed, is_tee) = try_direct_local_dst(
                        pc,
                        cur_block_ops,
                        &mut vstack,
                        &mut ops,
                        FastType::V128,
                    );
                    let rop = match insn.opcode {
                        0xfd52 | 0xfa09..=0xfa0c => RegOp::V128Bitselect {
                            dst,
                            a: ra,
                            b: rb,
                            c: rc,
                        },
                        0xfa05 => RegOp::F32x4RelaxedMadd {
                            dst,
                            a: ra,
                            b: rb,
                            c: rc,
                        },
                        0xfa06 => RegOp::F32x4RelaxedNmadd {
                            dst,
                            a: ra,
                            b: rb,
                            c: rc,
                        },
                        0xfa07 => RegOp::F64x2RelaxedMadd {
                            dst,
                            a: ra,
                            b: rb,
                            c: rc,
                        },
                        0xfa08 => RegOp::F64x2RelaxedNmadd {
                            dst,
                            a: ra,
                            b: rb,
                            c: rc,
                        },
                        _ => RegOp::SimdTernary {
                            op: insn.opcode,
                            dst,
                            a: ra,
                            b: rb,
                            c: rc,
                        },
                    };
                    ops.push(rop);
                    finish_dst(
                        dst,
                        consumed,
                        is_tee,
                        FastType::V128,
                        &mut vstack,
                        &mut max_slots,
                        &mut max_ref_slots,
                        &mut cur_block_ops,
                        &mut pc,
                    );
                }
            },
            0xfe03 => {
                // atomic.fence
                ops.push(RegOp::AtomicOp {
                    op: 3,
                    src_off,
                    dst: 0,
                    arg_idx: 0,
                });
            }
            0xfe00 => {
                // memory.atomic.notify
                let Immediate::MemArg { memory, offset, .. } = insn.immediate else {
                    return None;
                };
                let count_v = vstack.pop()?;
                let addr_v = vstack.pop()?;
                let base_tmp = slot_top(&vstack);
                let r_addr = mat(addr_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                let r_count = mat(
                    count_v.src,
                    base_tmp + 1,
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, FastType::I32);
                let arg_idx = u32::try_from(atomic_args.len()).ok()?;
                atomic_args.push(AtomicArg {
                    memory,
                    offset,
                    addr: r_addr,
                    arg1: r_count,
                    arg2: 0,
                });
                ops.push(RegOp::AtomicOp {
                    op: 0,
                    src_off,
                    dst,
                    arg_idx,
                });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    FastType::I32,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xfe01 | 0xfe02 => {
                // memory.atomic.wait32 / memory.atomic.wait64
                let Immediate::MemArg { memory, offset, .. } = insn.immediate else {
                    return None;
                };
                let timeout_v = vstack.pop()?;
                let expected_v = vstack.pop()?;
                let addr_v = vstack.pop()?;
                let base_tmp = slot_top(&vstack);
                let r_addr = mat(addr_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                let r_expected = mat(
                    expected_v.src,
                    base_tmp + 1,
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let r_timeout = mat(
                    timeout_v.src,
                    base_tmp + 2,
                    &mut max_slots,
                    &mut ops,
                    &mut consts,
                );
                let (dst, consumed, is_tee) =
                    try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, FastType::I32);
                let arg_idx = u32::try_from(atomic_args.len()).ok()?;
                atomic_args.push(AtomicArg {
                    memory,
                    offset,
                    addr: r_addr,
                    arg1: r_expected,
                    arg2: r_timeout,
                });
                ops.push(RegOp::AtomicOp {
                    op: (insn.opcode & 0xff) as u8,
                    src_off,
                    dst,
                    arg_idx,
                });
                finish_dst(
                    dst,
                    consumed,
                    is_tee,
                    FastType::I32,
                    &mut vstack,
                    &mut max_slots,
                    &mut max_ref_slots,
                    &mut cur_block_ops,
                    &mut pc,
                );
            }
            0xfe10..=0xfe4e => {
                // i32/i64 atomic load / store / rmw / cmpxchg
                let Immediate::MemArg { memory, offset, .. } = insn.immediate else {
                    return None;
                };
                let sub = (insn.opcode & 0xff) as u8;
                let lane = (sub - 0x10) % 7;
                let group = (sub - 0x10) / 7;
                let out_ty = if matches!(lane, 1 | 4 | 5 | 6) {
                    FastType::I64
                } else {
                    FastType::I32
                };
                match group {
                    0 => {
                        let addr_v = vstack.pop()?;
                        let base_tmp = slot_top(&vstack);
                        let r_addr =
                            mat(addr_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                        let (dst, consumed, is_tee) =
                            try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, out_ty);
                        let arg_idx = u32::try_from(atomic_args.len()).ok()?;
                        atomic_args.push(AtomicArg {
                            memory,
                            offset,
                            addr: r_addr,
                            arg1: 0,
                            arg2: 0,
                        });
                        ops.push(RegOp::AtomicOp {
                            op: sub,
                            src_off,
                            dst,
                            arg_idx,
                        });
                        finish_dst(
                            dst,
                            consumed,
                            is_tee,
                            out_ty,
                            &mut vstack,
                            &mut max_slots,
                            &mut max_ref_slots,
                            &mut cur_block_ops,
                            &mut pc,
                        );
                    }
                    1 => {
                        let val_v = vstack.pop()?;
                        let addr_v = vstack.pop()?;
                        let base_tmp = slot_top(&vstack);
                        let r_addr =
                            mat(addr_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                        let r_val = mat(
                            val_v.src,
                            base_tmp + 1,
                            &mut max_slots,
                            &mut ops,
                            &mut consts,
                        );
                        let arg_idx = u32::try_from(atomic_args.len()).ok()?;
                        atomic_args.push(AtomicArg {
                            memory,
                            offset,
                            addr: r_addr,
                            arg1: r_val,
                            arg2: 0,
                        });
                        ops.push(RegOp::AtomicOp {
                            op: sub,
                            src_off,
                            dst: 0,
                            arg_idx,
                        });
                    }
                    2..=7 => {
                        let val_v = vstack.pop()?;
                        let addr_v = vstack.pop()?;
                        let base_tmp = slot_top(&vstack);
                        let r_addr =
                            mat(addr_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                        let r_val = mat(
                            val_v.src,
                            base_tmp + 1,
                            &mut max_slots,
                            &mut ops,
                            &mut consts,
                        );
                        let (dst, consumed, is_tee) =
                            try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, out_ty);
                        let arg_idx = u32::try_from(atomic_args.len()).ok()?;
                        atomic_args.push(AtomicArg {
                            memory,
                            offset,
                            addr: r_addr,
                            arg1: r_val,
                            arg2: 0,
                        });
                        ops.push(RegOp::AtomicOp {
                            op: sub,
                            src_off,
                            dst,
                            arg_idx,
                        });
                        finish_dst(
                            dst,
                            consumed,
                            is_tee,
                            out_ty,
                            &mut vstack,
                            &mut max_slots,
                            &mut max_ref_slots,
                            &mut cur_block_ops,
                            &mut pc,
                        );
                    }
                    8 => {
                        let repl_v = vstack.pop()?;
                        let exp_v = vstack.pop()?;
                        let addr_v = vstack.pop()?;
                        let base_tmp = slot_top(&vstack);
                        let r_addr =
                            mat(addr_v.src, base_tmp, &mut max_slots, &mut ops, &mut consts);
                        let r_exp = mat(
                            exp_v.src,
                            base_tmp + 1,
                            &mut max_slots,
                            &mut ops,
                            &mut consts,
                        );
                        let r_repl = mat(
                            repl_v.src,
                            base_tmp + 2,
                            &mut max_slots,
                            &mut ops,
                            &mut consts,
                        );
                        let (dst, consumed, is_tee) =
                            try_direct_local_dst(pc, cur_block_ops, &mut vstack, &mut ops, out_ty);
                        let arg_idx = u32::try_from(atomic_args.len()).ok()?;
                        atomic_args.push(AtomicArg {
                            memory,
                            offset,
                            addr: r_addr,
                            arg1: r_exp,
                            arg2: r_repl,
                        });
                        ops.push(RegOp::AtomicOp {
                            op: sub,
                            src_off,
                            dst,
                            arg_idx,
                        });
                        finish_dst(
                            dst,
                            consumed,
                            is_tee,
                            out_ty,
                            &mut vstack,
                            &mut max_slots,
                            &mut max_ref_slots,
                            &mut cur_block_ops,
                            &mut pc,
                        );
                    }
                    _ => return None,
                }
            }
            _ => return None,
        }

        pc += 1;
    }

    close_block(
        &mut in_block,
        &mut cur_block_ip,
        &mut cur_block_meta,
        &mut cur_block_ops,
        &mut ops,
        &mut blocks,
    );

    if max_slots > MAX_FN_SLOTS
        || max_ref_slots > MAX_FN_SLOTS
        || labels
            .iter()
            .any(|l| !l.parent_dead && l.try_table_pc.is_some())
    {
        return None;
    }

    // Patch all forward/backward branch targets; if any target is unresolved (e.g. past an early Bail), decline.
    for (br_ip, target_pc) in branch_patches {
        let target_ip = *pc_to_ip.get(target_pc)?;
        if target_ip == u32::MAX {
            return None;
        }
        match &mut ops[br_ip] {
            RegOp::Jump { target }
            | RegOp::BrIf { target, .. }
            | RegOp::BrIfZero { target, .. }
            | RegOp::BrIfNull { target, .. }
            | RegOp::BrIfNonNull { target, .. }
            | RegOp::I32CmpBrIf { target, .. }
            | RegOp::I32CmpImmBrIf { target, .. }
            | RegOp::I64CmpBrIf { target, .. }
            | RegOp::I32IncLtUBrIf { target, .. }
            | RegOp::I32IncLtSBrIf { target, .. }
            | RegOp::I32IncNeBrIf { target, .. }
            | RegOp::I32IncBrIfNonZero { target, .. }
            | RegOp::I32IncCmpImmBrIf { target, .. }
            | RegOp::I32AddImmJump { target, .. } => *target = target_ip,
            _ => return None,
        }
    }
    for (ti, target_pc) in table_patches {
        let target_ip = *pc_to_ip.get(target_pc)?;
        if target_ip == u32::MAX {
            return None;
        }
        table_targets[ti] = target_ip;
    }
    for (hi, target_pc) in try_handler_patches {
        let target_ip = *pc_to_ip.get(target_pc)?;
        if target_ip == u32::MAX {
            return None;
        }
        try_handlers[hi].target_ip = target_ip;
    }

    let pure_leaf = !fuel_blocks
        && !has_loops_or_calls
        && try_handlers.is_empty()
        && max_slots <= 16
        && max_ref_slots == 0
        && !ops.is_empty()
        && local_types.iter().all(|t| {
            matches!(
                t,
                FastType::I32 | FastType::I64 | FastType::F32 | FastType::F64
            )
        })
        && result_types.iter().all(|t| {
            matches!(
                t,
                FastType::I32 | FastType::I64 | FastType::F32 | FastType::F64
            )
        })
        && ops.iter().all(|op| {
            matches!(
                op,
                RegOp::Const32 { .. }
                    | RegOp::Const64 { .. }
                    | RegOp::Mov { .. }
                    | RegOp::I32Add { .. }
                    | RegOp::I32Sub { .. }
                    | RegOp::I32Mul { .. }
                    | RegOp::I32And { .. }
                    | RegOp::I32Or { .. }
                    | RegOp::I32Xor { .. }
                    | RegOp::I32Shl { .. }
                    | RegOp::I32ShrS { .. }
                    | RegOp::I32ShrU { .. }
                    | RegOp::I32Rotl { .. }
                    | RegOp::I32Rotr { .. }
                    | RegOp::I32AddImm { .. }
                    | RegOp::I32SubImm { .. }
                    | RegOp::I32MulImm { .. }
                    | RegOp::I32AndImm { .. }
                    | RegOp::I32OrImm { .. }
                    | RegOp::I32XorImm { .. }
                    | RegOp::I32ShlImm { .. }
                    | RegOp::I32ShrSImm { .. }
                    | RegOp::I32ShrUImm { .. }
                    | RegOp::I32RotlImm { .. }
                    | RegOp::I32RotrImm { .. }
                    | RegOp::I32Eqz { .. }
                    | RegOp::I32Cmp { .. }
                    | RegOp::I32CmpImm { .. }
                    | RegOp::I64Add { .. }
                    | RegOp::I64Sub { .. }
                    | RegOp::I64Mul { .. }
                    | RegOp::I64And { .. }
                    | RegOp::I64Or { .. }
                    | RegOp::I64Xor { .. }
                    | RegOp::I64Shl { .. }
                    | RegOp::I64ShrS { .. }
                    | RegOp::I64ShrU { .. }
                    | RegOp::I64AddImm { .. }
                    | RegOp::I64Cmp { .. }
                    | RegOp::I32WrapI64 { .. }
                    | RegOp::I64ExtendI32S { .. }
                    | RegOp::F32Add { .. }
                    | RegOp::F32Sub { .. }
                    | RegOp::F32Mul { .. }
                    | RegOp::F32Div { .. }
                    | RegOp::F64Add { .. }
                    | RegOp::F64Sub { .. }
                    | RegOp::F64Mul { .. }
                    | RegOp::F64Div { .. }
                    | RegOp::F64Min { .. }
                    | RegOp::F64Max { .. }
                    | RegOp::F64Cmp { .. }
                    | RegOp::F64AddConst { .. }
                    | RegOp::F64SubConst { .. }
                    | RegOp::F64MulConst { .. }
                    | RegOp::F64MinConst { .. }
                    | RegOp::F64MaxConst { .. }
                    | RegOp::F32MulAdd { .. }
                    | RegOp::F64MulAdd { .. }
                    | RegOp::Select { .. }
                    | RegOp::Return { .. }
            )
        });

    Some(Arc::new(FastFunction {
        ops: ops.into_boxed_slice(),
        consts: consts.into_boxed_slice(),
        v128_consts: v128_consts.into_boxed_slice(),
        simd_masks: simd_masks.into_boxed_slice(),
        ref_heaps: ref_heaps.into_boxed_slice(),
        local_ref_heaps: local_ref_heaps.into_boxed_slice(),
        mem_args: mem_args.into_boxed_slice(),
        simd_mem_args: simd_mem_args.into_boxed_slice(),
        bulk_args: bulk_args.into_boxed_slice(),
        gc_alloc_args: gc_alloc_args.into_boxed_slice(),
        throw_sites: throw_sites.into_boxed_slice(),
        try_handlers: try_handlers.into_boxed_slice(),
        atomic_args: atomic_args.into_boxed_slice(),
        call_sites: call_sites.into_boxed_slice(),
        call_indirect_sites: call_indirect_sites.into_boxed_slice(),
        call_ref_sites: call_ref_sites.into_boxed_slice(),
        table_ranges: table_ranges.into_boxed_slice(),
        table_targets: table_targets.into_boxed_slice(),
        blocks: blocks.into_boxed_slice(),
        stack_types: stack_types.into_boxed_slice(),
        static_labels: static_labels.into_boxed_slice(),
        local_types: local_types.into_boxed_slice(),
        result_types: result_types.into_boxed_slice(),
        num_locals: num_locals as u16,
        num_params: num_params as u16,
        local_reg_slots,
        local_ref_slots,
        slots: max_slots as u16,
        ref_slots: max_ref_slots as u16,
        stack_peak: bounds.stack_peak,
        max_nesting: bounds
            .maximum_nesting
            .saturating_sub(1)
            .max(max_label_depth),
        mem0_is_64,
        fuel_blocks,
        pure_leaf,
    }))
}
