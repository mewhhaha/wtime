//! Counted `f64` AXPY loop vectorization (`Op::F64AxpyLoop`).

use super::super::CfgDom;
use super::{PreEdge, unique_loop_entry};
use crate::x64::ir::{
    Block, BlockId, CmpBranchKind, CmpOp, FloatBinOp, Inst, IntBinOp, IrFunc, LoadKind, Op,
    StoreKind, Term, Ty, Val, ValRange,
};
use crate::x64::module::{MAX_BLOCKS_PER_FN, MAX_IR_VALS_PER_FN, MAX_VAL_POOL_PER_FN, X64Module};

/// Vectorizes rotated single-block counted `f64` AXPY loops (`dst[k] = dst[k] (+/-) scale * src[k]`)
/// — supporting both indexed (`base + (iv << 3)`) and byte-pointer (`p_dst += 8, p_src += 8`) forms —
/// into a preheader-guarded `Op::F64AxpyLoop` (2×-unrolled 256-bit AVX2 / 128-bit SSE2 / 128-bit NEON)
/// with fallback to the exact original scalar loop on small counts, OOB, `u32` wrap, or partial overlap.
pub(in crate::x64::opt) fn vectorize_f64_axpy_loops(
    ir: &mut IrFunc,
    dom: &CfgDom,
    module: &X64Module,
) -> bool {
    if module.memory64 || module.memory.is_none() {
        return false;
    }
    let orig_blocks = ir.blocks.len();
    if orig_blocks < 2 {
        return false;
    }
    let mut changed = false;

    for bi in 1..orig_blocks {
        if ir.blocks.len() + 4 > MAX_BLOCKS_PER_FN
            || ir.val_tys.len() + 48 > MAX_IR_VALS_PER_FN
            || ir.val_pool.len() + 128 > MAX_VAL_POOL_PER_FN
        {
            break;
        }
        let bb = &ir.blocks[bi];
        if !bb.is_loop_header || bb.params.is_empty() || bb.insts.len() < 6 || bb.insts.len() > 24 {
            continue;
        }
        let Term::CmpBranch {
            kind,
            a,
            b,
            then_bb,
            then_args,
            else_bb,
            else_args,
        } = bb.term
        else {
            continue;
        };
        let bi_id = BlockId(bi as u32);
        if then_bb != bi_id || else_bb == bi_id || then_args.len as usize != bb.params.len() {
            continue;
        }

        let Some((pre_idx, pre_edge, entry_args)) = unique_loop_entry(ir, dom, bi, changed) else {
            continue;
        };

        // Map values defined inside `bb`.
        let is_in_bb = |v: Val| -> bool {
            bb.params.contains(&v) || bb.insts.iter().any(|ins| ins.res == Some(v))
        };
        let find_inst_op = |v: Val| -> Option<Op> {
            bb.insts
                .iter()
                .find(|ins| ins.res == Some(v))
                .map(|ins| ins.op)
        };

        // Validate body ops: exactly 1 F64 Store, 2 F64 Loads, 1 F64 Mul, 1 F64 Add/Sub,
        // and only pure I32 address/IV arithmetic (plus optional subsumed BoundsChecks).
        let mut store_info: Option<(Val, Val, u64)> = None;
        let mut load_count = 0usize;
        let mut bounds_checks: Vec<(Val, u64)> = Vec::new();
        let mut bad_op = false;
        for ins in &bb.insts {
            match ins.op {
                Op::Store {
                    kind: StoreKind::F64,
                    addr,
                    val,
                    offset,
                    ..
                } if store_info.is_none() && ins.res.is_none() => {
                    store_info = Some((addr, val, offset));
                }
                Op::Load {
                    kind: LoadKind::F64,
                    ..
                } => {
                    load_count += 1;
                }
                Op::BoundsCheck { addr, end_off, .. } => {
                    bounds_checks.push((addr, end_off));
                }
                Op::ConstI32(_)
                | Op::I32Bin(IntBinOp::Add | IntBinOp::Shl | IntBinOp::Mul, _, _)
                | Op::I32BinImm(IntBinOp::Add | IntBinOp::Shl | IntBinOp::Mul, _, _)
                | Op::F64Bin(FloatBinOp::Add | FloatBinOp::Sub | FloatBinOp::Mul, _, _) => {}
                _ => {
                    bad_op = true;
                    break;
                }
            }
        }
        let Some((dst_addr_v, out_val, dst_store_off)) = store_info else {
            continue;
        };
        if bad_op || load_count != 2 || dst_store_off > u32::MAX as u64 {
            continue;
        }

        // Match `out_val = d_val (+ | -) prod_val` where `d_val = Load(F64, dst_addr_v, dst_store_off)`.
        let is_dst_load = |v: Val| -> bool {
            matches!(
                find_inst_op(v),
                Some(Op::Load {
                    kind: LoadKind::F64,
                    addr,
                    offset,
                    ..
                }) if addr == dst_addr_v && offset == dst_store_off
            )
        };
        let (dst_load_v, prod_val, is_sub) = match find_inst_op(out_val) {
            Some(Op::F64Bin(FloatBinOp::Add, x, y)) => {
                if is_dst_load(x) {
                    (x, y, false)
                } else if is_dst_load(y) {
                    (y, x, false)
                } else {
                    continue;
                }
            }
            Some(Op::F64Bin(FloatBinOp::Sub, x, y)) if is_dst_load(x) => (x, y, true),
            _ => continue,
        };

        // Match `prod_val = s_val * scale` where `s_val = Load(F64, src_addr_v, src_off)` and `scale` is loop-invariant.
        let Some(Op::F64Bin(FloatBinOp::Mul, mx, my)) = find_inst_op(prod_val) else {
            continue;
        };
        let extract_src_load = |v: Val| -> Option<(Val, u64)> {
            match find_inst_op(v) {
                Some(Op::Load {
                    kind: LoadKind::F64,
                    addr,
                    offset,
                    ..
                }) => Some((addr, offset)),
                _ => None,
            }
        };
        let (src_load_v, src_addr_v, src_load_off, scale_v) = if let Some((sa, so)) =
            extract_src_load(mx)
            && !is_in_bb(my)
        {
            (mx, sa, so, my)
        } else if let Some((sa, so)) = extract_src_load(my)
            && !is_in_bb(mx)
        {
            (my, sa, so, mx)
        } else {
            continue;
        };
        // Both `Load` instructions in `bb` must be accounted for (preventing an unrelated
        // potentially-trapping 2nd load from being silently dropped when `dst_load_v == src_load_v`),
        // and every `BoundsCheck` must be subsumed by either the checked `dst` or `src` access.
        let bcs_subsumed = bounds_checks.iter().all(|&(bc_addr, bc_end)| {
            (bc_addr == dst_addr_v && bc_end <= dst_store_off.saturating_add(8))
                || (bc_addr == src_addr_v && bc_end <= src_load_off.saturating_add(8))
        });
        if dst_load_v == src_load_v
            || !bcs_subsumed
            || src_load_off > u32::MAX as u64
            || ir.val_tys[scale_v.0 as usize] != Ty::F64
        {
            continue;
        }

        // Classify every header param as: invariant, step +1 IV, or step +8 byte pointer.
        #[derive(Clone, Copy)]
        enum ParamKind {
            Invariant,
            Step1(Val),
            Step8(Val),
        }
        let then_slice = ir.pool_slice(then_args);
        let entry_slice = ir.pool_slice(entry_args);
        let mut p_kinds: Vec<ParamKind> = Vec::with_capacity(bb.params.len());
        let mut params_ok = true;
        for (pi, &p) in bb.params.iter().enumerate() {
            let nxt = then_slice[pi];
            if nxt == p {
                p_kinds.push(ParamKind::Invariant);
                continue;
            }
            if ir.val_tys[p.0 as usize] != Ty::I32 {
                params_ok = false;
                break;
            }
            let step = match find_inst_op(nxt) {
                Some(Op::I32BinImm(IntBinOp::Add, x, k)) if x == p && (k == 1 || k == 8) => Some(k),
                Some(Op::I32Bin(IntBinOp::Add, x, y)) if x == p => match find_inst_op(y) {
                    Some(Op::ConstI32(k)) if k == 1 || k == 8 => Some(k),
                    _ => None,
                },
                Some(Op::I32Bin(IntBinOp::Add, x, y)) if y == p => match find_inst_op(x) {
                    Some(Op::ConstI32(k)) if k == 1 || k == 8 => Some(k),
                    _ => None,
                },
                _ => None,
            };
            match step {
                Some(1) => p_kinds.push(ParamKind::Step1(nxt)),
                Some(8) => p_kinds.push(ParamKind::Step8(nxt)),
                _ => {
                    params_ok = false;
                    break;
                }
            }
        }
        if !params_ok {
            continue;
        }

        #[derive(Clone, Copy)]
        enum AddrForm {
            Indexed {
                base: Option<Val>,
                iv_pos: usize,
                off: u64,
            },
            Step8Ptr {
                ptr_pos: usize,
                off: u64,
            },
        }
        let match_scaled_iv = |v: Val| -> Option<usize> {
            let iv_v = match find_inst_op(v)? {
                Op::I32BinImm(IntBinOp::Shl, x, 3) | Op::I32BinImm(IntBinOp::Mul, x, 8) => x,
                Op::I32Bin(IntBinOp::Shl, x, y)
                    if matches!(find_inst_op(y), Some(Op::ConstI32(3))) =>
                {
                    x
                }
                Op::I32Bin(IntBinOp::Mul, x, y)
                    if matches!(find_inst_op(y), Some(Op::ConstI32(8))) =>
                {
                    x
                }
                Op::I32Bin(IntBinOp::Mul, x, y)
                    if matches!(find_inst_op(x), Some(Op::ConstI32(8))) =>
                {
                    y
                }
                _ => return None,
            };
            let pos = bb.params.iter().position(|&p| p == iv_v)?;
            matches!(p_kinds[pos], ParamKind::Step1(_)).then_some(pos)
        };
        let resolve_addr = |mut v: Val, mut off: u64| -> Option<AddrForm> {
            if let Some(Op::I32BinImm(IntBinOp::Add, inner, k)) = find_inst_op(v)
                && k >= 0
                && off
                    .checked_add(k as u64)
                    .is_some_and(|s| s <= u32::MAX as u64)
            {
                v = inner;
                off += k as u64;
            }
            if let Some(pos) = bb.params.iter().position(|&p| p == v)
                && matches!(p_kinds[pos], ParamKind::Step8(_))
            {
                return Some(AddrForm::Step8Ptr { ptr_pos: pos, off });
            }
            if let Some(iv_pos) = match_scaled_iv(v) {
                return Some(AddrForm::Indexed {
                    base: None,
                    iv_pos,
                    off,
                });
            }
            if let Some(Op::I32Bin(IntBinOp::Add, x, y)) = find_inst_op(v) {
                if let Some(iv_pos) = match_scaled_iv(y)
                    && !is_in_bb(x)
                {
                    return Some(AddrForm::Indexed {
                        base: Some(x),
                        iv_pos,
                        off,
                    });
                }
                if let Some(iv_pos) = match_scaled_iv(x)
                    && !is_in_bb(y)
                {
                    return Some(AddrForm::Indexed {
                        base: Some(y),
                        iv_pos,
                        off,
                    });
                }
            }
            None
        };

        let (Some(dst_form), Some(src_form)) = (
            resolve_addr(dst_addr_v, dst_store_off),
            resolve_addr(src_addr_v, src_load_off),
        ) else {
            continue;
        };

        let find_next_pos = |v: Val| -> Option<(usize, bool)> {
            for (pi, &pk) in p_kinds.iter().enumerate() {
                match pk {
                    ParamKind::Step1(nv) if nv == v => return Some((pi, false)),
                    ParamKind::Step8(nv) if nv == v => return Some((pi, true)),
                    _ => {}
                }
            }
            None
        };
        #[derive(Clone, Copy)]
        enum LimSpec {
            Val(Val),
            Const(i32),
        }
        let (cmp_pos, cmp_is_step8, lim_spec, is_signed_lt) = match kind {
            CmpBranchKind::I32(cop) => match cop {
                CmpOp::LtU | CmpOp::Ne => {
                    if let Some((pos, s8)) = find_next_pos(a)
                        && !is_in_bb(b)
                    {
                        (pos, s8, LimSpec::Val(b), false)
                    } else if cop == CmpOp::Ne
                        && let Some((pos, s8)) = find_next_pos(b)
                        && !is_in_bb(a)
                    {
                        (pos, s8, LimSpec::Val(a), false)
                    } else {
                        continue;
                    }
                }
                CmpOp::GtU => {
                    if let Some((pos, s8)) = find_next_pos(b)
                        && !is_in_bb(a)
                    {
                        (pos, s8, LimSpec::Val(a), false)
                    } else {
                        continue;
                    }
                }
                CmpOp::LtS => {
                    if let Some((pos, s8)) = find_next_pos(a)
                        && !is_in_bb(b)
                    {
                        (pos, s8, LimSpec::Val(b), true)
                    } else {
                        continue;
                    }
                }
                CmpOp::GtS => {
                    if let Some((pos, s8)) = find_next_pos(b)
                        && !is_in_bb(a)
                    {
                        (pos, s8, LimSpec::Val(a), true)
                    } else {
                        continue;
                    }
                }
                _ => continue,
            },
            CmpBranchKind::I32Imm(cop @ (CmpOp::LtU | CmpOp::LtS | CmpOp::Ne), imm) => {
                if let Some((pos, s8)) = find_next_pos(a) {
                    (pos, s8, LimSpec::Const(imm), cop == CmpOp::LtS)
                } else {
                    continue;
                }
            }
            _ => continue,
        };

        // Ensure no value defined inside `bb` escapes directly to any other block.
        let mut escapes = false;
        for (oi, obb) in ir.blocks.iter().enumerate() {
            if oi == bi {
                continue;
            }
            for ins in &obb.insts {
                ins.op.for_each_use(&ir.val_pool, |v| {
                    if is_in_bb(v) {
                        escapes = true;
                    }
                });
                if escapes {
                    break;
                }
            }
            if !escapes {
                obb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                    if is_in_bb(v) {
                        escapes = true;
                    }
                });
            }
            if escapes {
                break;
            }
        }
        if escapes {
            continue;
        }

        #[derive(Clone, Copy)]
        enum ExitArgPlan {
            External(Val),
            EntryParam(usize),
            FinalStep1(usize),
            FinalStep8(usize),
        }
        let mut exit_plans: Vec<ExitArgPlan> = Vec::with_capacity(else_args.len as usize);
        let mut exit_ok = true;
        for &ev in ir.pool_slice(else_args) {
            if !is_in_bb(ev) {
                exit_plans.push(ExitArgPlan::External(ev));
            } else if let Some(pi) = bb.params.iter().position(|&p| p == ev) {
                if matches!(p_kinds[pi], ParamKind::Invariant) {
                    exit_plans.push(ExitArgPlan::EntryParam(pi));
                } else {
                    exit_ok = false;
                    break;
                }
            } else if let Some((pi, s8)) = find_next_pos(ev) {
                exit_plans.push(if s8 {
                    ExitArgPlan::FinalStep8(pi)
                } else {
                    ExitArgPlan::FinalStep1(pi)
                });
            } else {
                exit_ok = false;
                break;
            }
        }
        if !exit_ok {
            continue;
        }

        let entry_vals: Vec<Val> = entry_slice.to_vec();
        let cmp_init = entry_vals[cmp_pos];

        // Emit all guard checks into a dedicated `guard_bb` inserted on the unique entry edge
        // `pre_idx -> bi`, so `CmpBranch` / `BranchIf` entry guards stay untouched and clean!
        let guard_bb_id = BlockId(ir.blocks.len() as u32);
        ir.blocks.push(Block {
            params: Vec::new(),
            insts: Vec::new(),
            term: Term::Unreachable,
            is_loop_header: false,
            preds: 1,
        });
        let guard_idx = guard_bb_id.0 as usize;

        let emit_pre = |ir: &mut IrFunc, ty: Ty, op: Op| -> Val {
            let v = ir.push_val(ty);
            ir.blocks[guard_idx].insts.push(Inst { res: Some(v), op });
            v
        };
        let lim_val = match lim_spec {
            LimSpec::Val(v) => v,
            LimSpec::Const(c) => emit_pre(ir, Ty::I32, Op::ConstI32(c)),
        };

        let mut guard_ok = emit_pre(ir, Ty::I32, Op::I32Cmp(CmpOp::LtU, cmp_init, lim_val));
        if is_signed_lt {
            let lim_nonneg = emit_pre(ir, Ty::I32, Op::I32CmpImm(CmpOp::LeU, lim_val, i32::MAX));
            guard_ok = emit_pre(ir, Ty::I32, Op::I32Bin(IntBinOp::And, guard_ok, lim_nonneg));
        }
        let diff = emit_pre(ir, Ty::I32, Op::I32Bin(IntBinOp::Sub, lim_val, cmp_init));
        let count_v = if cmp_is_step8 {
            let rem = emit_pre(ir, Ty::I32, Op::I32BinImm(IntBinOp::And, diff, 7));
            let aligned = emit_pre(ir, Ty::I32, Op::I32Eqz(rem));
            guard_ok = emit_pre(ir, Ty::I32, Op::I32Bin(IntBinOp::And, guard_ok, aligned));
            emit_pre(ir, Ty::I32, Op::I32BinImm(IntBinOp::ShrU, diff, 3))
        } else {
            diff
        };
        let cnt_ge4 = emit_pre(ir, Ty::I32, Op::I32CmpImm(CmpOp::GeU, count_v, 4));
        let cnt_le_max = emit_pre(ir, Ty::I32, Op::I32CmpImm(CmpOp::LeU, count_v, 0x1fff_ffff));
        guard_ok = emit_pre(ir, Ty::I32, Op::I32Bin(IntBinOp::And, guard_ok, cnt_ge4));
        guard_ok = emit_pre(ir, Ty::I32, Op::I32Bin(IntBinOp::And, guard_ok, cnt_le_max));

        let count64 = emit_pre(ir, Ty::I64, Op::I64ExtendI32U(count_v));
        let byte_len64 = emit_pre(ir, Ty::I64, Op::I64BinImm(IntBinOp::Shl, count64, 3));
        let u32_max64 = emit_pre(ir, Ty::I64, Op::ConstI64(u32::MAX as i64));

        let build_range64 = |ir: &mut IrFunc, form: AddrForm, guard_ok: &mut Val| -> (Val, Val) {
            let ep = |ir: &mut IrFunc, ty: Ty, op: Op| -> Val {
                let v = ir.push_val(ty);
                ir.blocks[guard_idx].insts.push(Inst { res: Some(v), op });
                v
            };
            let (raw_start64, off) = match form {
                AddrForm::Indexed { base, iv_pos, off } => {
                    let iv0 = entry_vals[iv_pos];
                    let iv0_64 = ep(ir, Ty::I64, Op::I64ExtendI32U(iv0));
                    let iv_end64 = ep(ir, Ty::I64, Op::I64Bin(IntBinOp::Add, iv0_64, count64));
                    let scaled_end64 = ep(ir, Ty::I64, Op::I64BinImm(IntBinOp::Shl, iv_end64, 3));
                    let scaled_start64 = ep(ir, Ty::I64, Op::I64BinImm(IntBinOp::Shl, iv0_64, 3));
                    if let Some(bv) = base {
                        let b64 = ep(ir, Ty::I64, Op::I64ExtendI32U(bv));
                        let total_end64 =
                            ep(ir, Ty::I64, Op::I64Bin(IntBinOp::Add, b64, scaled_end64));
                        let no_wrap =
                            ep(ir, Ty::I32, Op::I64Cmp(CmpOp::LeU, total_end64, u32_max64));
                        *guard_ok = ep(ir, Ty::I32, Op::I32Bin(IntBinOp::And, *guard_ok, no_wrap));
                        let s64 = ep(ir, Ty::I64, Op::I64Bin(IntBinOp::Add, b64, scaled_start64));
                        (s64, off)
                    } else {
                        let no_wrap =
                            ep(ir, Ty::I32, Op::I64Cmp(CmpOp::LeU, scaled_end64, u32_max64));
                        *guard_ok = ep(ir, Ty::I32, Op::I32Bin(IntBinOp::And, *guard_ok, no_wrap));
                        (scaled_start64, off)
                    }
                }
                AddrForm::Step8Ptr { ptr_pos, off } => {
                    let p0 = entry_vals[ptr_pos];
                    let p0_64 = ep(ir, Ty::I64, Op::I64ExtendI32U(p0));
                    let p_end64 = ep(ir, Ty::I64, Op::I64Bin(IntBinOp::Add, p0_64, byte_len64));
                    let no_wrap = ep(ir, Ty::I32, Op::I64Cmp(CmpOp::LeU, p_end64, u32_max64));
                    *guard_ok = ep(ir, Ty::I32, Op::I32Bin(IntBinOp::And, *guard_ok, no_wrap));
                    (p0_64, off)
                }
            };
            let start64 = if off != 0 {
                let off64 = ep(ir, Ty::I64, Op::ConstI64(off as i64));
                let s = ep(ir, Ty::I64, Op::I64Bin(IntBinOp::Add, raw_start64, off64));
                let no_wrap = ep(ir, Ty::I32, Op::I64Cmp(CmpOp::LeU, s, u32_max64));
                *guard_ok = ep(ir, Ty::I32, Op::I32Bin(IntBinOp::And, *guard_ok, no_wrap));
                s
            } else {
                raw_start64
            };
            let end64 = ep(ir, Ty::I64, Op::I64Bin(IntBinOp::Add, start64, byte_len64));
            if off != 0 {
                let end_no_wrap = ep(ir, Ty::I32, Op::I64Cmp(CmpOp::LeU, end64, u32_max64));
                *guard_ok = ep(
                    ir,
                    Ty::I32,
                    Op::I32Bin(IntBinOp::And, *guard_ok, end_no_wrap),
                );
            }
            (start64, end64)
        };
        let (dst_start64, dst_end64) = build_range64(ir, dst_form, &mut guard_ok);
        let (src_start64, src_end64) = build_range64(ir, src_form, &mut guard_ok);

        let mem_pages = emit_pre(ir, Ty::I32, Op::MemSize);
        let mem_pages64 = emit_pre(ir, Ty::I64, Op::I64ExtendI32U(mem_pages));
        let mem_bytes64 = if module.memory_page_size_log2 == 0 {
            mem_pages64
        } else {
            emit_pre(
                ir,
                Ty::I64,
                Op::I64BinImm(
                    IntBinOp::Shl,
                    mem_pages64,
                    i32::from(module.memory_page_size_log2),
                ),
            )
        };
        let dst_in_bounds = emit_pre(ir, Ty::I32, Op::I64Cmp(CmpOp::LeU, dst_end64, mem_bytes64));
        let src_in_bounds = emit_pre(ir, Ty::I32, Op::I64Cmp(CmpOp::LeU, src_end64, mem_bytes64));
        guard_ok = emit_pre(
            ir,
            Ty::I32,
            Op::I32Bin(IntBinOp::And, guard_ok, dst_in_bounds),
        );
        guard_ok = emit_pre(
            ir,
            Ty::I32,
            Op::I32Bin(IntBinOp::And, guard_ok, src_in_bounds),
        );

        let same_base = emit_pre(ir, Ty::I32, Op::I64Cmp(CmpOp::Eq, dst_start64, src_start64));
        let dst_before = emit_pre(ir, Ty::I32, Op::I64Cmp(CmpOp::LeU, dst_end64, src_start64));
        let src_before = emit_pre(ir, Ty::I32, Op::I64Cmp(CmpOp::LeU, src_end64, dst_start64));
        let no_ov1 = emit_pre(ir, Ty::I32, Op::I32Bin(IntBinOp::Or, same_base, dst_before));
        let no_ov = emit_pre(ir, Ty::I32, Op::I32Bin(IntBinOp::Or, no_ov1, src_before));
        guard_ok = emit_pre(ir, Ty::I32, Op::I32Bin(IntBinOp::And, guard_ok, no_ov));

        let fast_bb_id = BlockId(ir.blocks.len() as u32);
        let mut fast_insts: Vec<Inst> = Vec::new();
        let emit_fast = |ir: &mut IrFunc, insts: &mut Vec<Inst>, ty: Ty, op: Op| -> Val {
            let v = ir.push_val(ty);
            insts.push(Inst { res: Some(v), op });
            v
        };
        let dst_u32 = emit_fast(ir, &mut fast_insts, Ty::I32, Op::I32WrapI64(dst_start64));
        let src_u32 = emit_fast(ir, &mut fast_insts, Ty::I32, Op::I32WrapI64(src_start64));
        fast_insts.push(Inst {
            res: None,
            op: Op::F64AxpyLoop {
                dst: dst_u32,
                src: src_u32,
                count: count_v,
                scale: scale_v,
                is_sub,
            },
        });
        let mut fast_exit_vals: Vec<Val> = Vec::with_capacity(exit_plans.len());
        let mut byte_len32: Option<Val> = None;
        for plan in exit_plans {
            match plan {
                ExitArgPlan::External(v) => fast_exit_vals.push(v),
                ExitArgPlan::EntryParam(pi) => fast_exit_vals.push(entry_vals[pi]),
                ExitArgPlan::FinalStep1(pi) => {
                    let v = emit_fast(
                        ir,
                        &mut fast_insts,
                        Ty::I32,
                        Op::I32Bin(IntBinOp::Add, entry_vals[pi], count_v),
                    );
                    fast_exit_vals.push(v);
                }
                ExitArgPlan::FinalStep8(pi) => {
                    let bl = *byte_len32.get_or_insert_with(|| {
                        emit_fast(
                            ir,
                            &mut fast_insts,
                            Ty::I32,
                            Op::I32BinImm(IntBinOp::Shl, count_v, 3),
                        )
                    });
                    let v = emit_fast(
                        ir,
                        &mut fast_insts,
                        Ty::I32,
                        Op::I32Bin(IntBinOp::Add, entry_vals[pi], bl),
                    );
                    fast_exit_vals.push(v);
                }
            }
        }
        let Ok(fast_else_args) = ir.push_pool(&fast_exit_vals) else {
            ir.blocks.pop();
            continue;
        };
        ir.blocks.push(Block {
            params: Vec::new(),
            insts: fast_insts,
            term: Term::Jump {
                target: else_bb,
                args: fast_else_args,
            },
            is_loop_header: false,
            preds: 1,
        });
        ir.blocks[else_bb.0 as usize].preds = ir.blocks[else_bb.0 as usize].preds.saturating_add(1);
        ir.blocks[guard_idx].term = Term::BranchIf {
            cond: guard_ok,
            then_bb: fast_bb_id,
            then_args: ValRange::EMPTY,
            else_bb: bi_id,
            else_args: entry_args,
        };
        match (&mut ir.blocks[pre_idx].term, pre_edge) {
            (Term::Jump { target, args }, PreEdge::Jump) => {
                *target = guard_bb_id;
                *args = ValRange::EMPTY;
            }
            (
                Term::BranchIf {
                    then_bb, then_args, ..
                }
                | Term::CmpBranch {
                    then_bb, then_args, ..
                },
                PreEdge::ThenArm,
            ) => {
                *then_bb = guard_bb_id;
                *then_args = ValRange::EMPTY;
            }
            (
                Term::BranchIf {
                    else_bb: eb,
                    else_args: ea,
                    ..
                }
                | Term::CmpBranch {
                    else_bb: eb,
                    else_args: ea,
                    ..
                },
                PreEdge::ElseArm,
            ) => {
                *eb = guard_bb_id;
                *ea = ValRange::EMPTY;
            }
            _ => unreachable!(),
        }
        changed = true;
    }

    changed
}
