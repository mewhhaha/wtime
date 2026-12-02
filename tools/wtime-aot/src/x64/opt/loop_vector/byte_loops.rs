//! Specialized SSE2/AVX2 byte-sum reduction and 3-tap byte-blur stencil loop vectorizers.

use crate::x64::ir::{
    Block, BlockId, CmpBranchKind, CmpOp, Inst, IntBinOp, IrFunc, LoadKind, Op, StoreKind, Term,
    Ty, Val, ValRange,
};
use crate::x64::module::{MAX_BLOCKS_PER_FN, MAX_IR_VALS_PER_FN, MAX_VAL_POOL_PER_FN, X64Module};

/// Vectorizes bounds-check-free rotated byte-sum reduction loops (`acc += mem.u8[i + off]; i += 1;
/// i <u limit`) using 16-byte SSE2 `psadbw` + `paddq` chunks followed by the original scalar tail
/// loop for the `< 16` remainder. 100% wrap-proof and bit-exact modulo `2^32`.
pub(in crate::x64::opt) fn vectorize_byte_sum_loops(ir: &mut IrFunc, module: &X64Module) -> bool {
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

/// Vectorizes single-block rotated 3-tap `u8` blur/box-filter stencil loops
/// `for iv in start..limit { dst[iv + dst_off] = (src[iv + s0] + src[iv + s0 + 1] + src[iv + s0 + 2]) / d }`
/// (where all 3 loads and the store are already proven `checked: true`, `d in 3..=255` with a single-step
/// 16-bit magic multiplier or power-of-two shift, and `dst` is proven disjoint from `src` across `rem`)
/// into a preheader-guarded `Op::MemByteBlur3Div` (16B/iter AVX2 or 8B/iter SSE4.1) + scalar tail.
pub(in crate::x64::opt) fn vectorize_byte_blur3_loops(ir: &mut IrFunc, module: &X64Module) -> bool {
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
        if loads[0].2 > loads[1].2 {
            loads.swap(0, 1);
        }
        if loads[1].2 > loads[2].2 {
            loads.swap(1, 2);
        }
        if loads[0].2 > loads[1].2 {
            loads.swap(0, 1);
        }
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
        let sort3_vals = |mut a: [Val; 3]| -> [Val; 3] {
            if a[0].0 > a[1].0 {
                a.swap(0, 1);
            }
            if a[1].0 > a[2].0 {
                a.swap(1, 2);
            }
            if a[0].0 > a[1].0 {
                a.swap(0, 1);
            }
            a
        };
        let summed = sort3_vals([first_x, first_y, third_load]);
        let expected = sort3_vals(lvals);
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
