//! SIMD vectorization of counted loops and pure nested loops.

use super::cfg::{rewrite_op_uses_with, rewrite_term_uses_with};
use super::{CfgDom, HashMap, HashSet, Res, fx_map, fx_set};
use crate::x64::ir::{
    Block, BlockId, CmpBranchKind, CmpOp, FloatBinOp, FloatUnOp, Inst, IntBinOp, IrFunc, LoadKind,
    Op, StoreKind, Term, Ty, Val, ValRange, VecElemKind, VecReduceKind,
};
use crate::x64::module::{MAX_BLOCKS_PER_FN, MAX_IR_VALS_PER_FN, MAX_VAL_POOL_PER_FN, X64Module};

/// Vectorizes bounds-check-free rotated byte-sum reduction loops (`acc += mem.u8[i + off]; i += 1;
/// i <u limit`) using 16-byte SSE2 `psadbw` + `paddq` chunks followed by the original scalar tail
/// loop for the `< 16` remainder. 100% wrap-proof and bit-exact modulo `2^32`.
pub(super) fn vectorize_byte_sum_loops(ir: &mut IrFunc, module: &X64Module) -> bool {
    if module.memory64 {
        return false;
    }
    let orig_blocks = ir.blocks.len();
    let mut changed = false;

    for bi in 1..orig_blocks {
        if ir.blocks.len() + 4 > MAX_BLOCKS_PER_FN
            || ir.val_tys.len() + 32 > MAX_IR_VALS_PER_FN
            || ir.val_pool.len() + 96 > MAX_VAL_POOL_PER_FN
        {
            break;
        }
        let bb = &ir.blocks[bi];
        if !bb.is_loop_header || bb.params.len() < 2 || bb.insts.len() != 3 {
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

        // Match the 3 loop instructions: checked `I32Load8U(iv, off)`, `acc + byte`, `iv + 1`.
        let mut load_info: Option<(Val, Val, u64)> = None; // (byte_v, addr, offset)
        let mut inc_info: Option<(Val, Val)> = None; // (next_i, iv)
        let mut add_info: Option<(Val, Val, Val)> = None; // (next_acc, x, y)
        for inst in &bb.insts {
            let Some(res) = inst.res else {
                load_info = None;
                break;
            };
            match inst.op {
                Op::Load {
                    kind: LoadKind::I32Load8U,
                    addr,
                    offset,
                    checked: true,
                } if load_info.is_none() => {
                    load_info = Some((res, addr, offset));
                }
                Op::I32BinImm(IntBinOp::Add, base, 1) if inc_info.is_none() => {
                    inc_info = Some((res, base));
                }
                Op::I32Bin(IntBinOp::Add, x, y) if add_info.is_none() => {
                    add_info = Some((res, x, y));
                }
                _ => {
                    load_info = None;
                    break;
                }
            }
        }
        let (Some((byte_v, load_addr, offset)), Some((next_i, iv_param)), Some((next_acc, ax, ay))) =
            (load_info, inc_info, add_info)
        else {
            continue;
        };
        if load_addr != iv_param || offset.checked_add(16).is_none() {
            continue;
        }
        let acc_param = if ax == byte_v {
            ay
        } else if ay == byte_v {
            ax
        } else {
            continue;
        };
        if iv_param == acc_param {
            continue;
        }
        let Some(iv_idx) = bb.params.iter().position(|&p| p == iv_param) else {
            continue;
        };
        let Some(acc_idx) = bb.params.iter().position(|&p| p == acc_param) else {
            continue;
        };
        if ir.val_tys[iv_param.0 as usize] != Ty::I32 || ir.val_tys[acc_param.0 as usize] != Ty::I32
        {
            continue;
        }

        // Verify backedge updates `(iv -> next_i, acc -> next_acc)` and leaves other params invariant.
        let then_slice = ir.pool_slice(then_args);
        if then_slice[iv_idx] != next_i || then_slice[acc_idx] != next_acc {
            continue;
        }
        let mut backedge_ok = true;
        for (j, (&p, &ta)) in bb.params.iter().zip(then_slice).enumerate() {
            if j != iv_idx && j != acc_idx && ta != p {
                backedge_ok = false;
                break;
            }
        }
        if !backedge_ok {
            continue;
        }

        // Collect all values defined inside `bi`.
        let mut bi_defs: Vec<Val> = Vec::with_capacity(bb.params.len() + 3);
        bi_defs.extend_from_slice(&bb.params);
        bi_defs.push(byte_v);
        bi_defs.push(next_i);
        bi_defs.push(next_acc);
        let is_bi_def = |v: Val| bi_defs.contains(&v);

        // Normalize loop continuation condition to `next_i <u limit`.
        let limit_spec: Result<Val, i32> = match kind {
            CmpBranchKind::I32(CmpOp::LtU) if a == next_i && !is_bi_def(b) => Ok(b),
            CmpBranchKind::I32(CmpOp::GtU) if b == next_i && !is_bi_def(a) => Ok(a),
            CmpBranchKind::I32Imm(CmpOp::LtU, imm) if a == next_i && imm > 0 => Err(imm),
            _ => continue,
        };

        // Ensure no outside block directly uses any value defined in `bi` and no `BrTable` targets `bi`.
        let mut outside_preds = 0usize;
        let mut safe_cfg = true;
        for (ob, obb) in ir.blocks.iter().enumerate() {
            if ob == bi {
                continue;
            }
            for inst in &obb.insts {
                inst.op.for_each_use(&ir.val_pool, |v| {
                    if is_bi_def(v) {
                        safe_cfg = false;
                    }
                });
            }
            obb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                if is_bi_def(v) {
                    safe_cfg = false;
                }
            });
            match obb.term {
                Term::Jump { target, args } if target == bi_id => {
                    if args.len as usize != ir.blocks[bi].params.len() {
                        safe_cfg = false;
                    }
                    outside_preds += 1;
                }
                Term::BranchIf {
                    then_bb: tb,
                    then_args: ta,
                    else_bb: eb,
                    else_args: ea,
                    ..
                }
                | Term::CmpBranch {
                    then_bb: tb,
                    then_args: ta,
                    else_bb: eb,
                    else_args: ea,
                    ..
                } => {
                    if tb == bi_id {
                        if ta.len as usize != ir.blocks[bi].params.len() {
                            safe_cfg = false;
                        }
                        outside_preds += 1;
                    }
                    if eb == bi_id {
                        if ea.len as usize != ir.blocks[bi].params.len() {
                            safe_cfg = false;
                        }
                        outside_preds += 1;
                    }
                }
                Term::BrTable { table_idx, .. }
                    if ir.br_tables[table_idx as usize]
                        .unique_edges
                        .iter()
                        .any(|&(t, _)| t == bi_id) =>
                {
                    safe_cfg = false;
                }
                _ => {}
            }
            if !safe_cfg {
                break;
            }
        }
        if !safe_cfg || outside_preds == 0 {
            continue;
        }

        // Verify every `else_args` element can be materialized cleanly after the vector loop.
        let orig_else_args: Vec<Val> = ir.pool_slice(else_args).to_vec();
        let orig_params: Vec<Val> = ir.blocks[bi].params.clone();
        let else_ok = orig_else_args.iter().all(|&ev| {
            !is_bi_def(ev)
                || ev == next_acc
                || ev == next_i
                || orig_params
                    .iter()
                    .enumerate()
                    .any(|(j, &p)| j != iv_idx && j != acc_idx && p == ev)
        });
        if !else_ok {
            continue;
        }

        // Build `pre_vec` -> `pre_vec2` -> `vec_run` -> (`bi` | `else_bb`) using `Op::MemByteSum`
        // (lowered to 64B unrolled AVX2 `vpsadbw ymm`, 16B SSE2 `psadbw`, or 16B NEON on AArch64).
        let pre_vec_id = BlockId(ir.blocks.len() as u32);
        let pre_vec2_id = BlockId(pre_vec_id.0 + 1);
        let vec_run_id = BlockId(pre_vec_id.0 + 2);

        let mut pv: Vec<Val> = Vec::with_capacity(orig_params.len());
        for &op in &orig_params {
            pv.push(ir.push_val(ir.val_tys[op.0 as usize]));
        }
        let mut pre_vec_insts = Vec::new();
        let limit_v = match limit_spec {
            Ok(v) => v,
            Err(imm) => {
                let lv = ir.push_val(Ty::I32);
                pre_vec_insts.push(Inst {
                    res: Some(lv),
                    op: Op::ConstI32(imm),
                });
                lv
            }
        };
        let Ok(pv_range) = ir.push_pool(&pv) else {
            continue;
        };

        let rem_v = ir.push_val(Ty::I32);
        let vec_cnt_v = ir.push_val(Ty::I32);
        let Ok(pv_range2) = ir.push_pool(&pv) else {
            continue;
        };

        let vsum_v = ir.push_val(Ty::I32);
        let vi_next = ir.push_val(Ty::I32);
        let acc_after_v = ir.push_val(Ty::I32);
        let mut tail_args_vec = pv.clone();
        tail_args_vec[iv_idx] = vi_next;
        tail_args_vec[acc_idx] = acc_after_v;
        let Ok(tail_args_range) = ir.push_pool(&tail_args_vec) else {
            continue;
        };
        let mut done_exit_vec = Vec::with_capacity(orig_else_args.len());
        for &ev in &orig_else_args {
            if ev == next_acc {
                done_exit_vec.push(acc_after_v);
            } else if ev == next_i {
                done_exit_vec.push(vi_next);
            } else if let Some(j) = orig_params.iter().position(|&p| p == ev) {
                done_exit_vec.push(pv[j]);
            } else {
                done_exit_vec.push(ev);
            }
        }
        let Ok(done_exit_range) = ir.push_pool(&done_exit_vec) else {
            continue;
        };

        // Retarget outside edges currently entering `bi` -> `pre_vec_id`.
        for (ob, obb) in ir.blocks.iter_mut().enumerate() {
            if ob == bi {
                continue;
            }
            match &mut obb.term {
                Term::Jump { target, .. } => {
                    if *target == bi_id {
                        *target = pre_vec_id;
                    }
                }
                Term::BranchIf {
                    then_bb: tb,
                    else_bb: eb,
                    ..
                }
                | Term::CmpBranch {
                    then_bb: tb,
                    else_bb: eb,
                    ..
                } => {
                    if *tb == bi_id {
                        *tb = pre_vec_id;
                    }
                    if *eb == bi_id {
                        *eb = pre_vec_id;
                    }
                }
                _ => {}
            }
        }

        ir.blocks.push(Block {
            params: pv.clone(),
            insts: pre_vec_insts,
            term: Term::CmpBranch {
                kind: CmpBranchKind::I32(CmpOp::LtU),
                a: pv[iv_idx],
                b: limit_v,
                then_bb: pre_vec2_id,
                then_args: ValRange::EMPTY,
                else_bb: bi_id,
                else_args: pv_range,
            },
            is_loop_header: false,
            preds: outside_preds as u32,
        });
        ir.blocks.push(Block {
            params: Vec::new(),
            insts: vec![
                Inst {
                    res: Some(rem_v),
                    op: Op::I32Bin(IntBinOp::Sub, limit_v, pv[iv_idx]),
                },
                Inst {
                    res: Some(vec_cnt_v),
                    op: Op::I32BinImm(IntBinOp::And, rem_v, -16),
                },
            ],
            term: Term::CmpBranch {
                kind: CmpBranchKind::I32Imm(CmpOp::Ne, 0),
                a: vec_cnt_v,
                b: vec_cnt_v,
                then_bb: vec_run_id,
                then_args: ValRange::EMPTY,
                else_bb: bi_id,
                else_args: pv_range2,
            },
            is_loop_header: false,
            preds: 1,
        });
        ir.blocks.push(Block {
            params: Vec::new(),
            insts: vec![
                Inst {
                    res: Some(vsum_v),
                    op: Op::MemByteSum {
                        base: pv[iv_idx],
                        count: vec_cnt_v,
                        offset,
                    },
                },
                Inst {
                    res: Some(vi_next),
                    op: Op::I32Bin(IntBinOp::Add, pv[iv_idx], vec_cnt_v),
                },
                Inst {
                    res: Some(acc_after_v),
                    op: Op::I32Bin(IntBinOp::Add, pv[acc_idx], vsum_v),
                },
            ],
            term: Term::CmpBranch {
                kind: CmpBranchKind::I32(CmpOp::LtU),
                a: vi_next,
                b: limit_v,
                then_bb: bi_id,
                then_args: tail_args_range,
                else_bb,
                else_args: done_exit_range,
            },
            is_loop_header: false,
            preds: 1,
        });
        changed = true;
    }

    changed
}

/// Vectorizes rotated single-block counted `f64` AXPY loops (`dst[k] = dst[k] (+/-) scale * src[k]`)
/// — supporting both indexed (`base + (iv << 3)`) and byte-pointer (`p_dst += 8, p_src += 8`) forms —
/// into a preheader-guarded `Op::F64AxpyLoop` (2×-unrolled 256-bit AVX2 / 128-bit SSE2 / 128-bit NEON)
/// with fallback to the exact original scalar loop on small counts, OOB, `u32` wrap, or partial overlap.
pub(super) fn vectorize_f64_axpy_loops(ir: &mut IrFunc, module: &X64Module) -> bool {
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

        // Find unique non-loop predecessor edge entering `bi` (supports `Jump`, `BranchIf`, and
        // `CmpBranch` entry guards created by `rotate_counted_loops`!).
        #[derive(Clone, Copy)]
        enum PreEdge {
            Jump,
            ThenArm,
            ElseArm,
        }
        let mut pre_opt: Option<(usize, PreEdge, ValRange)> = None;
        let mut multi_pre = false;
        for (p_idx, pbb) in ir.blocks.iter().enumerate() {
            if p_idx == bi {
                continue;
            }
            let mut hit_count = 0usize;
            pbb.term.for_each_succ(&ir.br_tables, |s| {
                if s == bi_id {
                    hit_count += 1;
                }
            });
            if hit_count > 0 {
                if hit_count > 1 || pre_opt.is_some() {
                    multi_pre = true;
                    break;
                }
                match pbb.term {
                    Term::Jump { target, args }
                        if target == bi_id && args.len as usize == bb.params.len() =>
                    {
                        pre_opt = Some((p_idx, PreEdge::Jump, args));
                    }
                    Term::BranchIf {
                        then_bb,
                        then_args,
                        else_bb,
                        else_args,
                        ..
                    }
                    | Term::CmpBranch {
                        then_bb,
                        then_args,
                        else_bb,
                        else_args,
                        ..
                    } => {
                        if then_bb == bi_id
                            && else_bb != bi_id
                            && then_args.len as usize == bb.params.len()
                        {
                            pre_opt = Some((p_idx, PreEdge::ThenArm, then_args));
                        } else if else_bb == bi_id
                            && then_bb != bi_id
                            && else_args.len as usize == bb.params.len()
                        {
                            pre_opt = Some((p_idx, PreEdge::ElseArm, else_args));
                        } else {
                            multi_pre = true;
                            break;
                        }
                    }
                    _ => {
                        multi_pre = true;
                        break;
                    }
                }
            }
        }
        let Some((pre_idx, pre_edge, entry_args)) = pre_opt else {
            continue;
        };
        if multi_pre {
            continue;
        }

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
        let mem_bytes64 = emit_pre(ir, Ty::I64, Op::I64BinImm(IntBinOp::Shl, mem_pages64, 16));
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

/// General counted-loop auto-vectorizer over linear memory 0 (`memory32`):
/// matches rotated single-block counted loops (both indexed `base + (i << shift)` and
/// pointer-stepped `p += elem_bytes`) and rewrites them into preheader-guarded:
/// - `Op::VecElemLoop`: `dst[k] = src_a[k] <op> src_b[k]` or `src_a[k] <op> scalar`
///   across `i32`, `i64`, `f32`, `f64` (exact IEEE-754 lane parity and exact alias guards).
/// - `Op::VecReduceLoop`: bit-exact associative integer reductions (`i32`/`i64` sum & xor,
///   plus `i32` dot product `sum(a[k] * b[k])`).
pub(super) fn vectorize_general_counted_loops(ir: &mut IrFunc, module: &X64Module) -> bool {
    if module.memory64 || module.memory.is_none() {
        return false;
    }
    let orig_blocks = ir.blocks.len();
    if orig_blocks < 2 {
        return false;
    }
    let mut changed = false;

    #[derive(Clone, Copy)]
    enum PreEdge {
        Jump,
        ThenArm,
        ElseArm,
    }
    #[derive(Clone, Copy)]
    enum AddrForm {
        Indexed {
            base: Option<Val>,
            iv_pos: usize,
            off: u64,
        },
        StepPtr {
            ptr_pos: usize,
            off: u64,
        },
    }
    #[derive(Clone, Copy)]
    enum LimSpec {
        Val(Val),
        Const(i32),
    }
    #[derive(Clone, Copy)]
    enum MatchPlan {
        Elem {
            kind: VecElemKind,
            dst: AddrForm,
            src_a: AddrForm,
            src_b_addr: Option<AddrForm>,
            src_b_scalar: Option<Val>,
            src_b_const_i32: Option<i32>,
            src_b_const_i64: Option<i64>,
        },
        Reduce {
            kind: VecReduceKind,
            acc_pos: usize,
            src_a: AddrForm,
            src_b: Option<AddrForm>,
            src_b_scalar: Option<Val>,
            src_b_const: Option<i32>,
            acc_next: Val,
        },
    }
    #[derive(Clone, Copy)]
    enum ExitArgPlan {
        External(Val),
        EntryParam(usize),
        FinalStep1(usize),
        FinalStepElem(usize),
        FinalReduce,
    }

    for bi in 1..orig_blocks {
        let bb = &ir.blocks[bi];
        if ir.blocks.len() + 4 > MAX_BLOCKS_PER_FN
            || ir
                .val_tys
                .len()
                .saturating_add(160)
                .saturating_add(bb.params.len())
                > MAX_IR_VALS_PER_FN
            || ir
                .val_pool
                .len()
                .saturating_add(160)
                .saturating_add(bb.params.len().saturating_mul(4))
                > MAX_VAL_POOL_PER_FN
        {
            break;
        }
        if !bb.is_loop_header || bb.params.is_empty() || bb.insts.len() < 3 || bb.insts.len() > 24 {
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

        // Find unique non-loop predecessor edge entering `bi`.
        let mut pre_opt: Option<(usize, PreEdge, ValRange)> = None;
        let mut multi_pre = false;
        for (p_idx, pbb) in ir.blocks.iter().enumerate() {
            if p_idx == bi {
                continue;
            }
            let mut hit = 0usize;
            pbb.term.for_each_succ(&ir.br_tables, |s| {
                if s == bi_id {
                    hit += 1;
                }
            });
            if hit > 0 {
                if hit > 1 || pre_opt.is_some() {
                    multi_pre = true;
                    break;
                }
                match pbb.term {
                    Term::Jump { target, args }
                        if target == bi_id && args.len as usize == bb.params.len() =>
                    {
                        pre_opt = Some((p_idx, PreEdge::Jump, args));
                    }
                    Term::BranchIf {
                        then_bb,
                        then_args,
                        else_bb,
                        else_args,
                        ..
                    }
                    | Term::CmpBranch {
                        then_bb,
                        then_args,
                        else_bb,
                        else_args,
                        ..
                    } => {
                        if then_bb == bi_id && then_args.len as usize == bb.params.len() {
                            pre_opt = Some((p_idx, PreEdge::ThenArm, then_args));
                        } else if else_bb == bi_id && else_args.len as usize == bb.params.len() {
                            pre_opt = Some((p_idx, PreEdge::ElseArm, else_args));
                        } else {
                            multi_pre = true;
                            break;
                        }
                    }
                    _ => {
                        multi_pre = true;
                        break;
                    }
                }
            }
        }
        let Some((pre_idx, pre_edge, entry_args)) = pre_opt else {
            continue;
        };
        if multi_pre {
            continue;
        }

        // Collect values defined inside `bi` and reject any block whose internal defs escape directly.
        let bb = &ir.blocks[bi];
        let mut bi_defs: Vec<Val> = Vec::with_capacity(bb.params.len() + bb.insts.len());
        bi_defs.extend_from_slice(&bb.params);
        for inst in &bb.insts {
            if let Some(r) = inst.res {
                bi_defs.push(r);
            }
        }
        let is_bi_def = |v: Val| bi_defs.contains(&v);
        let mut escapes = false;
        for (oi, obb) in ir.blocks.iter().enumerate() {
            if oi == bi {
                continue;
            }
            for inst in &obb.insts {
                inst.op.for_each_use(&ir.val_pool, |v| {
                    if is_bi_def(v) {
                        escapes = true;
                    }
                });
            }
            obb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                if is_bi_def(v) {
                    escapes = true;
                }
            });
            if escapes {
                break;
            }
        }
        if escapes {
            continue;
        }

        // Inspect side-effecting ops in `bi`: allow only 0 or 1 `Store`/`StoreScaled`, NO calls/traps/globals!
        // Also track every `Load`/`LoadScaled` and every `BoundsCheck` so we can prove NO unmatched
        // load or non-subsumed bounds check can be skipped!
        let mut store_idx: Option<usize> = None;
        let mut load_vals: Vec<Val> = Vec::new();
        let mut bounds_checks: Vec<(Val, u64)> = Vec::new();
        let mut has_bad_side_effect = false;
        for (ii, inst) in bb.insts.iter().enumerate() {
            match inst.op {
                Op::Store {
                    kind: StoreKind::I32 | StoreKind::I64 | StoreKind::F32 | StoreKind::F64,
                    ..
                }
                | Op::StoreScaled {
                    kind: StoreKind::I32 | StoreKind::I64 | StoreKind::F32 | StoreKind::F64,
                    ..
                } => {
                    if store_idx.is_some() {
                        has_bad_side_effect = true;
                        break;
                    }
                    store_idx = Some(ii);
                }
                Op::Load { .. } | Op::LoadScaled { .. } => {
                    if let Some(r) = inst.res {
                        load_vals.push(r);
                    } else {
                        has_bad_side_effect = true;
                        break;
                    }
                }
                Op::BoundsCheck { addr, end_off, .. } => {
                    bounds_checks.push((addr, end_off));
                }
                op if op.has_side_effect() => {
                    has_bad_side_effect = true;
                    break;
                }
                _ => {}
            }
        }
        if has_bad_side_effect || load_vals.len() > 2 {
            continue;
        }

        let find_inst = |v: Val| -> Option<Op> {
            bb.insts
                .iter()
                .find_map(|ins| (ins.res == Some(v)).then_some(ins.op))
        };

        // Helper: classify step-1 and step-`elem_bytes` induction params.
        let then_slice = ir.pool_slice(then_args);
        let param_step = |pi: usize| -> Option<i32> {
            let p = bb.params[pi];
            let next = then_slice[pi];
            if next == p {
                return Some(0);
            }
            if ir.val_tys[p.0 as usize] != Ty::I32 {
                return None;
            }
            match find_inst(next) {
                Some(Op::I32BinImm(IntBinOp::Add, x, step))
                    if x == p && (step == 1 || step == 4 || step == 8) =>
                {
                    Some(step)
                }
                _ => None,
            }
        };

        let parse_addr = |addr_v: Val,
                          offset: u64,
                          scaled_bytes: Option<u8>,
                          elem_shift: u8,
                          elem_bytes: i32|
         -> Option<AddrForm> {
            if let Some(sc) = scaled_bytes {
                if i32::from(sc) != elem_bytes {
                    return None;
                }
                let pi = bb.params.iter().position(|&p| p == addr_v)?;
                return (param_step(pi) == Some(1)).then_some(AddrForm::Indexed {
                    base: None,
                    iv_pos: pi,
                    off: offset,
                });
            }
            if let Some(pi) = bb.params.iter().position(|&p| p == addr_v)
                && param_step(pi) == Some(elem_bytes)
            {
                return Some(AddrForm::StepPtr {
                    ptr_pos: pi,
                    off: offset,
                });
            }
            let extract_scaled = |v: Val| -> Option<usize> {
                match find_inst(v) {
                    Some(Op::I32BinImm(IntBinOp::Shl, x, sh)) if sh == i32::from(elem_shift) => {
                        let pi = bb.params.iter().position(|&p| p == x)?;
                        (param_step(pi) == Some(1)).then_some(pi)
                    }
                    Some(Op::I32BinImm(IntBinOp::Mul, x, m)) if m == elem_bytes => {
                        let pi = bb.params.iter().position(|&p| p == x)?;
                        (param_step(pi) == Some(1)).then_some(pi)
                    }
                    _ => None,
                }
            };
            if let Some(iv_pos) = extract_scaled(addr_v) {
                return Some(AddrForm::Indexed {
                    base: None,
                    iv_pos,
                    off: offset,
                });
            }
            match find_inst(addr_v) {
                Some(Op::I32Bin(IntBinOp::Add, x, y)) => {
                    if let Some(iv_pos) = extract_scaled(y)
                        && !is_bi_def(x)
                    {
                        return Some(AddrForm::Indexed {
                            base: Some(x),
                            iv_pos,
                            off: offset,
                        });
                    }
                    if let Some(iv_pos) = extract_scaled(x)
                        && !is_bi_def(y)
                    {
                        return Some(AddrForm::Indexed {
                            base: Some(y),
                            iv_pos,
                            off: offset,
                        });
                    }
                    None
                }
                Some(Op::AddScaled {
                    is64: false,
                    base,
                    idx,
                    shift,
                    disp,
                }) if shift == elem_shift
                    && disp >= 0
                    && !is_bi_def(base)
                    && ir.val_tys[base.0 as usize] == Ty::I32 =>
                {
                    let pi = bb.params.iter().position(|&p| p == idx)?;
                    let off = offset.checked_add(disp as u64)?;
                    (param_step(pi) == Some(1) && off <= u32::MAX as u64).then_some(
                        AddrForm::Indexed {
                            base: Some(base),
                            iv_pos: pi,
                            off,
                        },
                    )
                }
                _ => None,
            }
        };

        type ParsedLoad = (Val, Option<(Val, u64)>, AddrForm);
        let parse_load =
            |v: Val, want: LoadKind, elem_shift: u8, elem_bytes: i32| -> Option<ParsedLoad> {
                match find_inst(v) {
                    Some(Op::Load {
                        kind: lk,
                        addr,
                        offset,
                        ..
                    }) if lk == want && offset <= u32::MAX as u64 => {
                        parse_addr(addr, offset, None, elem_shift, elem_bytes)
                            .map(|f| (v, Some((addr, offset)), f))
                    }
                    Some(Op::LoadScaled {
                        kind: lk,
                        addr,
                        scale,
                        offset,
                    }) if lk == want && offset <= u32::MAX as u64 => {
                        parse_addr(addr, offset, Some(scale), elem_shift, elem_bytes)
                            .map(|f| (v, None, f))
                    }
                    _ => None,
                }
            };

        // Try matching either `VecElemLoop` (1 store) or `VecReduceLoop` (0 stores).
        let (plan, elem_bytes, elem_shift) = if let Some(sii) = store_idx {
            let (skind, dst_addr_v, dst_off, dst_sh, val_v) = match bb.insts[sii].op {
                Op::Store {
                    kind,
                    addr,
                    offset,
                    val,
                    ..
                } => (kind, addr, offset, None, val),
                Op::StoreScaled {
                    kind,
                    addr,
                    scale,
                    offset,
                    val,
                } => (kind, addr, offset, Some(scale), val),
                _ => continue,
            };
            let (lkind, eb, esh) = match skind {
                StoreKind::I32 => (LoadKind::I32, 4i32, 2u8),
                StoreKind::I64 => (LoadKind::I64, 8i32, 3u8),
                StoreKind::F32 => (LoadKind::F32, 4i32, 2u8),
                StoreKind::F64 => (LoadKind::F64, 8i32, 3u8),
                _ => continue,
            };
            let mut params_ok = true;
            for pi in 0..bb.params.len() {
                if !matches!(param_step(pi), Some(s) if s == 0 || s == 1 || s == eb) {
                    params_ok = false;
                    break;
                }
            }
            if !params_ok {
                continue;
            }
            let Some(dst_form) = (dst_off <= u32::MAX as u64)
                .then(|| parse_addr(dst_addr_v, dst_off, dst_sh, esh, eb))
                .flatten()
            else {
                continue;
            };
            let Some(val_op) = find_inst(val_v) else {
                continue;
            };
            let dst_bc = dst_sh.is_none().then_some((dst_addr_v, dst_off));
            let check_loads =
                |va: Val, bca: Option<(Val, u64)>, vb: Option<(Val, Option<(Val, u64)>)>| -> bool {
                    let vb_val = vb.map(|x| x.0);
                    let bcb = vb.and_then(|x| x.1);
                    let eb64 = eb as u64;
                    load_vals.iter().all(|&lv| lv == va || vb_val == Some(lv))
                        && bounds_checks.iter().all(|&(bc_addr, bc_end)| {
                            [dst_bc, bca, bcb]
                                .into_iter()
                                .flatten()
                                .any(|(a, o)| bc_addr == a && bc_end <= o.saturating_add(eb64))
                        })
                };
            let matched_elem: Option<MatchPlan> = match (skind, val_op) {
                (StoreKind::I32, Op::I32Bin(bop, x, y)) => {
                    let vk = match bop {
                        IntBinOp::Add => Some(VecElemKind::I32Add),
                        IntBinOp::Sub => Some(VecElemKind::I32Sub),
                        IntBinOp::Mul => Some(VecElemKind::I32Mul),
                        IntBinOp::And => Some(VecElemKind::I32And),
                        IntBinOp::Or => Some(VecElemKind::I32Or),
                        IntBinOp::Xor => Some(VecElemKind::I32Xor),
                        _ => None,
                    };
                    let comm = !matches!(bop, IntBinOp::Sub);
                    vk.and_then(|kind| {
                        let lx = parse_load(x, lkind, esh, eb);
                        let ly = parse_load(y, lkind, esh, eb);
                        match (lx, ly) {
                            (Some((va, bca, fa)), Some((vb, bcb, fb)))
                                if check_loads(va, bca, Some((vb, bcb))) =>
                            {
                                Some(MatchPlan::Elem {
                                    kind,
                                    dst: dst_form,
                                    src_a: fa,
                                    src_b_addr: Some(fb),
                                    src_b_scalar: None,
                                    src_b_const_i32: None,
                                    src_b_const_i64: None,
                                })
                            }
                            (Some((va, bca, fa)), None)
                                if !is_bi_def(y) && check_loads(va, bca, None) =>
                            {
                                Some(MatchPlan::Elem {
                                    kind,
                                    dst: dst_form,
                                    src_a: fa,
                                    src_b_addr: None,
                                    src_b_scalar: Some(y),
                                    src_b_const_i32: None,
                                    src_b_const_i64: None,
                                })
                            }
                            (None, Some((va, bca, fa)))
                                if comm && !is_bi_def(x) && check_loads(va, bca, None) =>
                            {
                                Some(MatchPlan::Elem {
                                    kind,
                                    dst: dst_form,
                                    src_a: fa,
                                    src_b_addr: None,
                                    src_b_scalar: Some(x),
                                    src_b_const_i32: None,
                                    src_b_const_i64: None,
                                })
                            }
                            _ => None,
                        }
                    })
                }
                (StoreKind::I32, Op::I32BinImm(bop, x, imm)) => {
                    let vk = match bop {
                        IntBinOp::Add => Some(VecElemKind::I32Add),
                        IntBinOp::Sub => Some(VecElemKind::I32Sub),
                        IntBinOp::Mul => Some(VecElemKind::I32Mul),
                        IntBinOp::And => Some(VecElemKind::I32And),
                        IntBinOp::Or => Some(VecElemKind::I32Or),
                        IntBinOp::Xor => Some(VecElemKind::I32Xor),
                        _ => None,
                    };
                    vk.and_then(|kind| {
                        let (va, bca, fa) = parse_load(x, lkind, esh, eb)?;
                        check_loads(va, bca, None).then_some(MatchPlan::Elem {
                            kind,
                            dst: dst_form,
                            src_a: fa,
                            src_b_addr: None,
                            src_b_scalar: None,
                            src_b_const_i32: Some(imm),
                            src_b_const_i64: None,
                        })
                    })
                }
                (StoreKind::I64, Op::I64Bin(bop, x, y)) => {
                    let vk = match bop {
                        IntBinOp::Add => Some(VecElemKind::I64Add),
                        IntBinOp::Sub => Some(VecElemKind::I64Sub),
                        IntBinOp::And => Some(VecElemKind::I64And),
                        IntBinOp::Or => Some(VecElemKind::I64Or),
                        IntBinOp::Xor => Some(VecElemKind::I64Xor),
                        _ => None,
                    };
                    let comm = !matches!(bop, IntBinOp::Sub);
                    vk.and_then(|kind| {
                        let lx = parse_load(x, lkind, esh, eb);
                        let ly = parse_load(y, lkind, esh, eb);
                        match (lx, ly) {
                            (Some((va, bca, fa)), Some((vb, bcb, fb)))
                                if check_loads(va, bca, Some((vb, bcb))) =>
                            {
                                Some(MatchPlan::Elem {
                                    kind,
                                    dst: dst_form,
                                    src_a: fa,
                                    src_b_addr: Some(fb),
                                    src_b_scalar: None,
                                    src_b_const_i32: None,
                                    src_b_const_i64: None,
                                })
                            }
                            (Some((va, bca, fa)), None)
                                if !is_bi_def(y) && check_loads(va, bca, None) =>
                            {
                                Some(MatchPlan::Elem {
                                    kind,
                                    dst: dst_form,
                                    src_a: fa,
                                    src_b_addr: None,
                                    src_b_scalar: Some(y),
                                    src_b_const_i32: None,
                                    src_b_const_i64: None,
                                })
                            }
                            (None, Some((va, bca, fa)))
                                if comm && !is_bi_def(x) && check_loads(va, bca, None) =>
                            {
                                Some(MatchPlan::Elem {
                                    kind,
                                    dst: dst_form,
                                    src_a: fa,
                                    src_b_addr: None,
                                    src_b_scalar: Some(x),
                                    src_b_const_i32: None,
                                    src_b_const_i64: None,
                                })
                            }
                            _ => None,
                        }
                    })
                }
                (StoreKind::I64, Op::I64BinImm(bop, x, imm)) => {
                    let vk = match bop {
                        IntBinOp::Add => Some(VecElemKind::I64Add),
                        IntBinOp::Sub => Some(VecElemKind::I64Sub),
                        IntBinOp::And => Some(VecElemKind::I64And),
                        IntBinOp::Or => Some(VecElemKind::I64Or),
                        IntBinOp::Xor => Some(VecElemKind::I64Xor),
                        _ => None,
                    };
                    vk.and_then(|kind| {
                        let (va, bca, fa) = parse_load(x, lkind, esh, eb)?;
                        check_loads(va, bca, None).then_some(MatchPlan::Elem {
                            kind,
                            dst: dst_form,
                            src_a: fa,
                            src_b_addr: None,
                            src_b_scalar: None,
                            src_b_const_i32: None,
                            src_b_const_i64: Some(i64::from(imm)),
                        })
                    })
                }
                (StoreKind::F32, Op::F32Bin(bop, x, y)) => {
                    let vk = match bop {
                        FloatBinOp::Add => Some(VecElemKind::F32Add),
                        FloatBinOp::Sub => Some(VecElemKind::F32Sub),
                        FloatBinOp::Mul => Some(VecElemKind::F32Mul),
                        FloatBinOp::Div => Some(VecElemKind::F32Div),
                        _ => None,
                    };
                    let comm = matches!(bop, FloatBinOp::Add | FloatBinOp::Mul);
                    vk.and_then(|kind| {
                        let lx = parse_load(x, lkind, esh, eb);
                        let ly = parse_load(y, lkind, esh, eb);
                        match (lx, ly) {
                            (Some((va, bca, fa)), Some((vb, bcb, fb)))
                                if check_loads(va, bca, Some((vb, bcb))) =>
                            {
                                Some(MatchPlan::Elem {
                                    kind,
                                    dst: dst_form,
                                    src_a: fa,
                                    src_b_addr: Some(fb),
                                    src_b_scalar: None,
                                    src_b_const_i32: None,
                                    src_b_const_i64: None,
                                })
                            }
                            (Some((va, bca, fa)), None)
                                if !is_bi_def(y) && check_loads(va, bca, None) =>
                            {
                                Some(MatchPlan::Elem {
                                    kind,
                                    dst: dst_form,
                                    src_a: fa,
                                    src_b_addr: None,
                                    src_b_scalar: Some(y),
                                    src_b_const_i32: None,
                                    src_b_const_i64: None,
                                })
                            }
                            (None, Some((va, bca, fa)))
                                if comm && !is_bi_def(x) && check_loads(va, bca, None) =>
                            {
                                Some(MatchPlan::Elem {
                                    kind,
                                    dst: dst_form,
                                    src_a: fa,
                                    src_b_addr: None,
                                    src_b_scalar: Some(x),
                                    src_b_const_i32: None,
                                    src_b_const_i64: None,
                                })
                            }
                            _ => None,
                        }
                    })
                }
                (StoreKind::F64, Op::F64Bin(bop, x, y)) => {
                    let vk = match bop {
                        FloatBinOp::Add => Some(VecElemKind::F64Add),
                        FloatBinOp::Sub => Some(VecElemKind::F64Sub),
                        FloatBinOp::Mul => Some(VecElemKind::F64Mul),
                        FloatBinOp::Div => Some(VecElemKind::F64Div),
                        _ => None,
                    };
                    let comm = matches!(bop, FloatBinOp::Add | FloatBinOp::Mul);
                    vk.and_then(|kind| {
                        let lx = parse_load(x, lkind, esh, eb);
                        let ly = parse_load(y, lkind, esh, eb);
                        match (lx, ly) {
                            (Some((va, bca, fa)), Some((vb, bcb, fb)))
                                if check_loads(va, bca, Some((vb, bcb))) =>
                            {
                                Some(MatchPlan::Elem {
                                    kind,
                                    dst: dst_form,
                                    src_a: fa,
                                    src_b_addr: Some(fb),
                                    src_b_scalar: None,
                                    src_b_const_i32: None,
                                    src_b_const_i64: None,
                                })
                            }
                            (Some((va, bca, fa)), None)
                                if !is_bi_def(y) && check_loads(va, bca, None) =>
                            {
                                Some(MatchPlan::Elem {
                                    kind,
                                    dst: dst_form,
                                    src_a: fa,
                                    src_b_addr: None,
                                    src_b_scalar: Some(y),
                                    src_b_const_i32: None,
                                    src_b_const_i64: None,
                                })
                            }
                            (None, Some((va, bca, fa)))
                                if comm && !is_bi_def(x) && check_loads(va, bca, None) =>
                            {
                                Some(MatchPlan::Elem {
                                    kind,
                                    dst: dst_form,
                                    src_a: fa,
                                    src_b_addr: None,
                                    src_b_scalar: Some(x),
                                    src_b_const_i32: None,
                                    src_b_const_i64: None,
                                })
                            }
                            _ => None,
                        }
                    })
                }
                _ => None,
            };
            let Some(p) = matched_elem else {
                continue;
            };
            (p, eb, esh)
        } else {
            // 0 stores: try matching associative integer reduction (`I32Sum`, `I32Xor`, `I64Sum`,
            // `I64Xor`, `I32Dot`, `U32ZextSum`, `U32XorZextSum`).
            let entry_slice = ir.pool_slice(entry_args);
            let resolve_inv_i32 = |v: Val| -> Option<Val> {
                if !is_bi_def(v) {
                    Some(v)
                } else if let Some(pi) = bb.params.iter().position(|&bp| bp == v)
                    && param_step(pi) == Some(0)
                {
                    Some(entry_slice[pi])
                } else {
                    None
                }
            };
            let check_loads = |va: Val,
                               bca: Option<(Val, u64)>,
                               vb: Option<(Val, Option<(Val, u64)>)>,
                               eb64: u64|
             -> bool {
                let vb_val = vb.map(|x| x.0);
                let bcb = vb.and_then(|x| x.1);
                load_vals.iter().all(|&lv| lv == va || vb_val == Some(lv))
                    && bounds_checks.iter().all(|&(bc_addr, bc_end)| {
                        [bca, bcb]
                            .into_iter()
                            .flatten()
                            .any(|(a, o)| bc_addr == a && bc_end <= o.saturating_add(eb64))
                    })
            };
            let mut acc_cand: Option<(usize, MatchPlan, i32, u8)> = None;
            let mut non_iv_count = 0usize;
            for (pi, (&p, &next)) in bb.params.iter().zip(then_slice.iter()).enumerate() {
                if param_step(pi).is_some() {
                    continue;
                }
                non_iv_count += 1;
                if non_iv_count > 1 {
                    break;
                }
                let Some(next_op) = find_inst(next) else {
                    break;
                };
                let m = match (ir.val_tys[p.0 as usize], next_op) {
                    (Ty::I32, Op::I32Bin(IntBinOp::Add, x, y)) if x == p || y == p => {
                        let rhs = if x == p { y } else { x };
                        if let Some((va, bca, fa)) = parse_load(rhs, LoadKind::I32, 2, 4)
                            && check_loads(va, bca, None, 4)
                        {
                            Some((
                                MatchPlan::Reduce {
                                    kind: VecReduceKind::I32Sum,
                                    acc_pos: pi,
                                    src_a: fa,
                                    src_b: None,
                                    src_b_scalar: None,
                                    src_b_const: None,
                                    acc_next: next,
                                },
                                4,
                                2,
                            ))
                        } else if let Some(Op::I32Bin(IntBinOp::Mul, ma, mb)) = find_inst(rhs)
                            && let Some((va, bca, fa)) = parse_load(ma, LoadKind::I32, 2, 4)
                            && let Some((vb, bcb, fb)) = parse_load(mb, LoadKind::I32, 2, 4)
                            && check_loads(va, bca, Some((vb, bcb)), 4)
                        {
                            Some((
                                MatchPlan::Reduce {
                                    kind: VecReduceKind::I32Dot,
                                    acc_pos: pi,
                                    src_a: fa,
                                    src_b: Some(fb),
                                    src_b_scalar: None,
                                    src_b_const: None,
                                    acc_next: next,
                                },
                                4,
                                2,
                            ))
                        } else {
                            None
                        }
                    }
                    (Ty::I32, Op::I32Bin(IntBinOp::Xor, x, y)) if x == p || y == p => {
                        let rhs = if x == p { y } else { x };
                        parse_load(rhs, LoadKind::I32, 2, 4)
                            .filter(|(va, bca, _)| check_loads(*va, *bca, None, 4))
                            .map(|(_, _, fa)| {
                                (
                                    MatchPlan::Reduce {
                                        kind: VecReduceKind::I32Xor,
                                        acc_pos: pi,
                                        src_a: fa,
                                        src_b: None,
                                        src_b_scalar: None,
                                        src_b_const: None,
                                        acc_next: next,
                                    },
                                    4,
                                    2,
                                )
                            })
                    }
                    (Ty::I64, Op::I64Bin(IntBinOp::Add, x, y)) if x == p || y == p => {
                        let rhs = if x == p { y } else { x };
                        if let Some((va, bca, fa)) = parse_load(rhs, LoadKind::I64, 3, 8)
                            && check_loads(va, bca, None, 8)
                        {
                            Some((
                                MatchPlan::Reduce {
                                    kind: VecReduceKind::I64Sum,
                                    acc_pos: pi,
                                    src_a: fa,
                                    src_b: None,
                                    src_b_scalar: None,
                                    src_b_const: None,
                                    acc_next: next,
                                },
                                8,
                                3,
                            ))
                        } else if let Some((va, bca, fa)) =
                            parse_load(rhs, LoadKind::I64Load32U, 2, 4)
                            && check_loads(va, bca, None, 4)
                        {
                            Some((
                                MatchPlan::Reduce {
                                    kind: VecReduceKind::U32ZextSum,
                                    acc_pos: pi,
                                    src_a: fa,
                                    src_b: None,
                                    src_b_scalar: None,
                                    src_b_const: None,
                                    acc_next: next,
                                },
                                4,
                                2,
                            ))
                        } else if let Some(Op::I64ExtendI32U(inner)) = find_inst(rhs) {
                            if let Some((va, bca, fa)) = parse_load(inner, LoadKind::I32, 2, 4)
                                && check_loads(va, bca, None, 4)
                            {
                                Some((
                                    MatchPlan::Reduce {
                                        kind: VecReduceKind::U32ZextSum,
                                        acc_pos: pi,
                                        src_a: fa,
                                        src_b: None,
                                        src_b_scalar: None,
                                        src_b_const: None,
                                        acc_next: next,
                                    },
                                    4,
                                    2,
                                ))
                            } else if let Some(Op::I32Bin(IntBinOp::Xor, lx, ly)) = find_inst(inner)
                            {
                                if let Some((va, bca, fa)) = parse_load(lx, LoadKind::I32, 2, 4)
                                    && let Some(sv) = resolve_inv_i32(ly)
                                    && check_loads(va, bca, None, 4)
                                {
                                    Some((
                                        MatchPlan::Reduce {
                                            kind: VecReduceKind::U32XorZextSum,
                                            acc_pos: pi,
                                            src_a: fa,
                                            src_b: None,
                                            src_b_scalar: Some(sv),
                                            src_b_const: None,
                                            acc_next: next,
                                        },
                                        4,
                                        2,
                                    ))
                                } else if let Some((va, bca, fa)) =
                                    parse_load(ly, LoadKind::I32, 2, 4)
                                    && let Some(sv) = resolve_inv_i32(lx)
                                    && check_loads(va, bca, None, 4)
                                {
                                    Some((
                                        MatchPlan::Reduce {
                                            kind: VecReduceKind::U32XorZextSum,
                                            acc_pos: pi,
                                            src_a: fa,
                                            src_b: None,
                                            src_b_scalar: Some(sv),
                                            src_b_const: None,
                                            acc_next: next,
                                        },
                                        4,
                                        2,
                                    ))
                                } else {
                                    None
                                }
                            } else if let Some(Op::I32BinImm(IntBinOp::Xor, lx, imm)) =
                                find_inst(inner)
                                && let Some((va, bca, fa)) = parse_load(lx, LoadKind::I32, 2, 4)
                                && check_loads(va, bca, None, 4)
                            {
                                Some((
                                    MatchPlan::Reduce {
                                        kind: VecReduceKind::U32XorZextSum,
                                        acc_pos: pi,
                                        src_a: fa,
                                        src_b: None,
                                        src_b_scalar: None,
                                        src_b_const: Some(imm),
                                        acc_next: next,
                                    },
                                    4,
                                    2,
                                ))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                    (Ty::I64, Op::I64Bin(IntBinOp::Xor, x, y)) if x == p || y == p => {
                        let rhs = if x == p { y } else { x };
                        parse_load(rhs, LoadKind::I64, 3, 8)
                            .filter(|(va, bca, _)| check_loads(*va, *bca, None, 8))
                            .map(|(_, _, fa)| {
                                (
                                    MatchPlan::Reduce {
                                        kind: VecReduceKind::I64Xor,
                                        acc_pos: pi,
                                        src_a: fa,
                                        src_b: None,
                                        src_b_scalar: None,
                                        src_b_const: None,
                                        acc_next: next,
                                    },
                                    8,
                                    3,
                                )
                            })
                    }
                    _ => None,
                };
                if let Some((mp, eb, esh)) = m {
                    acc_cand = Some((pi, mp, eb, esh));
                }
            }
            if non_iv_count != 1 {
                continue;
            }
            let Some((acc_pi, mp, eb, esh)) = acc_cand else {
                continue;
            };
            let mut all_ok = true;
            for pi in 0..bb.params.len() {
                if pi == acc_pi {
                    continue;
                }
                if !matches!(param_step(pi), Some(s) if s == 0 || s == 1 || s == eb) {
                    all_ok = false;
                    break;
                }
            }
            if !all_ok {
                continue;
            }
            (mp, eb, esh)
        };

        // Match counted loop termination condition (`next_iv <u/<s/!= limit`).
        let mut cmp_iv: Option<(usize, bool, bool, LimSpec)> = None;
        for (pi, &next_v) in then_slice.iter().enumerate().take(bb.params.len()) {
            let Some(st) = param_step(pi) else {
                continue;
            };
            if st != 1 && st != elem_bytes {
                continue;
            }
            let is_step_elem = st == elem_bytes;
            let m = match kind {
                CmpBranchKind::I32(CmpOp::LtU | CmpOp::Ne) if a == next_v && !is_bi_def(b) => {
                    Some((false, LimSpec::Val(b)))
                }
                CmpBranchKind::I32(CmpOp::GtU | CmpOp::Ne) if b == next_v && !is_bi_def(a) => {
                    Some((false, LimSpec::Val(a)))
                }
                CmpBranchKind::I32Imm(CmpOp::LtU | CmpOp::Ne, imm) if a == next_v => {
                    Some((false, LimSpec::Const(imm)))
                }
                CmpBranchKind::I32(CmpOp::LtS) if a == next_v && !is_bi_def(b) => {
                    Some((true, LimSpec::Val(b)))
                }
                CmpBranchKind::I32(CmpOp::GtS) if b == next_v && !is_bi_def(a) => {
                    Some((true, LimSpec::Val(a)))
                }
                CmpBranchKind::I32Imm(CmpOp::LtS, imm) if a == next_v && imm > 0 => {
                    Some((true, LimSpec::Const(imm)))
                }
                _ => None,
            };
            if let Some((is_signed_lt, lim_spec)) = m {
                cmp_iv = Some((pi, is_step_elem, is_signed_lt, lim_spec));
                break;
            }
        }
        let Some((cmp_pi, cmp_is_step_elem, is_signed_lt, lim_spec)) = cmp_iv else {
            continue;
        };

        // Verify all `else_args` can be synthesized after the vectorized loop.
        let orig_else_args: Vec<Val> = ir.pool_slice(else_args).to_vec();
        let entry_vals: Vec<Val> = ir.pool_slice(entry_args).to_vec();
        let mut exit_plans: Vec<ExitArgPlan> = Vec::with_capacity(orig_else_args.len());
        let mut exit_ok = true;
        let reduce_acc_next = match plan {
            MatchPlan::Reduce { acc_next, .. } => Some(acc_next),
            MatchPlan::Elem { .. } => None,
        };
        for &ev in &orig_else_args {
            if !is_bi_def(ev) {
                exit_plans.push(ExitArgPlan::External(ev));
            } else if reduce_acc_next == Some(ev) {
                exit_plans.push(ExitArgPlan::FinalReduce);
            } else if let Some(pi) = bb.params.iter().position(|&p| p == ev)
                && param_step(pi) == Some(0)
            {
                exit_plans.push(ExitArgPlan::EntryParam(pi));
            } else if let Some(pi) = then_slice.iter().position(|&ta| ta == ev) {
                match param_step(pi) {
                    Some(0) => exit_plans.push(ExitArgPlan::EntryParam(pi)),
                    Some(1) => exit_plans.push(ExitArgPlan::FinalStep1(pi)),
                    Some(s) if s == elem_bytes => exit_plans.push(ExitArgPlan::FinalStepElem(pi)),
                    _ => {
                        exit_ok = false;
                        break;
                    }
                }
            } else {
                exit_ok = false;
                break;
            }
        }
        if !exit_ok {
            continue;
        }

        // Build `guard_bb` -> (`fast_bb` -> `else_bb`) | `bi` (exact scalar fallback).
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

        let cmp_init = entry_vals[cmp_pi];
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
        let count_v = if cmp_is_step_elem {
            let rem = emit_pre(
                ir,
                Ty::I32,
                Op::I32BinImm(IntBinOp::And, diff, elem_bytes - 1),
            );
            let aligned = emit_pre(ir, Ty::I32, Op::I32Eqz(rem));
            guard_ok = emit_pre(ir, Ty::I32, Op::I32Bin(IntBinOp::And, guard_ok, aligned));
            emit_pre(
                ir,
                Ty::I32,
                Op::I32BinImm(IntBinOp::ShrU, diff, i32::from(elem_shift)),
            )
        } else {
            diff
        };
        let max_cnt = if elem_bytes == 4 {
            0x3fff_ffffi32
        } else {
            0x1fff_ffffi32
        };
        let cnt_ge4 = emit_pre(ir, Ty::I32, Op::I32CmpImm(CmpOp::GeU, count_v, 4));
        let cnt_le_max = emit_pre(ir, Ty::I32, Op::I32CmpImm(CmpOp::LeU, count_v, max_cnt));
        guard_ok = emit_pre(ir, Ty::I32, Op::I32Bin(IntBinOp::And, guard_ok, cnt_ge4));
        guard_ok = emit_pre(ir, Ty::I32, Op::I32Bin(IntBinOp::And, guard_ok, cnt_le_max));

        let count64 = emit_pre(ir, Ty::I64, Op::I64ExtendI32U(count_v));
        let byte_len64 = emit_pre(
            ir,
            Ty::I64,
            Op::I64BinImm(IntBinOp::Shl, count64, i32::from(elem_shift)),
        );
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
                    let scaled_end64 = ep(
                        ir,
                        Ty::I64,
                        Op::I64BinImm(IntBinOp::Shl, iv_end64, i32::from(elem_shift)),
                    );
                    let scaled_start64 = ep(
                        ir,
                        Ty::I64,
                        Op::I64BinImm(IntBinOp::Shl, iv0_64, i32::from(elem_shift)),
                    );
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
                AddrForm::StepPtr { ptr_pos, off } => {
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

        let mem_pages = emit_pre(ir, Ty::I32, Op::MemSize);
        let mem_pages64 = emit_pre(ir, Ty::I64, Op::I64ExtendI32U(mem_pages));
        let mem_bytes64 = emit_pre(ir, Ty::I64, Op::I64BinImm(IntBinOp::Shl, mem_pages64, 16));

        let check_no_partial_overlap =
            |ir: &mut IrFunc, ds: Val, de: Val, ss: Val, se: Val, guard_ok: &mut Val| {
                let ep = |ir: &mut IrFunc, ty: Ty, op: Op| -> Val {
                    let v = ir.push_val(ty);
                    ir.blocks[guard_idx].insts.push(Inst { res: Some(v), op });
                    v
                };
                let same = ep(ir, Ty::I32, Op::I64Cmp(CmpOp::Eq, ds, ss));
                let d_before = ep(ir, Ty::I32, Op::I64Cmp(CmpOp::LeU, de, ss));
                let s_before = ep(ir, Ty::I32, Op::I64Cmp(CmpOp::LeU, se, ds));
                let o1 = ep(ir, Ty::I32, Op::I32Bin(IntBinOp::Or, same, d_before));
                let ok = ep(ir, Ty::I32, Op::I32Bin(IntBinOp::Or, o1, s_before));
                *guard_ok = ep(ir, Ty::I32, Op::I32Bin(IntBinOp::And, *guard_ok, ok));
            };

        let fast_bb_id = BlockId(ir.blocks.len() as u32);
        let mut fast_insts: Vec<Inst> = Vec::new();
        let emit_fast = |ir: &mut IrFunc, insts: &mut Vec<Inst>, ty: Ty, op: Op| -> Val {
            let v = ir.push_val(ty);
            insts.push(Inst { res: Some(v), op });
            v
        };

        let final_reduce_val: Option<Val> = match plan {
            MatchPlan::Elem {
                kind,
                dst,
                src_a,
                src_b_addr,
                src_b_scalar,
                src_b_const_i32,
                src_b_const_i64,
            } => {
                let (ds, de) = build_range64(ir, dst, &mut guard_ok);
                let (as_, ae) = build_range64(ir, src_a, &mut guard_ok);
                let d_ib = emit_pre(ir, Ty::I32, Op::I64Cmp(CmpOp::LeU, de, mem_bytes64));
                let a_ib = emit_pre(ir, Ty::I32, Op::I64Cmp(CmpOp::LeU, ae, mem_bytes64));
                guard_ok = emit_pre(ir, Ty::I32, Op::I32Bin(IntBinOp::And, guard_ok, d_ib));
                guard_ok = emit_pre(ir, Ty::I32, Op::I32Bin(IntBinOp::And, guard_ok, a_ib));
                check_no_partial_overlap(ir, ds, de, as_, ae, &mut guard_ok);

                let (src_b_val, rhs_is_scalar) = if let Some(bf) = src_b_addr {
                    let (bs, be) = build_range64(ir, bf, &mut guard_ok);
                    let b_ib = emit_pre(ir, Ty::I32, Op::I64Cmp(CmpOp::LeU, be, mem_bytes64));
                    guard_ok = emit_pre(ir, Ty::I32, Op::I32Bin(IntBinOp::And, guard_ok, b_ib));
                    check_no_partial_overlap(ir, ds, de, bs, be, &mut guard_ok);
                    let bu = emit_fast(ir, &mut fast_insts, Ty::I32, Op::I32WrapI64(bs));
                    (bu, false)
                } else if let Some(sv) = src_b_scalar {
                    (sv, true)
                } else if let Some(ci) = src_b_const_i32 {
                    let cv = emit_fast(ir, &mut fast_insts, Ty::I32, Op::ConstI32(ci));
                    (cv, true)
                } else {
                    let cv = emit_fast(
                        ir,
                        &mut fast_insts,
                        Ty::I64,
                        Op::ConstI64(src_b_const_i64.unwrap()),
                    );
                    (cv, true)
                };
                let dst_u32 = emit_fast(ir, &mut fast_insts, Ty::I32, Op::I32WrapI64(ds));
                let src_a_u32 = emit_fast(ir, &mut fast_insts, Ty::I32, Op::I32WrapI64(as_));
                fast_insts.push(Inst {
                    res: None,
                    op: Op::VecElemLoop {
                        kind,
                        dst: dst_u32,
                        src_a: src_a_u32,
                        src_b: src_b_val,
                        count: count_v,
                        rhs_is_scalar,
                    },
                });
                None
            }
            MatchPlan::Reduce {
                kind,
                acc_pos,
                src_a,
                src_b,
                src_b_scalar,
                src_b_const,
                ..
            } => {
                let (as_, ae) = build_range64(ir, src_a, &mut guard_ok);
                let a_ib = emit_pre(ir, Ty::I32, Op::I64Cmp(CmpOp::LeU, ae, mem_bytes64));
                guard_ok = emit_pre(ir, Ty::I32, Op::I32Bin(IntBinOp::And, guard_ok, a_ib));
                let src_a_u32 = emit_fast(ir, &mut fast_insts, Ty::I32, Op::I32WrapI64(as_));
                let src_b_u32 = if let Some(bf) = src_b {
                    let (bs, be) = build_range64(ir, bf, &mut guard_ok);
                    let b_ib = emit_pre(ir, Ty::I32, Op::I64Cmp(CmpOp::LeU, be, mem_bytes64));
                    guard_ok = emit_pre(ir, Ty::I32, Op::I32Bin(IntBinOp::And, guard_ok, b_ib));
                    emit_fast(ir, &mut fast_insts, Ty::I32, Op::I32WrapI64(bs))
                } else if let Some(sv) = src_b_scalar {
                    sv
                } else if let Some(ci) = src_b_const {
                    emit_fast(ir, &mut fast_insts, Ty::I32, Op::ConstI32(ci))
                } else {
                    src_a_u32
                };
                let vred = emit_fast(
                    ir,
                    &mut fast_insts,
                    kind.result_ty(),
                    Op::VecReduceLoop {
                        kind,
                        src_a: src_a_u32,
                        src_b: src_b_u32,
                        count: count_v,
                    },
                );
                let init_acc = entry_vals[acc_pos];
                let comb_op = match kind {
                    VecReduceKind::I32Sum | VecReduceKind::I32Dot => {
                        Op::I32Bin(IntBinOp::Add, init_acc, vred)
                    }
                    VecReduceKind::I32Xor => Op::I32Bin(IntBinOp::Xor, init_acc, vred),
                    VecReduceKind::I64Sum
                    | VecReduceKind::U32ZextSum
                    | VecReduceKind::U32XorZextSum => Op::I64Bin(IntBinOp::Add, init_acc, vred),
                    VecReduceKind::I64Xor => Op::I64Bin(IntBinOp::Xor, init_acc, vred),
                };
                let acc_done = emit_fast(ir, &mut fast_insts, kind.result_ty(), comb_op);
                Some(acc_done)
            }
        };

        let mut fast_exit_vals: Vec<Val> = Vec::with_capacity(exit_plans.len());
        let mut byte_len32: Option<Val> = None;
        for ep in exit_plans {
            match ep {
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
                ExitArgPlan::FinalStepElem(pi) => {
                    let bl = *byte_len32.get_or_insert_with(|| {
                        emit_fast(
                            ir,
                            &mut fast_insts,
                            Ty::I32,
                            Op::I32BinImm(IntBinOp::Shl, count_v, i32::from(elem_shift)),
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
                ExitArgPlan::FinalReduce => fast_exit_vals.push(final_reduce_val.unwrap()),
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
        ir.blocks[bi].preds = 2;
        changed = true;
    }

    changed
}

/// Vectorizes single-block rotated 3-tap `u8` blur/box-filter stencil loops
/// `for iv in start..limit { dst[iv + dst_off] = (src[iv + s0] + src[iv + s0 + 1] + src[iv + s0 + 2]) / d }`
/// (where all 3 loads and the store are already proven `checked: true`, `d in 3..=255` with a single-step
/// 16-bit magic multiplier or power-of-two shift, and `dst` is proven disjoint from `src` across `rem`)
/// into a preheader-guarded `Op::MemByteBlur3Div` (16B/iter AVX2 or 8B/iter SSE4.1) + scalar tail.
pub(super) fn vectorize_byte_blur3_loops(ir: &mut IrFunc, module: &X64Module) -> bool {
    if module.memory64 {
        return false;
    }
    let orig_blocks = ir.blocks.len();
    let mut changed = false;

    for bi in 1..orig_blocks {
        if ir.blocks.len() + 4 > MAX_BLOCKS_PER_FN
            || ir.val_tys.len() + 32 > MAX_IR_VALS_PER_FN
            || ir.val_pool.len() + 128 > MAX_VAL_POOL_PER_FN
        {
            break;
        }
        let bb = &ir.blocks[bi];
        if !bb.is_loop_header || bb.params.is_empty() || bb.insts.len() != 8 {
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

        // Match exact 8-inst stencil body:
        // 3 checked `I32Load8U`, 2 `I32Bin(Add)`, 1 `DivU/DivS/ShrU/ShrS` imm,
        // 1 checked `Store(I8)`, 1 `I32BinImm(Add, iv, 1)`.
        let mut loads: [(Val, Val, u64); 3] = [(Val(0), Val(0), 0); 3];
        let mut n_loads = 0usize;
        let mut adds: [(Val, Val, Val); 2] = [(Val(0), Val(0), Val(0)); 2];
        let mut n_adds = 0usize;
        let mut div_info: Option<(Val, Val, u32)> = None; // (q_val, dividend, divisor)
        let mut store_info: Option<(Val, Val, u64)> = None; // (addr, val, dst_off)
        let mut inc_info: Option<(Val, Val)> = None; // (next_i, iv)
        let mut valid_body = true;

        for inst in &bb.insts {
            match inst.op {
                Op::Load {
                    kind: LoadKind::I32Load8U,
                    addr,
                    offset,
                    checked: true,
                } if n_loads < 3 => {
                    let Some(res) = inst.res else {
                        valid_body = false;
                        break;
                    };
                    loads[n_loads] = (res, addr, offset);
                    n_loads += 1;
                }
                Op::I32Bin(IntBinOp::Add, x, y) if n_adds < 2 => {
                    let Some(res) = inst.res else {
                        valid_body = false;
                        break;
                    };
                    adds[n_adds] = (res, x, y);
                    n_adds += 1;
                }
                Op::I32BinImm(IntBinOp::DivU | IntBinOp::DivS, x, imm) if div_info.is_none() => {
                    let Some(res) = inst.res else {
                        valid_body = false;
                        break;
                    };
                    let du = imm as u32;
                    if !(3..=255).contains(&du)
                        || (!du.is_power_of_two()
                            && crate::x64::lower::magic_u(16, u64::from(du)).2)
                    {
                        valid_body = false;
                        break;
                    }
                    div_info = Some((res, x, du));
                }
                Op::I32BinImm(IntBinOp::ShrU | IntBinOp::ShrS, x, imm) if div_info.is_none() => {
                    let Some(res) = inst.res else {
                        valid_body = false;
                        break;
                    };
                    let sh = (imm as u32) & 31;
                    if !(2..=7).contains(&sh) {
                        valid_body = false;
                        break;
                    }
                    div_info = Some((res, x, 1u32 << sh));
                }
                Op::Store {
                    kind: StoreKind::I8,
                    addr,
                    val,
                    offset,
                    checked: true,
                } if store_info.is_none() && inst.res.is_none() => {
                    store_info = Some((addr, val, offset));
                }
                Op::I32BinImm(IntBinOp::Add, base, 1) if inc_info.is_none() => {
                    let Some(res) = inst.res else {
                        valid_body = false;
                        break;
                    };
                    inc_info = Some((res, base));
                }
                _ => {
                    valid_body = false;
                    break;
                }
            }
        }
        if !valid_body || n_loads != 3 || n_adds != 2 {
            continue;
        }
        let (
            Some((q_val, div_in, divisor)),
            Some((st_addr, st_val, dst_off)),
            Some((next_i, iv_param)),
        ) = (div_info, store_info, inc_info)
        else {
            continue;
        };
        if st_addr != iv_param || st_val != q_val {
            continue;
        }
        if loads.iter().any(|&(_, la, _)| la != iv_param) {
            continue;
        }
        // Sort the 3 loads by offset and verify contiguous `s0, s0 + 1, s0 + 2`.
        loads.sort_unstable_by_key(|&(_, _, off)| off);
        let s0 = loads[0].2;
        if loads[1].2 != s0.saturating_add(1)
            || loads[2].2 != s0.saturating_add(2)
            || s0.checked_add(18).is_none()
            || dst_off.checked_add(16).is_none()
            || i32::try_from(dst_off as i128 - s0 as i128).is_err()
        {
            continue;
        }
        // Prove exact disjointness horizon `max_disjoint`:
        // - `dst_off >= s0 + 2`: writes `[dst_off .. dst_off + rem)` disjoint from reads `[s0 .. s0 + rem + 2)`
        //   iff `s0 + rem + 1 < dst_off` <=> `rem <= dst_off - s0 - 2`.
        // - `dst_off < s0`: writes disjoint from reads iff `dst_off + rem - 1 < s0` <=> `rem <= s0 - dst_off`.
        let max_disjoint: u64 = if dst_off >= s0 + 2 {
            dst_off - s0 - 2
        } else if s0 > dst_off {
            s0 - dst_off
        } else {
            continue;
        };
        if max_disjoint < 16 {
            continue;
        }

        // Verify the two adds sum the exact 3 load results `{l0, l1, l2}` into `div_in`.
        let lvals = [loads[0].0, loads[1].0, loads[2].0];
        let (a0_res, a0_x, a0_y) = adds[0];
        let (a1_res, a1_x, a1_y) = adds[1];
        let (first_res, first_x, first_y, second_x, second_y) = if a1_res == div_in {
            (a0_res, a0_x, a0_y, a1_x, a1_y)
        } else if a0_res == div_in {
            (a1_res, a1_x, a1_y, a0_x, a0_y)
        } else {
            continue;
        };
        let third_load = if second_x == first_res {
            second_y
        } else if second_y == first_res {
            second_x
        } else {
            continue;
        };
        let mut summed = [first_x, first_y, third_load];
        summed.sort_unstable_by_key(|v| v.0);
        let mut expected = lvals;
        expected.sort_unstable_by_key(|v| v.0);
        if summed != expected {
            continue;
        }

        let Some(iv_idx) = bb.params.iter().position(|&p| p == iv_param) else {
            continue;
        };
        if ir.val_tys[iv_param.0 as usize] != Ty::I32 {
            continue;
        }

        // Verify backedge updates `iv -> next_i` and leaves all other block params invariant.
        let then_slice = ir.pool_slice(then_args);
        if then_slice[iv_idx] != next_i {
            continue;
        }
        let mut backedge_ok = true;
        for (j, (&p, &ta)) in bb.params.iter().zip(then_slice).enumerate() {
            if j != iv_idx && ta != p {
                backedge_ok = false;
                break;
            }
        }
        if !backedge_ok {
            continue;
        }

        let mut bi_defs: Vec<Val> = Vec::with_capacity(bb.params.len() + 7);
        bi_defs.extend_from_slice(&bb.params);
        for inst in &bb.insts {
            if let Some(r) = inst.res {
                bi_defs.push(r);
            }
        }
        let is_bi_def = |v: Val| bi_defs.contains(&v);

        let limit_spec: Result<Val, i32> = match kind {
            CmpBranchKind::I32(CmpOp::LtU) if a == next_i && !is_bi_def(b) => Ok(b),
            CmpBranchKind::I32(CmpOp::GtU) if b == next_i && !is_bi_def(a) => Ok(a),
            CmpBranchKind::I32Imm(CmpOp::LtU, imm) if a == next_i && imm > 0 => Err(imm),
            _ => continue,
        };

        // Ensure no outside block directly uses any value defined in `bi` and no `BrTable` targets `bi`.
        let mut outside_preds = 0usize;
        let mut safe_cfg = true;
        for (ob, obb) in ir.blocks.iter().enumerate() {
            if ob == bi {
                continue;
            }
            for inst in &obb.insts {
                inst.op.for_each_use(&ir.val_pool, |v| {
                    if is_bi_def(v) {
                        safe_cfg = false;
                    }
                });
            }
            obb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                if is_bi_def(v) {
                    safe_cfg = false;
                }
            });
            match obb.term {
                Term::Jump { target, args } if target == bi_id => {
                    if args.len as usize != ir.blocks[bi].params.len() {
                        safe_cfg = false;
                    }
                    outside_preds += 1;
                }
                Term::BranchIf {
                    then_bb: tb,
                    then_args: ta,
                    else_bb: eb,
                    else_args: ea,
                    ..
                }
                | Term::CmpBranch {
                    then_bb: tb,
                    then_args: ta,
                    else_bb: eb,
                    else_args: ea,
                    ..
                } => {
                    if tb == bi_id {
                        if ta.len as usize != ir.blocks[bi].params.len() {
                            safe_cfg = false;
                        }
                        outside_preds += 1;
                    }
                    if eb == bi_id {
                        if ea.len as usize != ir.blocks[bi].params.len() {
                            safe_cfg = false;
                        }
                        outside_preds += 1;
                    }
                }
                Term::BrTable { table_idx, .. }
                    if ir.br_tables[table_idx as usize]
                        .unique_edges
                        .iter()
                        .any(|&(t, _)| t == bi_id) =>
                {
                    safe_cfg = false;
                }
                _ => {}
            }
            if !safe_cfg {
                break;
            }
        }
        if !safe_cfg || outside_preds == 0 {
            continue;
        }

        let orig_else_args: Vec<Val> = ir.pool_slice(else_args).to_vec();
        let orig_params: Vec<Val> = ir.blocks[bi].params.clone();
        let else_ok = orig_else_args.iter().all(|&ev| {
            !is_bi_def(ev)
                || ev == next_i
                || orig_params
                    .iter()
                    .enumerate()
                    .any(|(j, &p)| j != iv_idx && p == ev)
        });
        if !else_ok {
            continue;
        }

        let need_disjoint_guard = max_disjoint < u32::MAX as u64;
        let pre_vec_id = BlockId(ir.blocks.len() as u32);
        let pre_vec2_id = BlockId(pre_vec_id.0 + 1);
        let pre_vec3_id = if need_disjoint_guard {
            BlockId(pre_vec_id.0 + 2)
        } else {
            pre_vec2_id
        };
        let vec_run_id = BlockId(pre_vec3_id.0 + 1);

        let mut pv: Vec<Val> = Vec::with_capacity(orig_params.len());
        for &op in &orig_params {
            pv.push(ir.push_val(ir.val_tys[op.0 as usize]));
        }
        let mut pre_vec_insts = Vec::new();
        let limit_v = match limit_spec {
            Ok(v) => v,
            Err(imm) => {
                let lv = ir.push_val(Ty::I32);
                pre_vec_insts.push(Inst {
                    res: Some(lv),
                    op: Op::ConstI32(imm),
                });
                lv
            }
        };
        let Ok(pv_range) = ir.push_pool(&pv) else {
            continue;
        };
        let Ok(pv_range2) = ir.push_pool(&pv) else {
            continue;
        };
        let pv_range3 = if need_disjoint_guard {
            let Ok(r) = ir.push_pool(&pv) else {
                continue;
            };
            r
        } else {
            ValRange::EMPTY
        };

        let rem_v = ir.push_val(Ty::I32);
        let vec_cnt_v = ir.push_val(Ty::I32);
        let vi_next = ir.push_val(Ty::I32);
        let mut tail_args_vec = pv.clone();
        tail_args_vec[iv_idx] = vi_next;
        let Ok(tail_args_range) = ir.push_pool(&tail_args_vec) else {
            continue;
        };
        let mut done_exit_vec = Vec::with_capacity(orig_else_args.len());
        for &ev in &orig_else_args {
            if ev == next_i {
                done_exit_vec.push(vi_next);
            } else if let Some(j) = orig_params.iter().position(|&p| p == ev) {
                done_exit_vec.push(pv[j]);
            } else {
                done_exit_vec.push(ev);
            }
        }
        let Ok(done_exit_range) = ir.push_pool(&done_exit_vec) else {
            continue;
        };

        // Retarget outside edges currently entering `bi` -> `pre_vec_id`.
        for (ob, obb) in ir.blocks.iter_mut().enumerate() {
            if ob == bi {
                continue;
            }
            match &mut obb.term {
                Term::Jump { target, .. } => {
                    if *target == bi_id {
                        *target = pre_vec_id;
                    }
                }
                Term::BranchIf {
                    then_bb: tb,
                    else_bb: eb,
                    ..
                }
                | Term::CmpBranch {
                    then_bb: tb,
                    else_bb: eb,
                    ..
                } => {
                    if *tb == bi_id {
                        *tb = pre_vec_id;
                    }
                    if *eb == bi_id {
                        *eb = pre_vec_id;
                    }
                }
                _ => {}
            }
        }

        ir.blocks.push(Block {
            params: pv.clone(),
            insts: pre_vec_insts,
            term: Term::CmpBranch {
                kind: CmpBranchKind::I32(CmpOp::LtU),
                a: pv[iv_idx],
                b: limit_v,
                then_bb: pre_vec2_id,
                then_args: ValRange::EMPTY,
                else_bb: bi_id,
                else_args: pv_range,
            },
            is_loop_header: false,
            preds: outside_preds as u32,
        });
        if need_disjoint_guard {
            ir.blocks.push(Block {
                params: Vec::new(),
                insts: vec![Inst {
                    res: Some(rem_v),
                    op: Op::I32Bin(IntBinOp::Sub, limit_v, pv[iv_idx]),
                }],
                term: Term::CmpBranch {
                    kind: CmpBranchKind::I32Imm(CmpOp::LeU, max_disjoint as u32 as i32),
                    a: rem_v,
                    b: rem_v,
                    then_bb: pre_vec3_id,
                    then_args: ValRange::EMPTY,
                    else_bb: bi_id,
                    else_args: pv_range2,
                },
                is_loop_header: false,
                preds: 1,
            });
            ir.blocks.push(Block {
                params: Vec::new(),
                insts: vec![Inst {
                    res: Some(vec_cnt_v),
                    op: Op::I32BinImm(IntBinOp::And, rem_v, -16),
                }],
                term: Term::CmpBranch {
                    kind: CmpBranchKind::I32Imm(CmpOp::Ne, 0),
                    a: vec_cnt_v,
                    b: vec_cnt_v,
                    then_bb: vec_run_id,
                    then_args: ValRange::EMPTY,
                    else_bb: bi_id,
                    else_args: pv_range3,
                },
                is_loop_header: false,
                preds: 1,
            });
        } else {
            ir.blocks.push(Block {
                params: Vec::new(),
                insts: vec![
                    Inst {
                        res: Some(rem_v),
                        op: Op::I32Bin(IntBinOp::Sub, limit_v, pv[iv_idx]),
                    },
                    Inst {
                        res: Some(vec_cnt_v),
                        op: Op::I32BinImm(IntBinOp::And, rem_v, -16),
                    },
                ],
                term: Term::CmpBranch {
                    kind: CmpBranchKind::I32Imm(CmpOp::Ne, 0),
                    a: vec_cnt_v,
                    b: vec_cnt_v,
                    then_bb: vec_run_id,
                    then_args: ValRange::EMPTY,
                    else_bb: bi_id,
                    else_args: pv_range2,
                },
                is_loop_header: false,
                preds: 1,
            });
        }
        ir.blocks.push(Block {
            params: Vec::new(),
            insts: vec![
                Inst {
                    res: None,
                    op: Op::MemByteBlur3Div {
                        base: pv[iv_idx],
                        count: vec_cnt_v,
                        src_off: s0,
                        dst_off,
                        divisor: divisor as u16,
                    },
                },
                Inst {
                    res: Some(vi_next),
                    op: Op::I32Bin(IntBinOp::Add, pv[iv_idx], vec_cnt_v),
                },
            ],
            term: Term::CmpBranch {
                kind: CmpBranchKind::I32(CmpOp::LtU),
                a: vi_next,
                b: limit_v,
                then_bb: bi_id,
                then_args: tail_args_range,
                else_bb,
                else_args: done_exit_range,
            },
            is_loop_header: false,
            preds: 1,
        });
        changed = true;
    }

    changed
}

/// Outer-loop SIMD vectorization for pure nested `f32` loops with early-exit FP breaks and
/// associative wrapping `i32` sum reductions (`Op::SimdOuterLoop`).
///
/// Recognizes a counted outer loop (`px` stepping by `+1` over `[start_px, end_px)` with a
/// wrapping `i32` sum accumulator `total += res_it`) containing a pure, memory-free, trap-free
/// counted `f32` inner loop with `1..=4` sequential early-exit FP checks breaking with
/// `it + off_j` (e.g. Mandelbrot/Julia escape-time loops, Newton/root-finding iteration counts).
///
/// Compiles the loop body into an ISA-independent virtual-register micro-program
/// (`OuterSimdLoopDesc`, `<= 12` vregs) lowered to 16-wide AVX-512 (`zmm` + `k1`), 8-wide AVX2
/// (`ymm`), 4-wide SSE2 (`xmm`), and 4-wide AArch64 NEON with exact IEEE-754 arithmetic (NO FMA)
/// and exact Wasm NaN comparison semantics. Dynamic bounds are runtime-guarded (`start_px <u end_px`
/// and `end_px <=u i32::MAX` when unsigned `px -> f32` conversion is used) with unmodified scalar
/// fallback on edge cases.
pub(super) fn vectorize_pure_outer_loops(ir: &mut IrFunc, dom: &CfgDom) -> Res<bool> {
    use crate::x64::ir::{MAX_OUTER_SIMD_VREGS, OuterSimdLoopDesc, OuterSimdStep};

    if ir.blocks.len() < 3
        || dom.rpo.is_empty()
        || !ir
            .blocks
            .iter()
            .skip(1)
            .any(|b| b.is_loop_header && b.params.len() == 2)
    {
        return Ok(false);
    }

    let n_vals = ir.val_tys.len();
    let mut def_block: Vec<u32> = vec![u32::MAX; n_vals];
    let mut def_op: Vec<Option<Op>> = vec![None; n_vals];
    for &p in &ir.params {
        def_block[p.0 as usize] = 0;
    }
    for (bi, bb) in ir.blocks.iter().enumerate() {
        for &p in &bb.params {
            def_block[p.0 as usize] = bi as u32;
        }
        for inst in &bb.insts {
            if let Some(r) = inst.res {
                def_block[r.0 as usize] = bi as u32;
                def_op[r.0 as usize] = Some(inst.op);
            }
            match inst.op {
                Op::Call { rets, .. } | Op::CallIndirect { rets, .. } => {
                    for &rv in ir.pool_slice(rets) {
                        def_block[rv.0 as usize] = bi as u32;
                    }
                }
                _ => {}
            }
        }
    }

    let resolve_copy = |mut v: Val, def_op: &[Option<Op>]| -> Val {
        for _ in 0..8 {
            if let Some(Op::Copy(src)) = def_op.get(v.0 as usize).copied().flatten() {
                v = src;
            } else {
                break;
            }
        }
        v
    };
    let const_i32 = |v: Val, def_op: &[Option<Op>]| -> Option<i32> {
        let rv = resolve_copy(v, def_op);
        match def_op.get(rv.0 as usize).copied().flatten() {
            Some(Op::ConstI32(c)) => Some(c),
            _ => None,
        }
    };
    let const_f32 = |v: Val, def_op: &[Option<Op>]| -> Option<u32> {
        let rv = resolve_copy(v, def_op);
        match def_op.get(rv.0 as usize).copied().flatten() {
            Some(Op::ConstF32(b)) => Some(b),
            _ => None,
        }
    };

    #[derive(Clone, Copy)]
    enum EndPx {
        Const(i32),
        Val(Val),
    }

    let mut changed = false;
    let mut touched: HashSet<u32> = fx_set();
    let orig_n_blocks = ir.blocks.len() as u32;

    for outer_hdr in 1..orig_n_blocks {
        if touched.contains(&outer_hdr)
            || !ir.blocks[outer_hdr as usize].is_loop_header
            || ir.blocks[outer_hdr as usize].params.len() != 2
        {
            continue;
        }
        let p0 = ir.blocks[outer_hdr as usize].params[0];
        let p1 = ir.blocks[outer_hdr as usize].params[1];
        if ir.val_tys[p0.0 as usize] != Ty::I32 || ir.val_tys[p1.0 as usize] != Ty::I32 {
            continue;
        }

        // Unique dominating outside pred `outer_pre` (`Jump`) and unique backedge `outer_latch`.
        let mut pre_opt = None;
        let mut latch_opt = None;
        let mut preds_ok = true;
        for &p in dom.preds(outer_hdr) {
            if dom.dominates(outer_hdr, p) {
                if latch_opt.is_some() {
                    preds_ok = false;
                    break;
                }
                latch_opt = Some(p);
            } else {
                if pre_opt.is_some() {
                    preds_ok = false;
                    break;
                }
                pre_opt = Some(p);
            }
        }
        let (Some(outer_pre), Some(outer_latch)) = (pre_opt, latch_opt) else {
            continue;
        };
        if !preds_ok
            || touched.contains(&outer_pre)
            || touched.contains(&outer_latch)
            || outer_latch == outer_hdr
            || !dom.dominates(outer_pre, outer_hdr)
        {
            continue;
        }
        let Term::Jump {
            target: pre_tgt,
            args: pre_args,
        } = ir.blocks[outer_pre as usize].term
        else {
            continue;
        };
        if pre_tgt.0 != outer_hdr || pre_args.len != 2 {
            continue;
        }
        let pre_args_vec: Vec<Val> = ir.pool_slice(pre_args).to_vec();

        // Match `outer_latch(res_it)`: `total_next = res_it + total_p`, optional `px_next = px_p + 1`,
        // `CmpBranch` backedge to `outer_hdr` vs exit to `outer_exit`.
        if ir.blocks[outer_latch as usize].params.len() != 1 {
            continue;
        }
        let res_it_p = ir.blocks[outer_latch as usize].params[0];
        if ir.val_tys[res_it_p.0 as usize] != Ty::I32 {
            continue;
        }
        let mut total_pos_opt: Option<(usize, Val)> = None; // (pos in outer_hdr.params, total_next)
        let mut latch_px_next: Option<(usize, Val)> = None;
        let mut latch_ok = true;
        for inst in &ir.blocks[outer_latch as usize].insts {
            match (inst.res, inst.op) {
                (Some(r), Op::I32Bin(IntBinOp::Add, a, b)) if total_pos_opt.is_none() => {
                    let ra = resolve_copy(a, &def_op);
                    let rb = resolve_copy(b, &def_op);
                    if (ra == res_it_p && rb == p0) || (rb == res_it_p && ra == p0) {
                        total_pos_opt = Some((0, r));
                    } else if (ra == res_it_p && rb == p1) || (rb == res_it_p && ra == p1) {
                        total_pos_opt = Some((1, r));
                    } else {
                        latch_ok = false;
                        break;
                    }
                }
                (Some(r), Op::I32BinImm(IntBinOp::Add, a, 1)) if latch_px_next.is_none() => {
                    let ra = resolve_copy(a, &def_op);
                    if ra == p0 {
                        latch_px_next = Some((0, r));
                    } else if ra == p1 {
                        latch_px_next = Some((1, r));
                    } else {
                        latch_ok = false;
                        break;
                    }
                }
                (Some(r), Op::I32Bin(IntBinOp::Add, a, b)) if latch_px_next.is_none() => {
                    let ra = resolve_copy(a, &def_op);
                    let rb = resolve_copy(b, &def_op);
                    if (ra == p0 && const_i32(rb, &def_op) == Some(1))
                        || (rb == p0 && const_i32(ra, &def_op) == Some(1))
                    {
                        latch_px_next = Some((0, r));
                    } else if (ra == p1 && const_i32(rb, &def_op) == Some(1))
                        || (rb == p1 && const_i32(ra, &def_op) == Some(1))
                    {
                        latch_px_next = Some((1, r));
                    } else {
                        latch_ok = false;
                        break;
                    }
                }
                (Some(_), Op::ConstI32(_)) => {}
                _ => {
                    latch_ok = false;
                    break;
                }
            }
        }
        let (true, Some((total_pos, total_next))) = (latch_ok, total_pos_opt) else {
            continue;
        };
        let px_pos = 1 - total_pos;
        let px_p = ir.blocks[outer_hdr as usize].params[px_pos];
        let init_total = pre_args_vec[total_pos];
        let start_px = pre_args_vec[px_pos];

        // Find `px_next = px_p + 1` either in `outer_latch` or in `outer_hdr`.
        let mut px_next_opt: Option<Val> =
            latch_px_next.and_then(|(pos, v)| (pos == px_pos).then_some(v));
        let mut uses_unsigned_cvt = false;
        let mut outer_hdr_ok = true;
        for inst in &ir.blocks[outer_hdr as usize].insts {
            match (inst.res, inst.op) {
                (Some(r), Op::I32BinImm(IntBinOp::Add, a, 1))
                    if resolve_copy(a, &def_op) == px_p =>
                {
                    px_next_opt = Some(r);
                }
                (Some(r), Op::I32Bin(IntBinOp::Add, a, b))
                    if (resolve_copy(a, &def_op) == px_p && const_i32(b, &def_op) == Some(1))
                        || (resolve_copy(b, &def_op) == px_p
                            && const_i32(a, &def_op) == Some(1)) =>
                {
                    px_next_opt = Some(r);
                }
                (Some(_), Op::F32ConvertI32U(a)) if resolve_copy(a, &def_op) == px_p => {
                    uses_unsigned_cvt = true;
                }
                (Some(_), Op::F32ConvertI32S(a)) if resolve_copy(a, &def_op) == px_p => {}
                (
                    Some(_),
                    Op::F32Bin(
                        FloatBinOp::Add | FloatBinOp::Sub | FloatBinOp::Mul | FloatBinOp::Div,
                        ..,
                    )
                    | Op::F32Un(FloatUnOp::Neg | FloatUnOp::Abs | FloatUnOp::Sqrt, _)
                    | Op::ConstF32(_)
                    | Op::ConstI32(_)
                    | Op::Copy(_),
                ) => {}
                _ => {
                    outer_hdr_ok = false;
                    break;
                }
            }
        }
        let (true, Some(px_next)) = (outer_hdr_ok, px_next_opt) else {
            continue;
        };

        // Match `outer_latch.term`: `CmpBranch` testing `px_next != / <u end_px` -> `outer_hdr` vs `outer_exit`.
        let Term::CmpBranch {
            kind: lkind,
            a: la,
            b: lb,
            then_bb: ltb,
            then_args: lta,
            else_bb: leb,
            else_args: lea,
        } = ir.blocks[outer_latch as usize].term
        else {
            continue;
        };
        let (stay_on_then, back_args, outer_exit, outer_exit_args) =
            if ltb.0 == outer_hdr && leb.0 != outer_hdr {
                (true, lta, leb, lea)
            } else if leb.0 == outer_hdr && ltb.0 != outer_hdr {
                (false, lea, ltb, lta)
            } else {
                continue;
            };
        if outer_exit.0 == 0 || back_args.len != 2 {
            continue;
        }
        let back_sl = ir.pool_slice(back_args);
        if resolve_copy(back_sl[total_pos], &def_op) != total_next
            || resolve_copy(back_sl[px_pos], &def_op) != px_next
        {
            continue;
        }
        let end_px_opt: Option<(CmpOp, EndPx)> = match lkind {
            CmpBranchKind::I32Imm(cop, imm) if resolve_copy(la, &def_op) == px_next => {
                let sc = if stay_on_then { cop } else { cop.invert_int() };
                Some((sc, EndPx::Const(imm)))
            }
            CmpBranchKind::I32(cop) => {
                let sc = if stay_on_then { cop } else { cop.invert_int() };
                let rla = resolve_copy(la, &def_op);
                let rlb = resolve_copy(lb, &def_op);
                if rla == px_next {
                    Some((
                        sc,
                        const_i32(rlb, &def_op).map_or(EndPx::Val(rlb), EndPx::Const),
                    ))
                } else if rlb == px_next {
                    Some((
                        sc.swap(),
                        const_i32(rla, &def_op).map_or(EndPx::Val(rla), EndPx::Const),
                    ))
                } else {
                    None
                }
            }
            _ => None,
        };
        let Some((outer_stay_cop, end_px)) = end_px_opt else {
            continue;
        };
        if !matches!(outer_stay_cop, CmpOp::Ne | CmpOp::LtU) {
            continue;
        }
        if let EndPx::Val(ev) = end_px {
            let db = def_block[ev.0 as usize];
            if db == u32::MAX || !dom.dominates(db, outer_pre) {
                continue;
            }
        }

        // 2. Match `outer_hdr.term`: `Jump -> inner_hdr(inner_init_args)`.
        let Term::Jump {
            target: inner_hdr_id,
            args: inner_init_args,
        } = ir.blocks[outer_hdr as usize].term
        else {
            continue;
        };
        let inner_hdr = inner_hdr_id.0;
        if inner_hdr == outer_hdr
            || inner_hdr == outer_latch
            || inner_hdr == outer_exit.0
            || touched.contains(&inner_hdr)
            || !ir.blocks[inner_hdr as usize].is_loop_header
            || dom.preds(inner_hdr).len() != 2
            || !dom.preds(inner_hdr).contains(&outer_hdr)
        {
            continue;
        }
        let inner_params = &ir.blocks[inner_hdr as usize].params;
        if inner_params.len() < 2
            || inner_params.len() > 5
            || inner_init_args.len as usize != inner_params.len()
        {
            continue;
        }
        let inner_init_sl = ir.pool_slice(inner_init_args);
        let mut it_pos_opt: Option<usize> = None;
        let mut state_positions: Vec<usize> = Vec::new();
        let mut inner_params_ok = true;
        for (pi, &ip) in inner_params.iter().enumerate() {
            match ir.val_tys[ip.0 as usize] {
                Ty::I32 if it_pos_opt.is_none() => it_pos_opt = Some(pi),
                Ty::F32 => state_positions.push(pi),
                _ => {
                    inner_params_ok = false;
                    break;
                }
            }
        }
        let (true, Some(it_pos)) = (inner_params_ok, it_pos_opt) else {
            continue;
        };
        if state_positions.is_empty() {
            continue;
        }
        let it_p = inner_params[it_pos];
        let Some(c_init_it) = const_i32(inner_init_sl[it_pos], &def_op) else {
            continue;
        };

        // 3. Trace linear inner loop chain `chain = [b0=inner_hdr, ..., inner_latch]` (`1..=4` blocks)
        //    collecting early-exit `F32` checks and optional break trampoline blocks.
        struct InnerCheck {
            cop: CmpOp,
            break_on_true: bool,
            a: Val,
            b: Val,
            off: i32,
        }
        let mut chain: Vec<u32> = Vec::new();
        let mut checks: Vec<InnerCheck> = Vec::new();
        let mut break_tramps: Vec<u32> = Vec::new();
        let mut it_next_opt: Option<(Val, i32)> = None;
        let mut inner_latch_info: Option<(u32, ValRange, Val, i32, CmpOp)> = None; // (latch_bb, back_args, nat_out, max_it, stay_cop)

        let match_break_arm =
            |cur_b: u32, tgt: BlockId, targs: ValRange| -> Option<(Option<u32>, i32)> {
                let off_of_val = |v: Val, allowed_bb: u32| -> Option<i32> {
                    let rv = resolve_copy(v, &def_op);
                    if rv == it_p {
                        return Some(0);
                    }
                    if def_block[rv.0 as usize] == allowed_bb {
                        match def_op[rv.0 as usize] {
                            Some(Op::I32BinImm(IntBinOp::Add, a, k))
                                if resolve_copy(a, &def_op) == it_p =>
                            {
                                return Some(k);
                            }
                            Some(Op::I32Bin(IntBinOp::Add, a, b)) => {
                                let ra = resolve_copy(a, &def_op);
                                let rb = resolve_copy(b, &def_op);
                                if ra == it_p {
                                    return const_i32(rb, &def_op);
                                }
                                if rb == it_p {
                                    return const_i32(ra, &def_op);
                                }
                            }
                            _ => {}
                        }
                    }
                    None
                };
                if tgt.0 == outer_latch && targs.len == 1 {
                    let v = ir.pool_slice(targs)[0];
                    return off_of_val(v, cur_b).map(|k| (None, k));
                }
                if targs.len == 0
                    && tgt.0 != 0
                    && tgt.0 != outer_hdr
                    && tgt.0 != inner_hdr
                    && tgt.0 != outer_latch
                    && !touched.contains(&tgt.0)
                    && dom.preds(tgt.0) == [cur_b]
                    && ir.blocks[tgt.0 as usize].params.is_empty()
                {
                    let mut tramp_ok = true;
                    for ins in &ir.blocks[tgt.0 as usize].insts {
                        match (ins.res, ins.op) {
                            (Some(_), Op::I32BinImm(IntBinOp::Add, a, _))
                                if resolve_copy(a, &def_op) == it_p => {}
                            (Some(_), Op::ConstI32(_)) => {}
                            _ => {
                                tramp_ok = false;
                                break;
                            }
                        }
                    }
                    if tramp_ok
                        && let Term::Jump {
                            target: jt,
                            args: ja,
                        } = ir.blocks[tgt.0 as usize].term
                        && jt.0 == outer_latch
                        && ja.len == 1
                    {
                        let v = ir.pool_slice(ja)[0];
                        return off_of_val(v, tgt.0).map(|k| (Some(tgt.0), k));
                    }
                }
                None
            };

        let mut cur_b = inner_hdr;
        let mut chain_ok = true;
        for _step_b in 0..5 {
            if chain.contains(&cur_b) || touched.contains(&cur_b) {
                chain_ok = false;
                break;
            }
            chain.push(cur_b);
            for inst in &ir.blocks[cur_b as usize].insts {
                match (inst.res, inst.op) {
                    (
                        Some(_),
                        Op::F32Bin(
                            FloatBinOp::Add | FloatBinOp::Sub | FloatBinOp::Mul | FloatBinOp::Div,
                            ..,
                        )
                        | Op::F32Un(FloatUnOp::Neg | FloatUnOp::Abs | FloatUnOp::Sqrt, _)
                        | Op::ConstF32(_)
                        | Op::ConstI32(_)
                        | Op::Copy(_),
                    ) => {}
                    (Some(r), Op::I32BinImm(IntBinOp::Add, a, k))
                        if resolve_copy(a, &def_op) == it_p && (1..=16).contains(&k) =>
                    {
                        it_next_opt = Some((r, k));
                    }
                    _ => {
                        chain_ok = false;
                        break;
                    }
                }
            }
            if !chain_ok {
                break;
            }

            match ir.blocks[cur_b as usize].term {
                Term::CmpBranch {
                    kind: CmpBranchKind::F32(cop),
                    a,
                    b,
                    then_bb,
                    then_args,
                    else_bb,
                    else_args,
                } if checks.len() < 4 => {
                    let tb = match_break_arm(cur_b, then_bb, then_args);
                    let eb = match_break_arm(cur_b, else_bb, else_args);
                    match (tb, eb) {
                        (Some((tr, off)), None) if else_args.len == 0 => {
                            if let Some(tbb) = tr {
                                break_tramps.push(tbb);
                            }
                            checks.push(InnerCheck {
                                cop,
                                break_on_true: true,
                                a: resolve_copy(a, &def_op),
                                b: resolve_copy(b, &def_op),
                                off,
                            });
                            let nxt = else_bb.0;
                            if dom.preds(nxt) != [cur_b]
                                || !ir.blocks[nxt as usize].params.is_empty()
                            {
                                chain_ok = false;
                                break;
                            }
                            cur_b = nxt;
                        }
                        (None, Some((tr, off))) if then_args.len == 0 => {
                            if let Some(tbb) = tr {
                                break_tramps.push(tbb);
                            }
                            checks.push(InnerCheck {
                                cop,
                                break_on_true: false,
                                a: resolve_copy(a, &def_op),
                                b: resolve_copy(b, &def_op),
                                off,
                            });
                            let nxt = then_bb.0;
                            if dom.preds(nxt) != [cur_b]
                                || !ir.blocks[nxt as usize].params.is_empty()
                            {
                                chain_ok = false;
                                break;
                            }
                            cur_b = nxt;
                        }
                        _ => {
                            chain_ok = false;
                            break;
                        }
                    }
                }
                Term::CmpBranch {
                    kind,
                    a,
                    b,
                    then_bb,
                    then_args,
                    else_bb,
                    else_args,
                } => {
                    let Some((it_next, _)) = it_next_opt else {
                        chain_ok = false;
                        break;
                    };
                    let match_nat_exit =
                        |tgt: BlockId, targs: ValRange| -> Option<(Option<u32>, Val)> {
                            if tgt.0 == outer_latch && targs.len == 1 {
                                return Some((None, ir.pool_slice(targs)[0]));
                            }
                            if targs.len == 0
                                && tgt.0 != 0
                                && tgt.0 != outer_hdr
                                && tgt.0 != inner_hdr
                                && tgt.0 != outer_latch
                                && !touched.contains(&tgt.0)
                                && dom.preds(tgt.0) == [cur_b]
                                && ir.blocks[tgt.0 as usize].params.is_empty()
                                && ir.blocks[tgt.0 as usize]
                                    .insts
                                    .iter()
                                    .all(|ins| matches!(ins.op, Op::ConstI32(_) | Op::Copy(_)))
                                && let Term::Jump {
                                    target: jt,
                                    args: ja,
                                } = ir.blocks[tgt.0 as usize].term
                                && jt.0 == outer_latch
                                && ja.len == 1
                            {
                                return Some((Some(tgt.0), ir.pool_slice(ja)[0]));
                            }
                            None
                        };
                    let (back_on_then, back_args, nat_tramp, nat_out_val) = if then_bb.0
                        == inner_hdr
                        && let Some((tr, nv)) = match_nat_exit(else_bb, else_args)
                    {
                        (true, then_args, tr, nv)
                    } else if else_bb.0 == inner_hdr
                        && let Some((tr, nv)) = match_nat_exit(then_bb, then_args)
                    {
                        (false, else_args, tr, nv)
                    } else {
                        chain_ok = false;
                        break;
                    };
                    if let Some(tbb) = nat_tramp {
                        break_tramps.push(tbb);
                    }
                    let cmp_info = match kind {
                        CmpBranchKind::I32Imm(cop, imm) if resolve_copy(a, &def_op) == it_next => {
                            let sc = if back_on_then { cop } else { cop.invert_int() };
                            Some((sc, imm))
                        }
                        CmpBranchKind::I32(cop) => {
                            let sc = if back_on_then { cop } else { cop.invert_int() };
                            let ra = resolve_copy(a, &def_op);
                            let rb = resolve_copy(b, &def_op);
                            if ra == it_next {
                                const_i32(rb, &def_op).map(|m| (sc, m))
                            } else if rb == it_next {
                                const_i32(ra, &def_op).map(|m| (sc.swap(), m))
                            } else {
                                None
                            }
                        }
                        _ => None,
                    };
                    let Some((sc, max_it)) = cmp_info else {
                        chain_ok = false;
                        break;
                    };
                    inner_latch_info = Some((cur_b, back_args, nat_out_val, max_it, sc));
                    break;
                }
                _ => {
                    chain_ok = false;
                    break;
                }
            }
        }
        let (
            true,
            Some((it_next, step_it)),
            Some((inner_latch, inner_back_args, nat_out, max_it, inner_stay_cop)),
        ) = (chain_ok, it_next_opt, inner_latch_info)
        else {
            continue;
        };
        if checks.is_empty()
            || !dom.preds(inner_hdr).contains(&inner_latch)
            || inner_back_args.len as usize != inner_params.len()
        {
            continue;
        }
        let inner_back_sl = ir.pool_slice(inner_back_args);
        if resolve_copy(inner_back_sl[it_pos], &def_op) != it_next {
            continue;
        }

        // Compute exact inner trip count & verify `base_it` + `delta_after` matches every break + natural exit.
        let iu = c_init_it as u32;
        let mu = max_it as u32;
        let su = step_it as u32;
        let trips_opt: Option<u32> = match inner_stay_cop {
            CmpOp::Ne if iu < mu && (mu - iu).is_multiple_of(su) => Some((mu - iu) / su),
            CmpOp::LtU if iu < mu => {
                let t = (mu - iu - 1) / su + 1;
                (u64::from(iu) + u64::from(t) * u64::from(su) <= u64::from(u32::MAX)).then_some(t)
            }
            CmpOp::LtS if c_init_it < max_it => {
                let diff = (i64::from(max_it) - i64::from(c_init_it)) as u64;
                let t = (diff - 1) / u64::from(su) + 1;
                (i64::from(c_init_it) + (t as i64) * i64::from(step_it) <= i64::from(i32::MAX))
                    .then_some(t as u32)
            }
            _ => None,
        };
        let Some(inner_trips) = trips_opt else {
            continue;
        };
        if inner_trips == 0 || inner_trips > 1_000_000 {
            continue;
        }
        let base_it = c_init_it.wrapping_add(checks[0].off);
        let mut deltas: Vec<i32> = Vec::with_capacity(checks.len());
        for j in 0..checks.len() - 1 {
            deltas.push(checks[j + 1].off.wrapping_sub(checks[j].off));
        }
        deltas.push(step_it.wrapping_sub(checks[checks.len() - 1].off.wrapping_sub(checks[0].off)));
        let expected_nat = base_it.wrapping_add((inner_trips as i32).wrapping_mul(step_it));
        let actual_nat_opt = if resolve_copy(nat_out, &def_op) == it_next {
            Some(c_init_it.wrapping_add((inner_trips as i32).wrapping_mul(step_it)))
        } else {
            const_i32(nat_out, &def_op)
        };
        if actual_nat_opt != Some(expected_nat) {
            continue;
        }

        // 4. Verify closed loop ownership and zero escaping values (other than `total_next`).
        let mut owned_bbs: HashSet<u32> = fx_set();
        owned_bbs.insert(outer_hdr);
        owned_bbs.insert(outer_latch);
        for &b in &chain {
            owned_bbs.insert(b);
        }
        for &b in &break_tramps {
            owned_bbs.insert(b);
        }
        if owned_bbs.contains(&outer_exit.0) || owned_bbs.contains(&outer_pre) {
            continue;
        }
        let all_internal_preds_ok = owned_bbs
            .iter()
            .all(|&b| b == outer_hdr || dom.preds(b).iter().all(|p| owned_bbs.contains(p)));
        if !all_internal_preds_ok {
            continue;
        }
        let outer_exit_args_vec: Vec<Val> = ir.pool_slice(outer_exit_args).to_vec();
        let mut outside_uses_total_next = false;
        let mut bad_escape = false;
        // Check raw `v` (not copy-resolved) so an escaping `Op::Copy` defined inside `owned_bbs`
        // is properly rejected instead of leaving a dangling/non-dominating SSA use after rewrite.
        for &v in &outer_exit_args_vec {
            if v == total_next {
                continue;
            }
            let db = def_block[v.0 as usize];
            if db == u32::MAX || owned_bbs.contains(&db) {
                bad_escape = true;
                break;
            }
        }
        if !bad_escape {
            for (bi, bb) in ir.blocks.iter().enumerate() {
                if owned_bbs.contains(&(bi as u32)) {
                    continue;
                }
                for inst in &bb.insts {
                    inst.op.for_each_use(&ir.val_pool, |v| {
                        if v == total_next {
                            outside_uses_total_next = true;
                        } else if (v.0 as usize) < def_block.len()
                            && owned_bbs.contains(&def_block[v.0 as usize])
                        {
                            bad_escape = true;
                        }
                    });
                }
                bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                    if v == total_next {
                        outside_uses_total_next = true;
                    } else if (v.0 as usize) < def_block.len()
                        && owned_bbs.contains(&def_block[v.0 as usize])
                    {
                        bad_escape = true;
                    }
                });
                if bad_escape {
                    break;
                }
            }
        }
        if bad_escape {
            continue;
        }

        // 5. Build `OuterSimdLoopDesc` with exact virtual register allocation (`0..MAX_OUTER_SIMD_VREGS`).
        let mut f32_args: Vec<Val> = Vec::new();
        let mut const_f32s: Vec<u32> = Vec::new();
        let mut intern_const = |bits: u32| -> Option<u8> {
            if let Some(p) = const_f32s.iter().position(|&b| b == bits) {
                return u8::try_from(p).ok();
            }
            let idx = u8::try_from(const_f32s.len()).ok()?;
            const_f32s.push(bits);
            Some(idx)
        };

        // Scan all F32 values referenced by `outer_hdr` and `chain`.
        let mut outer_f32_used_in_chain: Vec<Val> = Vec::new();
        let mut chain_consts: Vec<u32> = Vec::new();
        let mut scan_ok = true;
        let record_f32_ref = |raw_v: Val,
                              in_chain: bool,
                              f32_args: &mut Vec<Val>,
                              outer_used: &mut Vec<Val>,
                              ch_consts: &mut Vec<u32>|
         -> bool {
            let v = resolve_copy(raw_v, &def_op);
            if ir.val_tys[v.0 as usize] != Ty::F32 {
                return false;
            }
            if let Some(bits) = const_f32(v, &def_op) {
                if in_chain && !ch_consts.contains(&bits) {
                    ch_consts.push(bits);
                }
                return true;
            }
            let db = def_block[v.0 as usize];
            if db == u32::MAX {
                return false;
            }
            if !owned_bbs.contains(&db) {
                if !dom.dominates(db, outer_pre) {
                    return false;
                }
                if !f32_args.contains(&v) {
                    f32_args.push(v);
                }
                return true;
            }
            if db == outer_hdr {
                if in_chain && !outer_used.contains(&v) {
                    outer_used.push(v);
                }
                return true;
            }
            in_chain && chain.contains(&db)
        };

        for inst in &ir.blocks[outer_hdr as usize].insts {
            match inst.op {
                Op::F32Bin(_, a, b) => {
                    if !record_f32_ref(
                        a,
                        false,
                        &mut f32_args,
                        &mut outer_f32_used_in_chain,
                        &mut chain_consts,
                    ) || !record_f32_ref(
                        b,
                        false,
                        &mut f32_args,
                        &mut outer_f32_used_in_chain,
                        &mut chain_consts,
                    ) {
                        scan_ok = false;
                        break;
                    }
                }
                Op::F32Un(_, a)
                    if !record_f32_ref(
                        a,
                        false,
                        &mut f32_args,
                        &mut outer_f32_used_in_chain,
                        &mut chain_consts,
                    ) =>
                {
                    scan_ok = false;
                    break;
                }
                _ => {}
            }
        }
        for &sp in &state_positions {
            if !record_f32_ref(
                inner_init_sl[sp],
                false,
                &mut f32_args,
                &mut outer_f32_used_in_chain,
                &mut chain_consts,
            ) {
                scan_ok = false;
            }
        }
        for &cb in &chain {
            for inst in &ir.blocks[cb as usize].insts {
                match inst.op {
                    Op::F32Bin(_, a, b) => {
                        if !record_f32_ref(
                            a,
                            true,
                            &mut f32_args,
                            &mut outer_f32_used_in_chain,
                            &mut chain_consts,
                        ) || !record_f32_ref(
                            b,
                            true,
                            &mut f32_args,
                            &mut outer_f32_used_in_chain,
                            &mut chain_consts,
                        ) {
                            scan_ok = false;
                            break;
                        }
                    }
                    Op::F32Un(_, a)
                        if !record_f32_ref(
                            a,
                            true,
                            &mut f32_args,
                            &mut outer_f32_used_in_chain,
                            &mut chain_consts,
                        ) =>
                    {
                        scan_ok = false;
                        break;
                    }
                    _ => {}
                }
            }
        }
        for chk in &checks {
            if !record_f32_ref(
                chk.a,
                true,
                &mut f32_args,
                &mut outer_f32_used_in_chain,
                &mut chain_consts,
            ) || !record_f32_ref(
                chk.b,
                true,
                &mut f32_args,
                &mut outer_f32_used_in_chain,
                &mut chain_consts,
            ) {
                scan_ok = false;
            }
        }
        for &sp in &state_positions {
            if !record_f32_ref(
                inner_back_sl[sp],
                true,
                &mut f32_args,
                &mut outer_f32_used_in_chain,
                &mut chain_consts,
            ) {
                scan_ok = false;
            }
        }
        if !scan_ok {
            continue;
        }

        // Assign pinned vregs:
        //   0..n_f32_args                : runtime f32_args
        //   + chain_consts               : one-time init_steps BcastConst
        //   + outer_f32_used_in_chain    : computed in pre_steps, live across inner loop
        //   + state_positions            : inner loop FP state params
        let mut val_vreg: HashMap<Val, u8> = fx_map();
        let mut const_pinned: HashMap<u32, u8> = fx_map();
        let mut next_pin: u8 = 0;
        let mut init_steps: Vec<OuterSimdStep> = Vec::new();

        for &fv in &f32_args {
            if next_pin >= MAX_OUTER_SIMD_VREGS {
                scan_ok = false;
                break;
            }
            val_vreg.insert(fv, next_pin);
            next_pin += 1;
        }
        for &bits in &chain_consts {
            if next_pin >= MAX_OUTER_SIMD_VREGS {
                scan_ok = false;
                break;
            }
            let Some(cidx) = intern_const(bits) else {
                scan_ok = false;
                break;
            };
            init_steps.push(OuterSimdStep::BcastConst {
                dst: next_pin,
                const_idx: cidx,
            });
            const_pinned.insert(bits, next_pin);
            next_pin += 1;
        }
        let mut outer_pinned_set: HashMap<Val, u8> = fx_map();
        for &ov in &outer_f32_used_in_chain {
            if next_pin >= MAX_OUTER_SIMD_VREGS {
                scan_ok = false;
                break;
            }
            outer_pinned_set.insert(ov, next_pin);
            val_vreg.insert(ov, next_pin);
            next_pin += 1;
        }
        let mut state_vregs: Vec<u8> = Vec::with_capacity(state_positions.len());
        for &sp in &state_positions {
            if next_pin >= MAX_OUTER_SIMD_VREGS {
                scan_ok = false;
                break;
            }
            let sv = inner_params[sp];
            val_vreg.insert(sv, next_pin);
            state_vregs.push(next_pin);
            next_pin += 1;
        }
        let n_pinned = next_pin;
        if !scan_ok || n_pinned >= MAX_OUTER_SIMD_VREGS {
            continue;
        }
        let mut max_vreg: u8 = n_pinned.saturating_sub(1);

        // Compile `pre_steps` (outer_hdr F32 ops + inner state initialization).
        let outer_insts: Vec<Inst> = ir.blocks[outer_hdr as usize].insts.clone();
        let mut pre_last_use: HashMap<Val, usize> = fx_map();
        for (idx, inst) in outer_insts.iter().enumerate() {
            match inst.op {
                Op::F32Bin(_, a, b) => {
                    pre_last_use.insert(resolve_copy(a, &def_op), idx);
                    pre_last_use.insert(resolve_copy(b, &def_op), idx);
                }
                Op::F32Un(_, a) => {
                    pre_last_use.insert(resolve_copy(a, &def_op), idx);
                }
                _ => {}
            }
        }
        for &ov in &outer_f32_used_in_chain {
            pre_last_use.insert(ov, usize::MAX);
        }
        for &sp in &state_positions {
            pre_last_use.insert(resolve_copy(inner_init_sl[sp], &def_op), usize::MAX);
        }

        let mut pre_steps: Vec<OuterSimdStep> = Vec::new();
        let mut pre_vreg: HashMap<Val, u8> = val_vreg.clone();
        let mut in_use: u16 = (1u16 << n_pinned) - 1;
        let alloc_temp = |in_use: &mut u16, max_vreg: &mut u8| -> Option<u8> {
            for r in n_pinned..MAX_OUTER_SIMD_VREGS {
                if (*in_use & (1u16 << r)) == 0 {
                    *in_use |= 1u16 << r;
                    *max_vreg = (*max_vreg).max(r);
                    return Some(r);
                }
            }
            None
        };
        let mut pre_ok = true;
        for (idx, inst) in outer_insts.iter().enumerate() {
            let Some(r) = inst.res else { continue };
            if ir.val_tys[r.0 as usize] != Ty::F32
                || matches!(inst.op, Op::ConstF32(_) | Op::Copy(_))
            {
                continue;
            }
            if !pre_last_use.contains_key(&r) {
                continue;
            }
            // Helper to obtain vreg for an operand in `pre_steps`, materializing unpinned ConstF32 into a temp.
            let mut ephem_temps: Vec<u8> = Vec::new();
            let mut get_pre_op = |raw_v: Val,
                                  in_use: &mut u16,
                                  max_vreg: &mut u8,
                                  pre_steps: &mut Vec<OuterSimdStep>,
                                  ephem: &mut Vec<u8>|
             -> Option<u8> {
                let v = resolve_copy(raw_v, &def_op);
                if let Some(&vr) = pre_vreg.get(&v) {
                    return Some(vr);
                }
                if let Some(bits) = const_f32(v, &def_op) {
                    if let Some(&vr) = const_pinned.get(&bits) {
                        return Some(vr);
                    }
                    let cidx = intern_const(bits)?;
                    let t = alloc_temp(in_use, max_vreg)?;
                    pre_steps.push(OuterSimdStep::BcastConst {
                        dst: t,
                        const_idx: cidx,
                    });
                    ephem.push(t);
                    return Some(t);
                }
                None
            };

            let step_built: Option<OuterSimdStep> = match inst.op {
                Op::F32ConvertI32U(_) | Op::F32ConvertI32S(_) => {
                    let signed = matches!(inst.op, Op::F32ConvertI32S(_));
                    let dst = if let Some(&p) = outer_pinned_set.get(&r) {
                        p
                    } else if let Some(t) = alloc_temp(&mut in_use, &mut max_vreg) {
                        pre_vreg.insert(r, t);
                        t
                    } else {
                        pre_ok = false;
                        break;
                    };
                    Some(OuterSimdStep::CvtPxToF32 { dst, signed })
                }
                Op::F32Bin(bop, a, b) => {
                    let (Some(lv), Some(rv)) = (
                        get_pre_op(
                            a,
                            &mut in_use,
                            &mut max_vreg,
                            &mut pre_steps,
                            &mut ephem_temps,
                        ),
                        get_pre_op(
                            b,
                            &mut in_use,
                            &mut max_vreg,
                            &mut pre_steps,
                            &mut ephem_temps,
                        ),
                    ) else {
                        pre_ok = false;
                        break;
                    };
                    // Release dying temps so `dst` can reuse them in-place!
                    for &et in &ephem_temps {
                        in_use &= !(1u16 << et);
                    }
                    for raw_op in [a, b] {
                        let ov = resolve_copy(raw_op, &def_op);
                        if pre_last_use.get(&ov) == Some(&idx)
                            && let Some(&vr) = pre_vreg.get(&ov)
                            && vr >= n_pinned
                        {
                            in_use &= !(1u16 << vr);
                        }
                    }
                    let dst = if let Some(&p) = outer_pinned_set.get(&r) {
                        p
                    } else if let Some(t) = alloc_temp(&mut in_use, &mut max_vreg) {
                        pre_vreg.insert(r, t);
                        t
                    } else {
                        pre_ok = false;
                        break;
                    };
                    Some(OuterSimdStep::F32Bin {
                        op: bop,
                        dst,
                        lhs: lv,
                        rhs: rv,
                    })
                }
                Op::F32Un(uop, a) => {
                    let Some(sv) = get_pre_op(
                        a,
                        &mut in_use,
                        &mut max_vreg,
                        &mut pre_steps,
                        &mut ephem_temps,
                    ) else {
                        pre_ok = false;
                        break;
                    };
                    for &et in &ephem_temps {
                        in_use &= !(1u16 << et);
                    }
                    let ov = resolve_copy(a, &def_op);
                    if pre_last_use.get(&ov) == Some(&idx)
                        && let Some(&vr) = pre_vreg.get(&ov)
                        && vr >= n_pinned
                    {
                        in_use &= !(1u16 << vr);
                    }
                    let dst = if let Some(&p) = outer_pinned_set.get(&r) {
                        p
                    } else if let Some(t) = alloc_temp(&mut in_use, &mut max_vreg) {
                        pre_vreg.insert(r, t);
                        t
                    } else {
                        pre_ok = false;
                        break;
                    };
                    Some(OuterSimdStep::F32Un {
                        op: uop,
                        dst,
                        src: sv,
                    })
                }
                _ => None,
            };
            if let Some(st) = step_built {
                pre_steps.push(st);
            }
        }
        if !pre_ok {
            continue;
        }
        // Initialize inner state vregs at end of `pre_steps`.
        for (mi, &sp) in state_positions.iter().enumerate() {
            let iv = resolve_copy(inner_init_sl[sp], &def_op);
            let dst = state_vregs[mi];
            if let Some(bits) = const_f32(iv, &def_op) {
                if let Some(&src) = const_pinned.get(&bits) {
                    pre_steps.push(OuterSimdStep::Move { dst, src });
                } else if let Some(cidx) = intern_const(bits) {
                    pre_steps.push(OuterSimdStep::BcastConst {
                        dst,
                        const_idx: cidx,
                    });
                } else {
                    pre_ok = false;
                    break;
                }
            } else if let Some(&src) = pre_vreg.get(&iv) {
                if src != dst {
                    pre_steps.push(OuterSimdStep::Move { dst, src });
                }
            } else {
                pre_ok = false;
                break;
            }
        }
        if !pre_ok {
            continue;
        }

        // Compile `inner_steps` + `backedge_copies`.
        enum InnerItem {
            Inst(Inst),
            Break {
                cop: CmpOp,
                break_on_true: bool,
                a: Val,
                b: Val,
                delta: i32,
            },
        }
        let mut items: Vec<InnerItem> = Vec::new();
        for (ci, &cb) in chain.iter().enumerate() {
            for &ins in &ir.blocks[cb as usize].insts {
                if let Some(r) = ins.res
                    && ir.val_tys[r.0 as usize] == Ty::F32
                    && matches!(ins.op, Op::F32Bin(..) | Op::F32Un(..))
                {
                    items.push(InnerItem::Inst(ins));
                }
            }
            if ci < checks.len() {
                let chk = &checks[ci];
                items.push(InnerItem::Break {
                    cop: chk.cop,
                    break_on_true: chk.break_on_true,
                    a: chk.a,
                    b: chk.b,
                    delta: deltas[ci],
                });
            }
        }
        let mut inner_last_use: HashMap<Val, usize> = fx_map();
        for (idx, item) in items.iter().enumerate() {
            match *item {
                InnerItem::Inst(ins) => match ins.op {
                    Op::F32Bin(_, a, b) => {
                        inner_last_use.insert(resolve_copy(a, &def_op), idx);
                        inner_last_use.insert(resolve_copy(b, &def_op), idx);
                    }
                    Op::F32Un(_, a) => {
                        inner_last_use.insert(resolve_copy(a, &def_op), idx);
                    }
                    _ => {}
                },
                InnerItem::Break { a, b, .. } => {
                    inner_last_use.insert(resolve_copy(a, &def_op), idx);
                    inner_last_use.insert(resolve_copy(b, &def_op), idx);
                }
            }
        }
        for &sp in &state_positions {
            inner_last_use.insert(resolve_copy(inner_back_sl[sp], &def_op), usize::MAX);
        }

        let mut inner_vreg: HashMap<Val, u8> = val_vreg;
        let mut inner_steps: Vec<OuterSimdStep> = Vec::new();
        in_use = (1u16 << n_pinned) - 1;
        let get_in_vreg = |raw_v: Val, inner_vreg: &HashMap<Val, u8>| -> Option<u8> {
            let v = resolve_copy(raw_v, &def_op);
            if let Some(&vr) = inner_vreg.get(&v) {
                return Some(vr);
            }
            if let Some(bits) = const_f32(v, &def_op) {
                return const_pinned.get(&bits).copied();
            }
            None
        };
        let mut inner_ok = true;
        for (idx, item) in items.iter().enumerate() {
            match *item {
                InnerItem::Inst(ins) => {
                    let r = ins.res.unwrap();
                    if !inner_last_use.contains_key(&r) {
                        continue;
                    }
                    match ins.op {
                        Op::F32Bin(bop, a, b) => {
                            let (Some(lv), Some(rv)) =
                                (get_in_vreg(a, &inner_vreg), get_in_vreg(b, &inner_vreg))
                            else {
                                inner_ok = false;
                                break;
                            };
                            for raw_op in [a, b] {
                                let ov = resolve_copy(raw_op, &def_op);
                                if inner_last_use.get(&ov) == Some(&idx)
                                    && let Some(&vr) = inner_vreg.get(&ov)
                                    && vr >= n_pinned
                                {
                                    in_use &= !(1u16 << vr);
                                }
                            }
                            let Some(dst) = alloc_temp(&mut in_use, &mut max_vreg) else {
                                inner_ok = false;
                                break;
                            };
                            inner_vreg.insert(r, dst);
                            inner_steps.push(OuterSimdStep::F32Bin {
                                op: bop,
                                dst,
                                lhs: lv,
                                rhs: rv,
                            });
                        }
                        Op::F32Un(uop, a) => {
                            let Some(sv) = get_in_vreg(a, &inner_vreg) else {
                                inner_ok = false;
                                break;
                            };
                            let ov = resolve_copy(a, &def_op);
                            if inner_last_use.get(&ov) == Some(&idx)
                                && let Some(&vr) = inner_vreg.get(&ov)
                                && vr >= n_pinned
                            {
                                in_use &= !(1u16 << vr);
                            }
                            let Some(dst) = alloc_temp(&mut in_use, &mut max_vreg) else {
                                inner_ok = false;
                                break;
                            };
                            inner_vreg.insert(r, dst);
                            inner_steps.push(OuterSimdStep::F32Un {
                                op: uop,
                                dst,
                                src: sv,
                            });
                        }
                        _ => {}
                    }
                }
                InnerItem::Break {
                    cop,
                    break_on_true,
                    a,
                    b,
                    delta,
                } => {
                    let (Some(lv), Some(rv)) =
                        (get_in_vreg(a, &inner_vreg), get_in_vreg(b, &inner_vreg))
                    else {
                        inner_ok = false;
                        break;
                    };
                    inner_steps.push(OuterSimdStep::BreakIf {
                        cop,
                        break_on_true,
                        lhs: lv,
                        rhs: rv,
                        delta_after: delta,
                    });
                    for raw_op in [a, b] {
                        let ov = resolve_copy(raw_op, &def_op);
                        if inner_last_use.get(&ov) == Some(&idx)
                            && let Some(&vr) = inner_vreg.get(&ov)
                            && vr >= n_pinned
                        {
                            in_use &= !(1u16 << vr);
                        }
                    }
                }
            }
        }
        if !inner_ok {
            continue;
        }
        let mut backedge_copies: Vec<(u8, u8)> = Vec::with_capacity(state_positions.len());
        for (mi, &sp) in state_positions.iter().enumerate() {
            let Some(src) = get_in_vreg(inner_back_sl[sp], &inner_vreg) else {
                inner_ok = false;
                break;
            };
            backedge_copies.push((state_vregs[mi], src));
        }
        let n_vregs = (max_vreg + 1).max(n_pinned);
        if !inner_ok || n_vregs > MAX_OUTER_SIMD_VREGS {
            continue;
        }

        // 6. Rewrite CFG: static constant safe bounds replace directly; dynamic bounds get a guard.
        let static_safe = match (const_i32(start_px, &def_op), end_px) {
            (Some(cs), EndPx::Const(ce)) => {
                let su = cs as u32;
                let eu = ce as u32;
                su < eu && eu - su >= 4 && (!uses_unsigned_cvt || eu <= i32::MAX as u32)
            }
            _ => false,
        };
        if !static_safe && outside_uses_total_next && dom.preds(outer_exit.0) != [outer_latch] {
            // Dynamic-bound fast+slow split can only materialize an exit block param for
            // `total_next` when `outer_latch` is `outer_exit`'s sole predecessor.
            continue;
        }
        if ir.blocks.len() + 4 > MAX_BLOCKS_PER_FN
            || ir.val_tys.len() + 8 > MAX_IR_VALS_PER_FN
            || ir.val_pool.len() + f32_args.len() + outer_exit_args_vec.len() * 2 + 10
                > MAX_VAL_POOL_PER_FN
        {
            continue;
        }

        let desc_idx = ir.outer_simd_loops.len() as u32;
        ir.outer_simd_loops.push(OuterSimdLoopDesc {
            n_f32_args: f32_args.len() as u8,
            n_vregs,
            const_f32s,
            base_it,
            inner_trips,
            init_steps,
            pre_steps,
            inner_steps,
            backedge_copies,
        });

        let mut push_val = |ir: &mut IrFunc, ty: Ty, bb: u32, op: Option<Op>| -> Val {
            let v = ir.push_val(ty);
            def_block.push(bb);
            def_op.push(op);
            v
        };

        if static_safe {
            let EndPx::Const(ce) = end_px else {
                unreachable!()
            };
            let end_v = push_val(ir, Ty::I32, outer_pre, Some(Op::ConstI32(ce)));
            let mut simd_args_vec = Vec::with_capacity(2 + f32_args.len());
            simd_args_vec.push(start_px);
            simd_args_vec.push(end_v);
            simd_args_vec.extend_from_slice(&f32_args);
            let simd_args = ir.push_pool(&simd_args_vec)?;
            let simd_op = Op::SimdOuterLoop {
                desc_idx,
                args: simd_args,
            };
            let vec_sum = push_val(ir, Ty::I32, outer_pre, Some(simd_op));
            let add_op = Op::I32Bin(IntBinOp::Add, init_total, vec_sum);
            let total_final = push_val(ir, Ty::I32, outer_pre, Some(add_op));
            ir.blocks[outer_pre as usize].insts.push(Inst {
                res: Some(end_v),
                op: Op::ConstI32(ce),
            });
            ir.blocks[outer_pre as usize].insts.push(Inst {
                res: Some(vec_sum),
                op: simd_op,
            });
            ir.blocks[outer_pre as usize].insts.push(Inst {
                res: Some(total_final),
                op: add_op,
            });
            let mapped_exit_vec: Vec<Val> = outer_exit_args_vec
                .iter()
                .map(|&v| if v == total_next { total_final } else { v })
                .collect();
            let mapped_exit = ir.push_pool(&mapped_exit_vec)?;
            ir.blocks[outer_pre as usize].term = Term::Jump {
                target: outer_exit,
                args: mapped_exit,
            };

            if outside_uses_total_next {
                let mut pool = std::mem::take(&mut ir.val_pool);
                let subst_total = |v: &mut Val| {
                    if *v == total_next {
                        *v = total_final;
                    }
                };
                for (bi, bb) in ir.blocks.iter_mut().enumerate() {
                    if owned_bbs.contains(&(bi as u32)) {
                        continue;
                    }
                    for ins in &mut bb.insts {
                        rewrite_op_uses_with(&mut ins.op, &mut pool, subst_total);
                        if let Some(r) = ins.res {
                            def_op[r.0 as usize] = Some(ins.op);
                        }
                    }
                    rewrite_term_uses_with(&mut bb.term, &mut pool, &ir.br_tables, subst_total);
                }
                ir.val_pool = pool;
            }
            for &b in &owned_bbs {
                ir.blocks[b as usize].params.clear();
                ir.blocks[b as usize].insts.clear();
                ir.blocks[b as usize].term = Term::Unreachable;
                ir.blocks[b as usize].is_loop_header = false;
            }
        } else {
            // Dynamic bounds: guard `start_px <u end_px` (and `end_px <=u i32::MAX` if unsigned cvt),
            // keeping the exact original scalar loop on the slow path!
            let fast_bb = BlockId(ir.blocks.len() as u32);
            let mut fast_insts: Vec<Inst> = Vec::new();
            let end_v = match end_px {
                EndPx::Val(ev) => ev,
                EndPx::Const(ce) => {
                    let v = push_val(ir, Ty::I32, outer_pre, Some(Op::ConstI32(ce)));
                    ir.blocks[outer_pre as usize].insts.push(Inst {
                        res: Some(v),
                        op: Op::ConstI32(ce),
                    });
                    v
                }
            };
            let mut simd_args_vec = Vec::with_capacity(2 + f32_args.len());
            simd_args_vec.push(start_px);
            simd_args_vec.push(end_v);
            simd_args_vec.extend_from_slice(&f32_args);
            let simd_args = ir.push_pool(&simd_args_vec)?;
            let simd_op = Op::SimdOuterLoop {
                desc_idx,
                args: simd_args,
            };
            let vec_sum = push_val(ir, Ty::I32, fast_bb.0, Some(simd_op));
            let add_op = Op::I32Bin(IntBinOp::Add, init_total, vec_sum);
            let total_final = push_val(ir, Ty::I32, fast_bb.0, Some(add_op));
            fast_insts.push(Inst {
                res: Some(vec_sum),
                op: simd_op,
            });
            fast_insts.push(Inst {
                res: Some(total_final),
                op: add_op,
            });
            let exit_param_opt =
                outside_uses_total_next.then(|| push_val(ir, Ty::I32, outer_exit.0, None));
            let mut mapped_exit_vec: Vec<Val> = outer_exit_args_vec
                .iter()
                .map(|&v| if v == total_next { total_final } else { v })
                .collect();
            if let Some(exit_param) = exit_param_opt {
                touched.insert(outer_exit.0);
                ir.blocks[outer_exit.0 as usize].params.push(exit_param);
                mapped_exit_vec.push(total_final);
                let mut slow_exit_vec = outer_exit_args_vec.clone();
                slow_exit_vec.push(total_next);
                let slow_exit_range = ir.push_pool(&slow_exit_vec)?;
                if let Term::CmpBranch {
                    then_args,
                    else_args,
                    ..
                } = &mut ir.blocks[outer_latch as usize].term
                {
                    if stay_on_then {
                        *else_args = slow_exit_range;
                    } else {
                        *then_args = slow_exit_range;
                    }
                }
                let mut pool = std::mem::take(&mut ir.val_pool);
                let subst_total = |v: &mut Val| {
                    if *v == total_next {
                        *v = exit_param;
                    }
                };
                for (bi, bb) in ir.blocks.iter_mut().enumerate() {
                    if owned_bbs.contains(&(bi as u32)) {
                        continue;
                    }
                    for ins in &mut bb.insts {
                        rewrite_op_uses_with(&mut ins.op, &mut pool, subst_total);
                        if let Some(r) = ins.res {
                            def_op[r.0 as usize] = Some(ins.op);
                        }
                    }
                    rewrite_term_uses_with(&mut bb.term, &mut pool, &ir.br_tables, subst_total);
                }
                ir.val_pool = pool;
            }
            let mapped_exit = ir.push_pool(&mapped_exit_vec)?;
            ir.blocks.push(Block {
                params: Vec::new(),
                insts: fast_insts,
                term: Term::Jump {
                    target: outer_exit,
                    args: mapped_exit,
                },
                is_loop_header: false,
                preds: 1,
            });
            if uses_unsigned_cvt {
                let guard2_bb = BlockId(ir.blocks.len() as u32);
                let slow_args2 = ir.push_pool(&pre_args_vec)?;
                ir.blocks.push(Block {
                    params: Vec::new(),
                    insts: Vec::new(),
                    term: Term::CmpBranch {
                        kind: CmpBranchKind::I32Imm(CmpOp::LeU, i32::MAX),
                        a: end_v,
                        b: end_v,
                        then_bb: fast_bb,
                        then_args: ValRange::EMPTY,
                        else_bb: BlockId(outer_hdr),
                        else_args: slow_args2,
                    },
                    is_loop_header: false,
                    preds: 1,
                });
                ir.blocks[outer_pre as usize].term = Term::CmpBranch {
                    kind: CmpBranchKind::I32(CmpOp::LtU),
                    a: start_px,
                    b: end_v,
                    then_bb: guard2_bb,
                    then_args: ValRange::EMPTY,
                    else_bb: BlockId(outer_hdr),
                    else_args: pre_args,
                };
            } else {
                ir.blocks[outer_pre as usize].term = Term::CmpBranch {
                    kind: CmpBranchKind::I32(CmpOp::LtU),
                    a: start_px,
                    b: end_v,
                    then_bb: fast_bb,
                    then_args: ValRange::EMPTY,
                    else_bb: BlockId(outer_hdr),
                    else_args: pre_args,
                };
            }
        }

        touched.insert(outer_pre);
        for b in owned_bbs {
            touched.insert(b);
        }
        changed = true;
    }

    Ok(changed)
}
