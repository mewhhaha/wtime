//! Loop versioning for bounds-check elimination and branchless merges.

use super::cfg::{remap_op_uses_map, rewrite_op_uses, rewrite_term_uses};
use super::{CfgDom, HashMap, HashSet, Res, fx_map, fx_map_cap, fx_set};
use crate::x64::ir::{
    Block, BlockId, CmpBranchKind, CmpOp, Inst, IntBinOp, IrFunc, Op, StoreKind, Term, Ty, Val,
    ValRange,
};
use crate::x64::module::{
    CompileBudget, MAX_BLOCKS_PER_FN, MAX_IR_VALS_PER_FN, MAX_VAL_POOL_PER_FN, X64Module,
};

/// Static conservative `u32` upper bound for a `Val` (`ConstI32` or unsigned-min `CmpSelect`).
fn static_u32_upper_bound(v: Val, def_op: &[Option<Op>]) -> Option<u32> {
    let mut best: Option<u32> = None;
    let op = def_op.get(v.0 as usize).copied().flatten()?;
    match op {
        Op::ConstI32(c) => best = Some(c as u32),
        Op::CmpSelect {
            kind, a, tv, fv, ..
        } => {
            let tv_c = def_op
                .get(tv.0 as usize)
                .copied()
                .flatten()
                .and_then(|o| match o {
                    Op::ConstI32(c) => Some(c as u32),
                    _ => None,
                });
            let fv_c = def_op
                .get(fv.0 as usize)
                .copied()
                .flatten()
                .and_then(|o| match o {
                    Op::ConstI32(c) => Some(c as u32),
                    _ => None,
                });
            let tv_b = match kind {
                CmpBranchKind::I32Imm(CmpOp::LtU, imm) if tv == a => {
                    Some((imm as u32).saturating_sub(1))
                }
                CmpBranchKind::I32Imm(CmpOp::LeU, imm) if tv == a => Some(imm as u32),
                _ => tv_c,
            };
            let fv_b = match kind {
                CmpBranchKind::I32Imm(CmpOp::GeU, imm) if fv == a => {
                    Some((imm as u32).saturating_sub(1))
                }
                CmpBranchKind::I32Imm(CmpOp::GtU, imm) if fv == a => Some(imm as u32),
                _ => fv_c,
            };
            if let (Some(bt), Some(bf)) = (tv_b, fv_b) {
                best = Some(bt.max(bf));
            }
        }
        _ => {}
    }
    best
}

/// Versions & if-converts 2-pointer merge loops (e.g. `while i < mid && j < hi { if a <= b { dst[k] = a; i += 1 } else { dst[k] = b; j += 1 }; k += 1 }`)
/// where each arm contains a redundant Rust/slice bounds check on `k` (proven unreachable by the
/// inductive linear invariant `k + mid == i + j` whenever `i_init == k_init < mid == j_init < hi <= U`)
/// plus an identical-address GP `Op::Store`.
///
/// Emits a self-contained preheader guard `i_init <u mid && j_init <u hi` routing normal runs into a
/// 2-block branchless `CmpSelect` + single `Op::Store` fast loop while preserving the original loop
/// untouched as the exact slow fallback for any wrapping/out-of-range inputs.
pub(super) fn if_convert_two_ptr_merge_loops(ir: &mut IrFunc, dom: &CfgDom) -> bool {
    let orig_blocks = ir.blocks.len();
    if orig_blocks < 5 || orig_blocks + 4 > MAX_BLOCKS_PER_FN {
        return false;
    }
    let is_pure_merge_op = |op: &Op| -> bool {
        matches!(
            *op,
            Op::ConstI32(_)
                | Op::ConstI64(_)
                | Op::I32Eqz(_)
                | Op::I64Eqz(_)
                | Op::I32WrapI64(_)
                | Op::I64ExtendI32S(_)
                | Op::I64ExtendI32U(_)
                | Op::I32BinImm(
                    IntBinOp::Add
                        | IntBinOp::Sub
                        | IntBinOp::And
                        | IntBinOp::Or
                        | IntBinOp::Xor
                        | IntBinOp::Shl
                        | IntBinOp::ShrS
                        | IntBinOp::ShrU,
                    _,
                    _
                )
                | Op::I64BinImm(
                    IntBinOp::Add
                        | IntBinOp::Sub
                        | IntBinOp::And
                        | IntBinOp::Or
                        | IntBinOp::Xor
                        | IntBinOp::Shl
                        | IntBinOp::ShrS
                        | IntBinOp::ShrU,
                    _,
                    _
                )
                | Op::I32Bin(
                    IntBinOp::Add
                        | IntBinOp::Sub
                        | IntBinOp::And
                        | IntBinOp::Or
                        | IntBinOp::Xor
                        | IntBinOp::Shl
                        | IntBinOp::ShrS
                        | IntBinOp::ShrU,
                    _,
                    _
                )
                | Op::I64Bin(
                    IntBinOp::Add
                        | IntBinOp::Sub
                        | IntBinOp::And
                        | IntBinOp::Or
                        | IntBinOp::Xor
                        | IntBinOp::Shl
                        | IntBinOp::ShrS
                        | IntBinOp::ShrU,
                    _,
                    _
                )
        )
    };

    let n_vals = ir.val_tys.len();
    let mut def_op: Vec<Option<Op>> = vec![None; n_vals];
    let mut def_block: Vec<u32> = vec![u32::MAX; n_vals];
    for (bi, bb) in ir.blocks.iter().enumerate() {
        for &p in &bb.params {
            def_block[p.0 as usize] = bi as u32;
        }
        for ins in &bb.insts {
            if let Some(r) = ins.res {
                def_op[r.0 as usize] = Some(ins.op);
                def_block[r.0 as usize] = bi as u32;
            }
            if let Op::Call { rets, .. } | Op::CallIndirect { rets, .. } = ins.op {
                for &rv in ir.pool_slice(rets) {
                    def_block[rv.0 as usize] = bi as u32;
                }
            }
        }
    }

    // Exact incoming edge counts per block.
    let mut edge_in = vec![0u32; orig_blocks];
    for bb in &ir.blocks {
        match bb.term {
            Term::Jump { target, .. } => edge_in[target.0 as usize] += 1,
            Term::BranchIf {
                then_bb, else_bb, ..
            }
            | Term::CmpBranch {
                then_bb, else_bb, ..
            } => {
                edge_in[then_bb.0 as usize] += 1;
                edge_in[else_bb.0 as usize] += 1;
            }
            Term::BrTable { table_idx, .. } => {
                for &(t, _) in &ir.br_tables[table_idx as usize].unique_edges {
                    edge_in[t.0 as usize] += 1;
                }
            }
            Term::CallCatch {
                ok_bb, catch_bb, ..
            }
            | Term::CallIndirectCatch {
                ok_bb, catch_bb, ..
            } => {
                edge_in[ok_bb.0 as usize] += 1;
                edge_in[catch_bb.0 as usize] += 1;
            }
            Term::Return { .. }
            | Term::ReturnCall { .. }
            | Term::ReturnCallIndirect { .. }
            | Term::ThrowActive
            | Term::Unreachable => {}
        }
    }

    struct MergeArm {
        guard_bb: Option<u32>,
        guard_check: Option<(Val, u32)>, // (checked_val, max_allowed_inclusive)
        store_bb: u32,
        store_idx: usize,
        store_kind: StoreKind,
        store_addr: Val,
        store_off: u64,
        store_val: Val,
        store_checked: bool,
        tail_bb: u32,
        tail_args: ValRange,
    }

    let match_arm = |arm_id: u32, ir: &IrFunc, edge_in: &[u32]| -> Option<MergeArm> {
        let ai = arm_id as usize;
        if ai == 0 || edge_in[ai] != 1 || !ir.blocks[ai].params.is_empty() {
            return None;
        }
        let (guard_bb, guard_check, store_bb) = if ir.blocks[ai].insts.is_empty()
            && let Term::CmpBranch {
                kind: CmpBranchKind::I32Imm(cop, imm),
                a: g_val,
                then_bb,
                then_args,
                else_bb,
                else_args,
                ..
            } = ir.blocks[ai].term
            && then_bb != else_bb
        {
            let ku = imm as u32;
            match cop {
                CmpOp::GtU if else_args.len == 0 => (Some(arm_id), Some((g_val, ku)), else_bb.0),
                CmpOp::GeU if ku > 0 && else_args.len == 0 => {
                    (Some(arm_id), Some((g_val, ku - 1)), else_bb.0)
                }
                CmpOp::LeU if then_args.len == 0 => (Some(arm_id), Some((g_val, ku)), then_bb.0),
                CmpOp::LtU if ku > 0 && then_args.len == 0 => {
                    (Some(arm_id), Some((g_val, ku - 1)), then_bb.0)
                }
                _ => return None,
            }
        } else {
            (None, None, arm_id)
        };
        let si = store_bb as usize;
        if si == 0 || edge_in[si] != 1 || !ir.blocks[si].params.is_empty() {
            return None;
        }
        let sbb = &ir.blocks[si];
        if sbb.insts.len() > 3 {
            return None;
        }
        let Term::Jump {
            target: tail_bb,
            args: tail_args,
        } = sbb.term
        else {
            return None;
        };
        let mut store_found: Option<(usize, StoreKind, Val, u64, Val, bool)> = None;
        for (pos, ins) in sbb.insts.iter().enumerate() {
            match ins.op {
                Op::Store {
                    kind: kind @ (StoreKind::I8 | StoreKind::I16 | StoreKind::I32 | StoreKind::I64),
                    addr,
                    offset,
                    val,
                    checked,
                } if store_found.is_none() => {
                    store_found = Some((pos, kind, addr, offset, val, checked));
                }
                ref op if is_pure_merge_op(op) => {}
                _ => return None,
            }
        }
        let (store_idx, store_kind, store_addr, store_off, store_val, store_checked) = store_found?;
        Some(MergeArm {
            guard_bb,
            guard_check,
            store_bb,
            store_idx,
            store_kind,
            store_addr,
            store_off,
            store_val,
            store_checked,
            tail_bb: tail_bb.0,
            tail_args,
        })
    };

    let extract_strict_ltu =
        |bb: &Block, want_target: u32| -> Option<(Val, Val, bool, BlockId, ValRange)> {
            let Term::CmpBranch {
                kind: CmpBranchKind::I32(cop),
                a,
                b,
                then_bb,
                then_args,
                else_bb,
                else_args,
            } = bb.term
            else {
                return None;
            };
            if then_bb == else_bb {
                return None;
            }
            if then_bb.0 == want_target {
                match cop {
                    CmpOp::LtU => Some((a, b, true, else_bb, else_args)),
                    CmpOp::GtU => Some((b, a, true, else_bb, else_args)),
                    _ => None,
                }
            } else if else_bb.0 == want_target {
                match cop {
                    CmpOp::GeU => Some((a, b, false, then_bb, then_args)),
                    CmpOp::LeU => Some((b, a, false, then_bb, then_args)),
                    _ => None,
                }
            } else {
                None
            }
        };

    let mut changed = false;
    let mut touched = vec![false; orig_blocks];
    for hdr_usize in 1..orig_blocks {
        if touched[hdr_usize] || !ir.blocks[hdr_usize].is_loop_header {
            continue;
        }
        let hdr = hdr_usize as u32;
        if ir.blocks[hdr_usize].params.len() < 3
            || ir.blocks[hdr_usize].insts.len() > 16
            || ir.blocks[hdr_usize].insts.iter().any(|ins| {
                matches!(
                    ins.op,
                    Op::Call { .. }
                        | Op::CallIndirect { .. }
                        | Op::ExnAlloc { .. }
                        | Op::SlpWideChain { .. }
                        | Op::SimdOuterLoop { .. }
                ) || ins.op.is_gc_op()
            })
        {
            continue;
        }
        if ir.blocks.len() + 4 > MAX_BLOCKS_PER_FN {
            break;
        }
        let preds = dom.preds(hdr);
        if preds.len() != 2 {
            continue;
        }
        let (pre, raw_back) = if !dom.dominates(hdr, preds[0]) && dom.dominates(hdr, preds[1]) {
            (preds[0], preds[1])
        } else if !dom.dominates(hdr, preds[1]) && dom.dominates(hdr, preds[0]) {
            (preds[1], preds[0])
        } else {
            continue;
        };
        // `raw_back` is either `tail2` directly, or an empty single-predecessor backedge latch
        // (`tail2 -> raw_back [Jump(hdr, be_args)] -> hdr`).
        let (tail2, opt_latch, tail2_target, latch_be_args) =
            if ir.blocks[raw_back as usize].params.is_empty()
                && ir.blocks[raw_back as usize].insts.is_empty()
                && dom.preds(raw_back).len() == 1
                && let Term::Jump { target, args } = ir.blocks[raw_back as usize].term
                && target.0 == hdr
            {
                let t2 = dom.preds(raw_back)[0];
                if t2 == hdr || t2 == raw_back {
                    continue;
                }
                (t2, Some(raw_back), raw_back, Some(args))
            } else {
                (raw_back, None, hdr, None)
            };
        // Preheader must pass exactly one edge to `hdr`.
        let init_args = match ir.blocks[pre as usize].term {
            Term::Jump { target, args } if target.0 == hdr => args,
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
            } if then_bb != else_bb => {
                if then_bb.0 == hdr {
                    then_args
                } else if else_bb.0 == hdr {
                    else_args
                } else {
                    continue;
                }
            }
            _ => continue,
        };
        let Term::CmpBranch {
            kind:
                cmp_kind @ (CmpBranchKind::I32(_)
                | CmpBranchKind::I32Imm(..)
                | CmpBranchKind::I64(_)
                | CmpBranchKind::I64Imm(..)),
            a: cmp_a,
            b: cmp_b,
            then_bb: arm_t_bb,
            then_args: ta0,
            else_bb: arm_e_bb,
            else_args: ea0,
        } = ir.blocks[hdr_usize].term
        else {
            continue;
        };
        if ta0.len != 0 || ea0.len != 0 || arm_t_bb == arm_e_bb {
            continue;
        }
        let Some(arm_t) = match_arm(arm_t_bb.0, ir, &edge_in) else {
            continue;
        };
        let Some(arm_e) = match_arm(arm_e_bb.0, ir, &edge_in) else {
            continue;
        };
        if arm_t.guard_bb.is_none() && arm_e.guard_bb.is_none() {
            continue;
        }
        if arm_t.tail_bb != arm_e.tail_bb
            || arm_t.store_kind != arm_e.store_kind
            || arm_t.store_addr != arm_e.store_addr
            || arm_t.store_off != arm_e.store_off
            || arm_t.store_checked != arm_e.store_checked
            || !ir.val_tys[arm_t.store_val.0 as usize].is_gp()
            || ir.val_tys[arm_t.store_val.0 as usize] != ir.val_tys[arm_e.store_val.0 as usize]
            || def_block[arm_t.store_addr.0 as usize] == arm_t.store_bb
            || def_block[arm_t.store_addr.0 as usize] == arm_e.store_bb
        {
            continue;
        }
        let tail1 = arm_t.tail_bb;
        if (pre as usize) < orig_blocks && touched[pre as usize]
            || (tail1 as usize) < orig_blocks && touched[tail1 as usize]
            || (tail2 as usize) < orig_blocks && touched[tail2 as usize]
        {
            continue;
        }
        if tail1 == hdr
            || tail1 == tail2
            || dom.preds(tail1).len() != 2
            || dom.preds(tail2) != [tail1]
        {
            continue;
        }
        if !ir.blocks[tail2 as usize].params.is_empty()
            || ir.blocks[tail1 as usize].insts.len() > 6
            || ir.blocks[tail2 as usize].insts.len() > 6
            || !ir.blocks[tail1 as usize]
                .insts
                .iter()
                .all(|ins| is_pure_merge_op(&ins.op))
            || !ir.blocks[tail2 as usize]
                .insts
                .iter()
                .all(|ins| is_pure_merge_op(&ins.op))
        {
            continue;
        }
        let Some((v1, lim1, t1_stay_on_then, raw_exit1, raw_exit1_args)) =
            extract_strict_ltu(&ir.blocks[tail1 as usize], tail2)
        else {
            continue;
        };
        let Some((v2, lim2, t2_stay_on_then, raw_exit2, raw_exit2_args)) =
            extract_strict_ltu(&ir.blocks[tail2 as usize], tail2_target)
        else {
            continue;
        };
        let t1_stay_args = match ir.blocks[tail1 as usize].term {
            Term::CmpBranch {
                then_args,
                else_args,
                ..
            } => {
                if t1_stay_on_then {
                    then_args
                } else {
                    else_args
                }
            }
            _ => unreachable!(),
        };
        if t1_stay_args.len != 0 {
            continue;
        }
        let t2_stay_args = match ir.blocks[tail2 as usize].term {
            Term::CmpBranch {
                then_args,
                else_args,
                ..
            } => {
                if t2_stay_on_then {
                    then_args
                } else {
                    else_args
                }
            }
            _ => unreachable!(),
        };
        let be_args = if let Some(lba) = latch_be_args {
            if t2_stay_args.len != 0 {
                continue;
            }
            lba
        } else {
            t2_stay_args
        };

        // Collect all loop-internal blocks.
        let mut loop_blocks: Vec<u32> = vec![hdr, arm_t.store_bb, arm_e.store_bb, tail1, tail2];
        if let Some(gb) = arm_t.guard_bb {
            loop_blocks.push(gb);
        }
        if let Some(gb) = arm_e.guard_bb {
            loop_blocks.push(gb);
        }
        if let Some(lb) = opt_latch {
            loop_blocks.push(lb);
        }
        // Limits `lim1` and `lim2` must strictly dominate `hdr` (loop-invariant).
        if loop_blocks.contains(&def_block[lim1.0 as usize])
            || loop_blocks.contains(&def_block[lim2.0 as usize])
            || !dom.dominates(def_block[lim1.0 as usize], hdr)
            || !dom.dominates(def_block[lim2.0 as usize], hdr)
        {
            continue;
        }

        // Match `(v1, lim1)` and `(v2, lim2)` to two distinct `hdr.params` (`p1_pos`, `p2_pos`).
        let hdr_params = &ir.blocks[hdr_usize].params;
        let be_slice = ir.pool_slice(be_args);
        let init_slice = ir.pool_slice(init_args);
        let Some(p1_pos) = be_slice.iter().position(|&v| v == v1) else {
            continue;
        };
        let Some(p2_pos) = be_slice.iter().position(|&v| v == v2) else {
            continue;
        };
        if p1_pos == p2_pos {
            continue;
        }
        let p1 = hdr_params[p1_pos];
        let p2 = hdr_params[p2_pos];
        if ir.val_tys[p1.0 as usize] != Ty::I32 || ir.val_tys[p2.0 as usize] != Ty::I32 {
            continue;
        }
        // `v1` and `v2` must be `tail1.params` updated exclusively as `(p1+1, p2)` on one arm
        // and `(p1, p2+1)` on the other arm.
        let tail1_params = &ir.blocks[tail1 as usize].params;
        let Some(tp1) = tail1_params.iter().position(|&v| v == v1) else {
            continue;
        };
        let Some(tp2) = tail1_params.iter().position(|&v| v == v2) else {
            continue;
        };
        let ta_slice = ir.pool_slice(arm_t.tail_args);
        let ea_slice = ir.pool_slice(arm_e.tail_args);
        if ta_slice.len() != tail1_params.len() || ea_slice.len() != tail1_params.len() {
            continue;
        }
        let is_inc1 = |v: Val, base: Val| -> bool {
            matches!(
                def_op[v.0 as usize],
                Some(Op::I32BinImm(IntBinOp::Add, a, 1)) if a == base
            )
        };
        let arm_update_ok = (is_inc1(ta_slice[tp1], p1)
            && ta_slice[tp2] == p2
            && ea_slice[tp1] == p1
            && is_inc1(ea_slice[tp2], p2))
            || (ta_slice[tp1] == p1
                && is_inc1(ta_slice[tp2], p2)
                && is_inc1(ea_slice[tp1], p1)
                && ea_slice[tp2] == p2);
        if !arm_update_ok {
            continue;
        }
        // All differing `tail1` params must be GP with matching types.
        if !ta_slice.iter().zip(ea_slice.iter()).all(|(&tv, &ev)| {
            tv == ev
                || (ir.val_tys[tv.0 as usize].is_gp()
                    && ir.val_tys[tv.0 as usize] == ir.val_tys[ev.0 as usize])
        }) {
            continue;
        }

        // Find `pk` (`pk_pos`): `be[pk_pos] == pk + 1`, with either:
        //   `(init[pk_pos] == init[p1_pos] && init[p2_pos] == lim1)` -> `(pi, pj, lim_i, lim_j) = (p1, p2, lim1, lim2)`
        //   or symmetric `(p2, p1, lim2, lim1)`.
        let mut merge_k_match: Option<(usize, Val, Val, Val, Val, Val)> = None;
        for pk_pos in 0..hdr_params.len() {
            if pk_pos == p1_pos || pk_pos == p2_pos {
                continue;
            }
            let pk = hdr_params[pk_pos];
            if ir.val_tys[pk.0 as usize] != Ty::I32 || !is_inc1(be_slice[pk_pos], pk) {
                continue;
            }
            if init_slice[pk_pos] == init_slice[p1_pos] && init_slice[p2_pos] == lim1 {
                merge_k_match = Some((
                    pk_pos,
                    pk,
                    init_slice[p1_pos],
                    lim1,
                    init_slice[p2_pos],
                    lim2,
                ));
                break;
            }
            if init_slice[pk_pos] == init_slice[p2_pos] && init_slice[p1_pos] == lim2 {
                merge_k_match = Some((
                    pk_pos,
                    pk,
                    init_slice[p2_pos],
                    lim2,
                    init_slice[p1_pos],
                    lim1,
                ));
                break;
            }
        }
        let Some((_pk_pos, pk, pi_init, lim_i, pj_init, lim_j)) = merge_k_match else {
            continue;
        };
        let Some(u_bound) = static_u32_upper_bound(lim_j, &def_op) else {
            continue;
        };
        if u_bound < 2 {
            continue;
        }
        let max_k = u_bound - 2;
        let guard_ok = |gc: Option<(Val, u32)>| -> bool {
            match gc {
                None => true,
                Some((gv, max_allowed)) => gv == pk && max_k <= max_allowed,
            }
        };
        if !guard_ok(arm_t.guard_check) || !guard_ok(arm_e.guard_check) {
            continue;
        }

        // Resolve empty single-predecessor `Term::Jump` exit trampolines so `fast_hdr` / `fast_tail2`
        // can jump directly to the real post-loop merge block without breaking SSA dominance.
        let mut resolved_tramps: Vec<u32> = Vec::new();
        let mut resolve_exit = |raw_bb: BlockId, raw_args: ValRange| -> (BlockId, Vec<Val>) {
            let ri = raw_bb.0 as usize;
            if raw_args.len == 0
                && !loop_blocks.contains(&raw_bb.0)
                && ri < edge_in.len()
                && edge_in[ri] == 1
                && ir.blocks[ri].params.is_empty()
                && ir.blocks[ri].insts.is_empty()
                && let Term::Jump { target, args } = ir.blocks[ri].term
            {
                resolved_tramps.push(raw_bb.0);
                (target, ir.pool_slice(args).to_vec())
            } else {
                (raw_bb, ir.pool_slice(raw_args).to_vec())
            }
        };
        let (real_exit1, exit1_args_orig) = resolve_exit(raw_exit1, raw_exit1_args);
        let (real_exit2, exit2_args_orig) = resolve_exit(raw_exit2, raw_exit2_args);

        // Verify NO block outside `loop_blocks ∪ resolved_tramps` (except cold trap blocks strictly
        // dominated by a single-pred guard block inside the untouched slow loop, which remain
        // exclusively dominated by `hdr -> guard_bb`) directly uses any `Val` defined inside
        // `loop_blocks` (preserving strict SSA dominance across both fast and slow paths).
        let mut has_direct_outside_use = false;
        for (bi, bb) in ir.blocks.iter().enumerate() {
            let b32 = bi as u32;
            if loop_blocks.contains(&b32) || resolved_tramps.contains(&b32) {
                continue;
            }
            if arm_t.guard_bb.is_some_and(|gb| dom.dominates(gb, b32))
                || arm_e.guard_bb.is_some_and(|gb| dom.dominates(gb, b32))
            {
                continue;
            }
            for ins in &bb.insts {
                ins.op.for_each_use(&ir.val_pool, |v| {
                    let db = def_block.get(v.0 as usize).copied().unwrap_or(u32::MAX);
                    if loop_blocks.contains(&db) {
                        has_direct_outside_use = true;
                    }
                });
            }
            bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                let db = def_block.get(v.0 as usize).copied().unwrap_or(u32::MAX);
                if loop_blocks.contains(&db) {
                    has_direct_outside_use = true;
                }
            });
            if has_direct_outside_use {
                break;
            }
        }
        if has_direct_outside_use {
            continue;
        }

        // Budget check before mutating IR.
        let est_vals = hdr_params.len()
            + ir.blocks[hdr_usize].insts.len()
            + ir.blocks[arm_t.store_bb as usize].insts.len()
            + ir.blocks[arm_e.store_bb as usize].insts.len()
            + tail1_params.len()
            + 2
            + ir.blocks[tail1 as usize].insts.len()
            + ir.blocks[tail2 as usize].insts.len();
        if ir.val_tys.len() + est_vals > MAX_IR_VALS_PER_FN
            || ir.val_pool.len()
                + init_slice.len() * 3
                + be_slice.len()
                + exit1_args_orig.len()
                + exit2_args_orig.len()
                > MAX_VAL_POOL_PER_FN
        {
            continue;
        }

        // ---- Build 2-block branchless fast merge loop + 2-block preheader guard ----
        let init_vec = init_slice.to_vec();
        let be_vec = be_slice.to_vec();
        let ta_vec = ta_slice.to_vec();
        let ea_vec = ea_slice.to_vec();
        let hdr_params_orig = hdr_params.clone();
        let tail1_params_orig = tail1_params.clone();
        let hdr_insts_orig = ir.blocks[hdr_usize].insts.clone();
        let arm_t_insts_orig = ir.blocks[arm_t.store_bb as usize].insts.clone();
        let arm_e_insts_orig = ir.blocks[arm_e.store_bb as usize].insts.clone();
        let tail1_insts_orig = ir.blocks[tail1 as usize].insts.clone();
        let tail2_insts_orig = ir.blocks[tail2 as usize].insts.clone();
        let tail1_term_orig = ir.blocks[tail1 as usize].term;

        let mut vmap: HashMap<Val, Val> = fx_map_cap(est_vals);
        let mut fast_hdr_params = Vec::with_capacity(hdr_params_orig.len());
        for &hp in &hdr_params_orig {
            let np = ir.push_val(ir.val_tys[hp.0 as usize]);
            vmap.insert(hp, np);
            fast_hdr_params.push(np);
        }

        let mut fast_hdr_insts: Vec<Inst> = Vec::with_capacity(est_vals);
        // 1. Cloned `hdr` body (e.g. `src[i]` and `src[j]` loads).
        for mut ins in hdr_insts_orig {
            remap_op_uses_map(&mut ins.op, &vmap);
            if let Some(old_r) = ins.res {
                let nr = ir.push_val(ir.val_tys[old_r.0 as usize]);
                vmap.insert(old_r, nr);
                ins.res = Some(nr);
            }
            fast_hdr_insts.push(ins);
        }
        // 2. Cloned pure non-store instructions from both arms (e.g. `i+1` and `j+1`).
        for (idx, mut ins) in arm_t_insts_orig.into_iter().enumerate() {
            if idx == arm_t.store_idx {
                continue;
            }
            remap_op_uses_map(&mut ins.op, &vmap);
            if let Some(old_r) = ins.res {
                let nr = ir.push_val(ir.val_tys[old_r.0 as usize]);
                vmap.insert(old_r, nr);
                ins.res = Some(nr);
            }
            fast_hdr_insts.push(ins);
        }
        for (idx, mut ins) in arm_e_insts_orig.into_iter().enumerate() {
            if idx == arm_e.store_idx {
                continue;
            }
            remap_op_uses_map(&mut ins.op, &vmap);
            if let Some(old_r) = ins.res {
                let nr = ir.push_val(ir.val_tys[old_r.0 as usize]);
                vmap.insert(old_r, nr);
                ins.res = Some(nr);
            }
            fast_hdr_insts.push(ins);
        }

        // 3. Emit ALL `CmpSelect` instructions back-to-back (store value + `tail1` params)
        //    so x64 `live_flags` reuses ONE `cmp` across all `cmov`s!
        let cmp_a_f = vmap.get(&cmp_a).copied().unwrap_or(cmp_a);
        let cmp_b_f = vmap.get(&cmp_b).copied().unwrap_or(cmp_b);
        let st_val_t = vmap
            .get(&arm_t.store_val)
            .copied()
            .unwrap_or(arm_t.store_val);
        let st_val_e = vmap
            .get(&arm_e.store_val)
            .copied()
            .unwrap_or(arm_e.store_val);
        let store_val_sel = if st_val_t == st_val_e {
            st_val_t
        } else {
            let sv = ir.push_val(ir.val_tys[st_val_t.0 as usize]);
            fast_hdr_insts.push(Inst {
                res: Some(sv),
                op: Op::CmpSelect {
                    kind: cmp_kind,
                    a: cmp_a_f,
                    b: cmp_b_f,
                    tv: st_val_t,
                    fv: st_val_e,
                },
            });
            sv
        };
        for (pi_t, &tp) in tail1_params_orig.iter().enumerate() {
            let tv = vmap.get(&ta_vec[pi_t]).copied().unwrap_or(ta_vec[pi_t]);
            let ev = vmap.get(&ea_vec[pi_t]).copied().unwrap_or(ea_vec[pi_t]);
            let sel = if tv == ev {
                tv
            } else {
                let sv = ir.push_val(ir.val_tys[tv.0 as usize]);
                fast_hdr_insts.push(Inst {
                    res: Some(sv),
                    op: Op::CmpSelect {
                        kind: cmp_kind,
                        a: cmp_a_f,
                        b: cmp_b_f,
                        tv,
                        fv: ev,
                    },
                });
                sv
            };
            vmap.insert(tp, sel);
        }
        // 4. Single merged `Op::Store`.
        let store_addr_f = vmap
            .get(&arm_t.store_addr)
            .copied()
            .unwrap_or(arm_t.store_addr);
        fast_hdr_insts.push(Inst {
            res: None,
            op: Op::Store {
                kind: arm_t.store_kind,
                addr: store_addr_f,
                offset: arm_t.store_off,
                val: store_val_sel,
                checked: arm_t.store_checked,
            },
        });
        // 5. Cloned `tail1` pure ops (e.g. `k1 = k + 1`).
        for mut ins in tail1_insts_orig {
            remap_op_uses_map(&mut ins.op, &vmap);
            if let Some(old_r) = ins.res {
                let nr = ir.push_val(ir.val_tys[old_r.0 as usize]);
                vmap.insert(old_r, nr);
                ins.res = Some(nr);
            }
            fast_hdr_insts.push(ins);
        }
        // 6. Cloned `tail2` pure ops (e.g. `dst_ptr1 = dst_ptr + 4`).
        let mut fast_tail2_insts: Vec<Inst> = Vec::with_capacity(tail2_insts_orig.len());
        for mut ins in tail2_insts_orig {
            remap_op_uses_map(&mut ins.op, &vmap);
            if let Some(old_r) = ins.res {
                let nr = ir.push_val(ir.val_tys[old_r.0 as usize]);
                vmap.insert(old_r, nr);
                ins.res = Some(nr);
            }
            fast_tail2_insts.push(ins);
        }

        // Push all new `val_pool` ranges cleanly.
        let empty_r = ValRange { start: 0, len: 0 };
        let Ok(fast_init_r) = ir.push_pool(&init_vec) else {
            continue;
        };
        let Ok(slow_init_r1) = ir.push_pool(&init_vec) else {
            continue;
        };
        let Ok(slow_init_r2) = ir.push_pool(&init_vec) else {
            continue;
        };
        let fast_be_vec: Vec<Val> = be_vec
            .iter()
            .map(|v| vmap.get(v).copied().unwrap_or(*v))
            .collect();
        let Ok(fast_be_r) = ir.push_pool(&fast_be_vec) else {
            continue;
        };
        let fast_exit1_vec: Vec<Val> = exit1_args_orig
            .iter()
            .map(|v| vmap.get(v).copied().unwrap_or(*v))
            .collect();
        let Ok(fast_exit1_r) = ir.push_pool(&fast_exit1_vec) else {
            continue;
        };
        let fast_exit2_vec: Vec<Val> = exit2_args_orig
            .iter()
            .map(|v| vmap.get(v).copied().unwrap_or(*v))
            .collect();
        let Ok(fast_exit2_r) = ir.push_pool(&fast_exit2_vec) else {
            continue;
        };

        let guard1_id = BlockId(ir.blocks.len() as u32);
        let guard2_id = BlockId(ir.blocks.len() as u32 + 1);
        let fast_hdr_id = BlockId(ir.blocks.len() as u32 + 2);
        let fast_tail2_id = BlockId(ir.blocks.len() as u32 + 3);

        let Term::CmpBranch {
            kind: t1_kind,
            a: t1_a,
            b: t1_b,
            ..
        } = tail1_term_orig
        else {
            unreachable!();
        };
        let t1_af = vmap.get(&t1_a).copied().unwrap_or(t1_a);
        let t1_bf = vmap.get(&t1_b).copied().unwrap_or(t1_b);
        let fast_hdr_term = if t1_stay_on_then {
            Term::CmpBranch {
                kind: t1_kind,
                a: t1_af,
                b: t1_bf,
                then_bb: fast_tail2_id,
                then_args: empty_r,
                else_bb: real_exit1,
                else_args: fast_exit1_r,
            }
        } else {
            Term::CmpBranch {
                kind: t1_kind,
                a: t1_af,
                b: t1_bf,
                then_bb: real_exit1,
                then_args: fast_exit1_r,
                else_bb: fast_tail2_id,
                else_args: empty_r,
            }
        };

        // Normalize `fast_tail2` to put the hot loop backedge (`v2 <u lim2`) on `then_bb` so
        // x64 lowering emits a single macro-fused `cmp + jb fast_hdr` with no trailing `jmp`.
        let v2_f = vmap.get(&v2).copied().unwrap_or(v2);
        let lim2_f = vmap.get(&lim2).copied().unwrap_or(lim2);
        let fast_tail2_term = Term::CmpBranch {
            kind: CmpBranchKind::I32(CmpOp::LtU),
            a: v2_f,
            b: lim2_f,
            then_bb: fast_hdr_id,
            then_args: fast_be_r,
            else_bb: real_exit2,
            else_args: fast_exit2_r,
        };

        ir.blocks.push(Block {
            params: Vec::new(),
            insts: Vec::new(),
            term: Term::CmpBranch {
                kind: CmpBranchKind::I32(CmpOp::LtU),
                a: pi_init,
                b: lim_i,
                then_bb: guard2_id,
                then_args: empty_r,
                else_bb: BlockId(hdr),
                else_args: slow_init_r1,
            },
            preds: 1,
            is_loop_header: false,
        });
        ir.blocks.push(Block {
            params: Vec::new(),
            insts: Vec::new(),
            term: Term::CmpBranch {
                kind: CmpBranchKind::I32(CmpOp::LtU),
                a: pj_init,
                b: lim_j,
                then_bb: fast_hdr_id,
                then_args: fast_init_r,
                else_bb: BlockId(hdr),
                else_args: slow_init_r2,
            },
            preds: 1,
            is_loop_header: false,
        });
        ir.blocks.push(Block {
            params: fast_hdr_params,
            insts: fast_hdr_insts,
            term: fast_hdr_term,
            preds: 2,
            is_loop_header: true,
        });
        ir.blocks.push(Block {
            params: Vec::new(),
            insts: fast_tail2_insts,
            term: fast_tail2_term,
            preds: 1,
            is_loop_header: false,
        });

        // Redirect `pre`'s edge targeting `hdr` to `guard1_id`.
        match &mut ir.blocks[pre as usize].term {
            Term::Jump { target, args } if target.0 == hdr => {
                *target = guard1_id;
                *args = empty_r;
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
                if then_bb.0 == hdr {
                    *then_bb = guard1_id;
                    *then_args = empty_r;
                } else if else_bb.0 == hdr {
                    *else_bb = guard1_id;
                    *else_args = empty_r;
                }
            }
            _ => unreachable!(),
        }

        if (pre as usize) < orig_blocks {
            touched[pre as usize] = true;
        }
        for &lb in &loop_blocks {
            if (lb as usize) < orig_blocks {
                touched[lb as usize] = true;
            }
        }
        changed = true;
    }
    changed
}

#[derive(Clone, Copy, Debug)]
enum LoopBound {
    /// Known exact unsigned 32-bit constant `c` (`0 <= c <= u32::MAX`).
    Const(u64),
    /// Proven `0 <= v <= ((limit - 1) << shift) + add` with no 32-bit wrap along its
    /// derivation whenever `((limit - 1) << shift) + add <= u32::MAX` (and `limit >= 1`).
    ScaleAdd { shift: u32, add: u64 },
}

fn join_loop_bounds(a: LoopBound, b: LoopBound) -> LoopBound {
    match (a, b) {
        (LoopBound::Const(c1), LoopBound::Const(c2)) => LoopBound::Const(c1.max(c2)),
        (LoopBound::Const(c), LoopBound::ScaleAdd { shift, add })
        | (LoopBound::ScaleAdd { shift, add }, LoopBound::Const(c)) => LoopBound::ScaleAdd {
            shift,
            add: add.max(c),
        },
        (
            LoopBound::ScaleAdd { shift: s1, add: a1 },
            LoopBound::ScaleAdd { shift: s2, add: a2 },
        ) => LoopBound::ScaleAdd {
            shift: s1.max(s2),
            add: a1.max(a2),
        },
    }
}

/// Computes the tightest `max_safe_limit: u32` such that for every `1 <= limit <= max_safe_limit`,
/// `addr` neither wraps 32-bit along its derivation nor exceeds `mem_min_bytes` with `end_off`.
fn max_safe_limit_for_bound(bound: LoopBound, end_off: u64, mem_min_bytes: u64) -> Option<u32> {
    match bound {
        LoopBound::Const(c) => {
            let need = u128::from(c) + u128::from(end_off);
            (need <= u128::from(mem_min_bytes)).then_some(u32::MAX)
        }
        LoopBound::ScaleAdd { shift, add } => {
            if add > u64::from(u32::MAX) {
                return None;
            }
            let base_need = u128::from(add) + u128::from(end_off);
            if base_need > u128::from(mem_min_bytes) {
                return None;
            }
            let max_lm1_wrap = (u64::from(u32::MAX) - add) >> shift;
            let max_lm1_mem = ((u128::from(mem_min_bytes) - base_need) >> shift) as u64;
            let max_lm1 = max_lm1_wrap.min(max_lm1_mem);
            let max_limit = max_lm1.saturating_add(1).min(u64::from(u32::MAX)) as u32;
            Some(max_limit)
        }
    }
}

/// Preheader-guarded counted-loop BCE versioning: for small single-entry, single-exit loops
/// whose header guards `idx <u limit` (or proven non-negative `idx <s limit`) with loop-invariant
/// `limit`, proves affine/clamped memory addresses in-bounds against `mem_min_bytes` under a single
/// preheader check `limit <=u max_safe_limit`. Clones a bounds-check-free fast loop (also folding
/// wrap-safe `Add(base, k)` into `Load`/`Store` offsets) while preserving the original checked loop
/// on the slow path for exact out-of-bounds trap order and partial side effects.
pub(super) fn version_checked_counted_loops(
    ir: &mut IrFunc,
    dom: &CfgDom,
    module: &X64Module,
    budget: Option<&CompileBudget>,
    non_wrap_scaled: &mut HashSet<Val>,
    versioned_diamond: &mut bool,
    versioned_slow_addrs: &mut HashSet<Val>,
) -> Res<bool> {
    const LOOP_VER_MAX_BLOCKS: usize = 8;
    const LOOP_VER_MAX_INSTS: usize = 128;
    const LOOP_VER_MAX_PER_FN: usize = 8;

    if ir.blocks.len() <= 1 || dom.rpo.is_empty() || module.memory64 {
        return Ok(false);
    }
    let mem_min_bytes = module
        .memory
        .map_or(0u64, |(min_p, _)| min_p.saturating_mul(65_536));
    if mem_min_bytes == 0 {
        return Ok(false);
    }

    // Discover natural loops by backedge `b -> s` where `dom.dominates(s, b)`.
    let mut has_backedge = false;
    'chk_ver: for &b in &dom.rpo {
        let bp = dom.rpo_pos[b as usize];
        for &s in dom.succs(b) {
            if dom.rpo_pos[s as usize] <= bp && dom.dominates(s, b) {
                has_backedge = true;
                break 'chk_ver;
            }
        }
    }
    if !has_backedge {
        return Ok(false);
    }
    let mut loops_by_hdr: HashMap<u32, HashSet<u32>> = fx_map();
    for &b in &dom.rpo {
        let bp = dom.rpo_pos[b as usize];
        for &s in dom.succs(b) {
            if dom.rpo_pos[s as usize] <= bp && dom.dominates(s, b) {
                let body = loops_by_hdr.entry(s).or_insert_with(fx_set);
                body.insert(s);
                if body.insert(b) {
                    let mut wl = vec![b];
                    while let Some(cur) = wl.pop() {
                        for &p in dom.preds(cur) {
                            if body.insert(p) {
                                wl.push(p);
                            }
                        }
                    }
                }
            }
        }
    }
    if loops_by_hdr.is_empty() {
        return Ok(false);
    }

    let mut loops: Vec<(u32, Vec<u32>)> = loops_by_hdr
        .into_iter()
        .filter(|&(h, ref set)| {
            h != 0
                && set.len() >= 2
                && set.len() <= LOOP_VER_MAX_BLOCKS
                && set
                    .iter()
                    .map(|&b| ir.blocks[b as usize].insts.len())
                    .sum::<usize>()
                    <= LOOP_VER_MAX_INSTS
        })
        .map(|(h, set)| {
            let mut v: Vec<u32> = set.into_iter().collect();
            v.sort_by_key(|&b| dom.rpo_pos[b as usize]);
            (h, v)
        })
        .collect();
    if loops.is_empty() {
        return Ok(false);
    }
    loops.sort_by_key(|(h, body)| (body.len(), *h));

    let mut def_block = vec![u32::MAX; ir.val_tys.len()];
    let mut def_inst: Vec<Option<Op>> = vec![None; ir.val_tys.len()];
    for (bi, bb) in ir.blocks.iter().enumerate() {
        for &p in &bb.params {
            def_block[p.0 as usize] = bi as u32;
        }
        for inst in &bb.insts {
            if let Some(r) = inst.res {
                def_block[r.0 as usize] = bi as u32;
                def_inst[r.0 as usize] = Some(inst.op);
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

    let mut versioned_any = false;
    let mut versioned_count = 0usize;
    let mut versioned_body_blocks: HashSet<u32> = fx_set();
    let mut versioned_pres: HashSet<u32> = fx_set();
    let mut versioned_exits: HashSet<u32> = fx_set();
    let mut ver_steps = 0usize;

    for (hdr, body) in loops {
        if versioned_count >= LOOP_VER_MAX_PER_FN {
            break;
        }
        if let Some(bg) = budget {
            bg.check_deadline()?;
        }
        if body.len() < 2 || body.len() > LOOP_VER_MAX_BLOCKS {
            continue;
        }
        if body
            .iter()
            .any(|b| versioned_body_blocks.contains(b) || versioned_pres.contains(b))
            || versioned_exits.contains(&hdr)
        {
            continue;
        }
        let body_insts: usize = body
            .iter()
            .map(|&b| ir.blocks[b as usize].insts.len())
            .sum();
        if body_insts > LOOP_VER_MAX_INSTS {
            continue;
        }
        if ir.blocks.len() + body.len() > MAX_BLOCKS_PER_FN {
            break;
        }

        let body_set: HashSet<u32> = body.iter().copied().collect();
        let outside_preds: Vec<u32> = dom
            .preds(hdr)
            .iter()
            .copied()
            .filter(|p| !body_set.contains(p))
            .collect();
        if outside_preds.len() != 1 {
            continue;
        }
        let pre = outside_preds[0];
        if versioned_body_blocks.contains(&pre) || versioned_pres.contains(&pre) {
            continue;
        }
        if !dom.dominates(pre, hdr) {
            continue;
        }
        let Term::Jump {
            target: pre_tgt,
            args: entry_args,
        } = ir.blocks[pre as usize].term
        else {
            continue;
        };
        if pre_tgt.0 != hdr {
            continue;
        }

        // Inspect header terminator: must branch on I32 comparison into `body_entry` vs `exit_bb`.
        let Term::CmpBranch {
            kind: CmpBranchKind::I32(cop),
            a,
            b,
            then_bb,
            then_args,
            else_bb,
            else_args,
        } = ir.blocks[hdr as usize].term
        else {
            continue;
        };
        let then_in = body_set.contains(&then_bb.0);
        let else_in = body_set.contains(&else_bb.0);
        if then_in == else_in {
            continue;
        }
        let body_on_then = then_in;
        let (body_entry, exit_bb, exit_args) = if body_on_then {
            (then_bb.0, else_bb, else_args)
        } else {
            (else_bb.0, then_bb, then_args)
        };
        if body_entry == hdr || dom.preds(body_entry).len() != 1 || dom.preds(body_entry)[0] != hdr
        {
            continue;
        }
        let single_exit_bb = exit_bb.0 != 0
            && !versioned_body_blocks.contains(&exit_bb.0)
            && !versioned_exits.contains(&exit_bb.0)
            && dom.preds(exit_bb.0).len() == 1
            && dom.preds(exit_bb.0)[0] == hdr;
        if exit_bb.0 == 0 {
            continue;
        }

        // Verify body has no calls, tail calls, memory.grow, br_table, or EH ops; inner blocks may exit
        // cleanly outside `body_set` (e.g. `sift_down` early break) provided no body value escapes.
        let mut body_clean = true;
        let mut has_inner_exit = false;
        for &bb_id in &body {
            let bb = &ir.blocks[bb_id as usize];
            if matches!(
                bb.term,
                Term::BrTable { .. }
                    | Term::ReturnCall { .. }
                    | Term::ReturnCallIndirect { .. }
                    | Term::CallCatch { .. }
                    | Term::CallIndirectCatch { .. }
                    | Term::ThrowActive
            ) {
                body_clean = false;
                break;
            }
            if bb.insts.iter().any(|ins| {
                matches!(
                    ins.op,
                    Op::Call { .. }
                        | Op::CallIndirect { .. }
                        | Op::MemGrow(_)
                        | Op::MemGrowIdx { .. }
                        | Op::ExnAlloc { .. }
                        | Op::ExnSetActive(_)
                        | Op::ExnGetActive
                        | Op::ExnClearActive
                        | Op::ExnGetTag(_)
                        | Op::ExnGetPayload { .. }
                        | Op::PgoFuncEnter(_)
                        | Op::PgoRecordCi { .. }
                ) || ins.op.is_gc_op()
            }) {
                body_clean = false;
                break;
            }
            if bb_id != hdr {
                if matches!(bb.term, Term::Return { .. }) {
                    has_inner_exit = true;
                }
                bb.term.for_each_succ(&ir.br_tables, |s| {
                    if !body_set.contains(&s.0) {
                        if s.0 == 0 {
                            body_clean = false;
                        } else {
                            has_inner_exit = true;
                        }
                    }
                });
                if !body_clean {
                    break;
                }
            }
        }
        if !body_clean {
            continue;
        }
        let can_promote_exit = single_exit_bb && !has_inner_exit;

        let const_of = |v: Val, def_inst: &[Option<Op>]| -> Option<u64> {
            match def_inst[v.0 as usize] {
                Some(Op::ConstI32(c)) => Some(u64::from(c as u32)),
                _ => None,
            }
        };

        let eff_cop = if body_on_then { cop } else { cop.invert_int() };
        let (idx, limit, signed_cap): (Val, Val, Option<u32>) = match eff_cop {
            CmpOp::LtU => (a, b, None),
            CmpOp::GtU => (b, a, None),
            CmpOp::LtS | CmpOp::GtS => {
                let (cand_idx, cand_lim) = if eff_cop == CmpOp::LtS {
                    (a, b)
                } else {
                    (b, a)
                };
                // For signed `idx <s limit`, verify `idx` is a monotonically increasing
                // non-negative header param `init >= 0` with constant step `1..=65536` on every
                // backedge so `limit <=u (i32::MAX - max_step)` guarantees `0 <= idx < limit`.
                let Some(p_pos) = ir.blocks[hdr as usize]
                    .params
                    .iter()
                    .position(|&p| p == cand_idx)
                else {
                    continue;
                };
                let entry_slice = ir.pool_slice(entry_args);
                if p_pos >= entry_slice.len() {
                    continue;
                }
                let Some(Op::ConstI32(init_v)) = def_inst[entry_slice[p_pos].0 as usize] else {
                    continue;
                };
                if init_v < 0 {
                    continue;
                }
                let mut max_step = 0u32;
                let mut all_backedges_ok = true;
                let mut saw_backedge = false;
                let check_backedge_arg =
                    |args: ValRange, max_step: &mut u32, all_ok: &mut bool, saw: &mut bool| {
                        *saw = true;
                        let sl = ir.pool_slice(args);
                        if p_pos >= sl.len() {
                            *all_ok = false;
                            return;
                        }
                        let nxt = sl[p_pos];
                        let step_opt = match def_inst[nxt.0 as usize] {
                            Some(Op::I32BinImm(IntBinOp::Add, x, s))
                                if x == cand_idx && (1..=65_536).contains(&s) =>
                            {
                                Some(s as u32)
                            }
                            Some(Op::I32Bin(IntBinOp::Add, x, y)) if x == cand_idx => {
                                const_of(y, &def_inst)
                                    .and_then(|c| (1..=65_536).contains(&c).then_some(c as u32))
                            }
                            Some(Op::I32Bin(IntBinOp::Add, x, y)) if y == cand_idx => {
                                const_of(x, &def_inst)
                                    .and_then(|c| (1..=65_536).contains(&c).then_some(c as u32))
                            }
                            _ => None,
                        };
                        if let Some(st) = step_opt {
                            *max_step = (*max_step).max(st);
                        } else {
                            *all_ok = false;
                        }
                    };
                for &bb_id in &body {
                    match ir.blocks[bb_id as usize].term {
                        Term::Jump { target, args } if target.0 == hdr => {
                            check_backedge_arg(
                                args,
                                &mut max_step,
                                &mut all_backedges_ok,
                                &mut saw_backedge,
                            );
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
                            if then_bb.0 == hdr {
                                check_backedge_arg(
                                    then_args,
                                    &mut max_step,
                                    &mut all_backedges_ok,
                                    &mut saw_backedge,
                                );
                            }
                            if else_bb.0 == hdr {
                                check_backedge_arg(
                                    else_args,
                                    &mut max_step,
                                    &mut all_backedges_ok,
                                    &mut saw_backedge,
                                );
                            }
                        }
                        _ => {}
                    }
                    if !all_backedges_ok {
                        break;
                    }
                }
                if !all_backedges_ok || !saw_backedge || max_step == 0 {
                    continue;
                }
                (cand_idx, cand_lim, Some((i32::MAX as u32) - max_step))
            }
            _ => continue,
        };

        if ir.val_tys[idx.0 as usize] != Ty::I32 || ir.val_tys[limit.0 as usize] != Ty::I32 {
            continue;
        }
        let ldb = def_block[limit.0 as usize];
        if ldb == u32::MAX
            || body_set.contains(&ldb)
            || versioned_body_blocks.contains(&ldb)
            || !dom.dominates(ldb, pre)
        {
            continue;
        }

        // Symbolic bound propagation across `body \ {hdr}` in RPO order (`body_entry` dominates all).
        let is_limit_minus_1 = |v: Val| -> bool {
            match def_inst[v.0 as usize] {
                Some(Op::I32BinImm(IntBinOp::Sub, x, 1))
                | Some(Op::I32BinImm(IntBinOp::Add, x, -1))
                    if x == limit =>
                {
                    true
                }
                Some(Op::I32Bin(IntBinOp::Sub, x, y))
                    if x == limit && const_of(y, &def_inst) == Some(1) =>
                {
                    true
                }
                _ => false,
            }
        };
        let is_sub_one = |v: Val, x: Val| -> bool {
            match def_inst[v.0 as usize] {
                Some(Op::I32BinImm(IntBinOp::Sub, a0, 1))
                | Some(Op::I32BinImm(IntBinOp::Add, a0, -1))
                    if a0 == x =>
                {
                    true
                }
                Some(Op::I32Bin(IntBinOp::Sub, a0, b0))
                    if a0 == x && const_of(b0, &def_inst) == Some(1) =>
                {
                    true
                }
                _ => false,
            }
        };
        let get_bound = |v: Val, bounds: &HashMap<Val, LoopBound>| -> Option<LoopBound> {
            if let Some(&b) = bounds.get(&v) {
                return Some(b);
            }
            if v == idx || is_limit_minus_1(v) {
                return Some(LoopBound::ScaleAdd { shift: 0, add: 0 });
            }
            const_of(v, &def_inst).map(LoopBound::Const)
        };

        // Check whether edge `pred -> succ` proves `x <u limit` via an unsigned `CmpBranch`.
        let edge_lt_limit = |pred: u32, succ: u32| -> Option<Val> {
            let Term::CmpBranch {
                kind: CmpBranchKind::I32(ecop),
                a: ea,
                b: eb,
                then_bb: etb,
                else_bb: eeb,
                ..
            } = ir.blocks[pred as usize].term
            else {
                return None;
            };
            if etb == eeb {
                return None;
            }
            if etb.0 == succ {
                match ecop {
                    CmpOp::LtU if eb == limit => Some(ea),
                    CmpOp::GtU if ea == limit => Some(eb),
                    _ => None,
                }
            } else if eeb.0 == succ {
                match ecop {
                    CmpOp::GeU if eb == limit => Some(ea),
                    CmpOp::LeU if ea == limit => Some(eb),
                    _ => None,
                }
            } else {
                None
            }
        };

        // Dominating per-block `x <u limit` facts within `body \ {hdr}` (in RPO order).
        let mut bb_lt_limit: HashMap<u32, Vec<Val>> = fx_map();
        for &bb_id in &body {
            if bb_id == hdr {
                continue;
            }
            let mut facts: Vec<Val> = Vec::new();
            let idom_b = dom.idom[bb_id as usize];
            if idom_b != u32::MAX
                && idom_b != hdr
                && body_set.contains(&idom_b)
                && let Some(parent_facts) = bb_lt_limit.get(&idom_b)
            {
                facts.extend_from_slice(parent_facts);
            }
            if dom.preds(bb_id).len() == 1 {
                let pred = dom.preds(bb_id)[0];
                if body_set.contains(&pred)
                    && let Some(v) = edge_lt_limit(pred, bb_id)
                    && !facts.contains(&v)
                {
                    facts.push(v);
                }
            }
            if !facts.is_empty() {
                bb_lt_limit.insert(bb_id, facts);
            }
        }

        // Collect all backedges `(src_bb, args)` into `hdr` for inductive header-param verification.
        let mut backedges: Vec<(u32, ValRange)> = Vec::new();
        for &bb_id in &body {
            match ir.blocks[bb_id as usize].term {
                Term::Jump { target, args } if target.0 == hdr => backedges.push((bb_id, args)),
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
                    if then_bb.0 == hdr {
                        backedges.push((bb_id, then_args));
                    }
                    if else_bb.0 == hdr {
                        backedges.push((bb_id, else_args));
                    }
                }
                _ => {}
            }
        }

        // Candidate inductive `I32` header params proven `<u limit` across every backedge
        // (e.g. `root` in binary-heap `sift_down`, binary search bounds, or tree cursors).
        let entry_args_vec_scan: Vec<Val> = ir.pool_slice(entry_args).to_vec();
        let mut cand_ind: Vec<usize> = Vec::new();
        if signed_cap.is_none() && !backedges.is_empty() {
            for (pi, &hp) in ir.blocks[hdr as usize].params.iter().enumerate() {
                if ir.val_tys[hp.0 as usize] == Ty::I32
                    && hp != idx
                    && pi < entry_args_vec_scan.len()
                    && cand_ind.len() < 4
                {
                    let ev = entry_args_vec_scan[pi];
                    let entry_known_lt = const_of(ev, &def_inst) == Some(0) || is_limit_minus_1(ev);
                    let entry_dom_pre = {
                        let eb = def_block[ev.0 as usize];
                        eb != u32::MAX
                            && !body_set.contains(&eb)
                            && !versioned_body_blocks.contains(&eb)
                            && dom.dominates(eb, pre)
                    };
                    if entry_known_lt || entry_dom_pre {
                        cand_ind.push(pi);
                    }
                }
            }
        }

        // Proven memory operations: `(bb_id, inst_idx, ProvenMemOp)`.
        #[derive(Clone, Copy)]
        enum ProvenMemOp {
            LoadStore,
            MemCopy { dst: bool, src: bool },
            MemFill,
            BoundsCheck,
        }

        let mut bounds: HashMap<Val, LoopBound> = fx_map();
        let mut fold_add: HashMap<Val, (Val, u32)> = fx_map();
        let mut proven_ops: HashMap<(u32, usize), ProvenMemOp> = fx_map();
        let mut fold_checked_ops: Vec<(u32, usize, u32)> = Vec::new();
        let mut max_safe_limit: u32;

        let eval_cmp_select_bound = |kind: CmpBranchKind,
                                     ca: Val,
                                     cb: Val,
                                     tv: Val,
                                     fv: Val,
                                     bounds: &HashMap<Val, LoopBound>,
                                     lt_facts: &[Val]|
         -> Option<LoopBound> {
            let get_b = |v: Val| -> Option<LoopBound> {
                if lt_facts.contains(&v) {
                    return Some(LoopBound::ScaleAdd { shift: 0, add: 0 });
                }
                get_bound(v, bounds)
            };
            let mut tb = get_b(tv);
            let mut fb = get_b(fv);

            // 1. Zero-guarded decrement: `(x == 0) ? tv : (x - 1)` or `(x != 0) ? (x - 1) : fv`.
            let eq_zero: Option<(Val, bool)> = match kind {
                CmpBranchKind::I32Imm(CmpOp::Eq, 0) => Some((ca, true)),
                CmpBranchKind::I32Imm(CmpOp::Ne, 0) => Some((ca, false)),
                CmpBranchKind::I32(CmpOp::Eq) if const_of(cb, &def_inst) == Some(0) => {
                    Some((ca, true))
                }
                CmpBranchKind::I32(CmpOp::Eq) if const_of(ca, &def_inst) == Some(0) => {
                    Some((cb, true))
                }
                CmpBranchKind::I32(CmpOp::Ne) if const_of(cb, &def_inst) == Some(0) => {
                    Some((ca, false))
                }
                CmpBranchKind::I32(CmpOp::Ne) if const_of(ca, &def_inst) == Some(0) => {
                    Some((cb, false))
                }
                _ => None,
            };
            if let Some((x, zero_on_true)) = eq_zero
                && let Some(xb) = get_b(x)
            {
                if zero_on_true {
                    if is_sub_one(fv, x) {
                        fb = Some(xb);
                    }
                } else if is_sub_one(tv, x) {
                    tb = Some(xb);
                }
            }

            // 2. Limit-clamped arm: `(y >=u limit) ? tv : y` or `(y <u limit) ? y : fv`, plus
            //    general unsigned min/clamp against a bounded value.
            if let CmpBranchKind::I32(ccop) = kind {
                match ccop {
                    CmpOp::GeU => {
                        if cb == limit && fv == ca {
                            fb = Some(LoopBound::ScaleAdd { shift: 0, add: 0 });
                        } else if fv == ca
                            && let Some(bb) = get_b(cb)
                        {
                            fb = Some(bb);
                        }
                    }
                    CmpOp::GtU => {
                        if ca == limit && tv == cb {
                            tb = Some(LoopBound::ScaleAdd { shift: 0, add: 0 });
                        } else if fv == ca
                            && let Some(bb) = get_b(cb)
                        {
                            fb = Some(bb);
                        }
                    }
                    CmpOp::LtU => {
                        if cb == limit && tv == ca {
                            tb = Some(LoopBound::ScaleAdd { shift: 0, add: 0 });
                        } else if tv == ca
                            && let Some(bb) = get_b(cb)
                        {
                            tb = Some(bb);
                        }
                    }
                    CmpOp::LeU => {
                        if ca == limit && fv == cb {
                            fb = Some(LoopBound::ScaleAdd { shift: 0, add: 0 });
                        } else if tv == ca
                            && let Some(bb) = get_b(cb)
                        {
                            tb = Some(bb);
                        }
                    }
                    _ => {}
                }
            }

            match (tb, fb) {
                (Some(t), Some(f)) => Some(join_loop_bounds(t, f)),
                _ => None,
            }
        };

        let ind_guard_val: Option<Val>;
        loop {
            bounds.clear();
            fold_add.clear();
            proven_ops.clear();
            fold_checked_ops.clear();
            max_safe_limit = signed_cap.unwrap_or(u32::MAX);

            for &pi in &cand_ind {
                let hp = ir.blocks[hdr as usize].params[pi];
                bounds.insert(hp, LoopBound::ScaleAdd { shift: 0, add: 0 });
            }

            for &bb_id in &body {
                if bb_id == hdr {
                    continue;
                }
                let lt_facts: &[Val] = bb_lt_limit.get(&bb_id).map_or(&[], Vec::as_slice);
                let get_b = |v: Val, bmap: &HashMap<Val, LoopBound>| -> Option<LoopBound> {
                    if lt_facts.contains(&v) {
                        return Some(LoopBound::ScaleAdd { shift: 0, add: 0 });
                    }
                    get_bound(v, bmap)
                };

                // Join forward-DAG block parameter bounds inside `body \ {hdr}`.
                if !ir.blocks[bb_id as usize].params.is_empty() {
                    let preds = dom.preds(bb_id);
                    let bb_rpo = dom.rpo_pos[bb_id as usize];
                    let all_forward = !preds.is_empty()
                        && preds
                            .iter()
                            .all(|&p| body_set.contains(&p) && dom.rpo_pos[p as usize] < bb_rpo);
                    if all_forward {
                        for (bp_i, &bp) in ir.blocks[bb_id as usize].params.iter().enumerate() {
                            if ir.val_tys[bp.0 as usize] != Ty::I32 {
                                continue;
                            }
                            let mut joined: Option<LoopBound> = None;
                            let mut all_ok = true;
                            let mut saw_edge = false;
                            for &pred in preds {
                                let pred_facts: &[Val] =
                                    bb_lt_limit.get(&pred).map_or(&[], Vec::as_slice);
                                let edge_lt = edge_lt_limit(pred, bb_id);
                                let mut handle_edge = |args: ValRange| {
                                    saw_edge = true;
                                    let sl = ir.pool_slice(args);
                                    if bp_i >= sl.len() {
                                        all_ok = false;
                                        return;
                                    }
                                    let av = sl[bp_i];
                                    let ab = if edge_lt == Some(av) || pred_facts.contains(&av) {
                                        Some(LoopBound::ScaleAdd { shift: 0, add: 0 })
                                    } else {
                                        get_bound(av, &bounds)
                                    };
                                    match (joined, ab) {
                                        (_, None) => all_ok = false,
                                        (None, Some(b)) => joined = Some(b),
                                        (Some(j), Some(b)) => joined = Some(join_loop_bounds(j, b)),
                                    }
                                };
                                match ir.blocks[pred as usize].term {
                                    Term::Jump { target, args } if target.0 == bb_id => {
                                        handle_edge(args);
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
                                        if then_bb.0 == bb_id {
                                            handle_edge(then_args);
                                        }
                                        if else_bb.0 == bb_id {
                                            handle_edge(else_args);
                                        }
                                    }
                                    _ => {}
                                }
                                if !all_ok {
                                    break;
                                }
                            }
                            if all_ok
                                && saw_edge
                                && let Some(jb) = joined
                            {
                                bounds.insert(bp, jb);
                            }
                        }
                    }
                }

                for (ii, inst) in ir.blocks[bb_id as usize].insts.iter().enumerate() {
                    // Propagate symbolic bounds for I32 definitions.
                    if let Some(res) = inst.res
                        && ir.val_tys[res.0 as usize] == Ty::I32
                    {
                        let computed: Option<LoopBound> = match inst.op {
                            Op::ConstI32(c) => Some(LoopBound::Const(u64::from(c as u32))),
                            Op::I32BinImm(IntBinOp::Add, x, imm) if imm >= 0 => {
                                let k = imm as u64;
                                match get_b(x, &bounds) {
                                    Some(LoopBound::Const(c)) => c
                                        .checked_add(k)
                                        .filter(|&v| v <= u64::from(u32::MAX))
                                        .map(LoopBound::Const),
                                    Some(LoopBound::ScaleAdd { shift, add }) => {
                                        if let Some(new_add) = add.checked_add(k)
                                            && new_add <= u64::from(u32::MAX)
                                        {
                                            if let Some(&(base0, k0)) = fold_add.get(&x) {
                                                if u64::from(k0) + k <= i32::MAX as u64 {
                                                    fold_add.insert(res, (base0, k0 + k as u32));
                                                }
                                            } else if k <= i32::MAX as u64 {
                                                fold_add.insert(res, (x, k as u32));
                                            }
                                            Some(LoopBound::ScaleAdd {
                                                shift,
                                                add: new_add,
                                            })
                                        } else {
                                            None
                                        }
                                    }
                                    None => None,
                                }
                            }
                            Op::I32Bin(IntBinOp::Add, x, y) => {
                                let pair = if let Some(k) = const_of(y, &def_inst)
                                    && k <= i32::MAX as u64
                                {
                                    Some((x, k))
                                } else if let Some(k) = const_of(x, &def_inst)
                                    && k <= i32::MAX as u64
                                {
                                    Some((y, k))
                                } else {
                                    None
                                };
                                if let Some((base, k)) = pair {
                                    match get_b(base, &bounds) {
                                        Some(LoopBound::Const(c)) => c
                                            .checked_add(k)
                                            .filter(|&v| v <= u64::from(u32::MAX))
                                            .map(LoopBound::Const),
                                        Some(LoopBound::ScaleAdd { shift, add }) => {
                                            if let Some(new_add) = add.checked_add(k)
                                                && new_add <= u64::from(u32::MAX)
                                            {
                                                if let Some(&(base0, k0)) = fold_add.get(&base) {
                                                    if u64::from(k0) + k <= i32::MAX as u64 {
                                                        fold_add
                                                            .insert(res, (base0, k0 + k as u32));
                                                    }
                                                } else if k <= i32::MAX as u64 {
                                                    fold_add.insert(res, (base, k as u32));
                                                }
                                                Some(LoopBound::ScaleAdd {
                                                    shift,
                                                    add: new_add,
                                                })
                                            } else {
                                                None
                                            }
                                        }
                                        None => None,
                                    }
                                } else {
                                    None
                                }
                            }
                            Op::I32BinImm(IntBinOp::Shl, x, imm) => {
                                let sh = (imm as u32) & 31;
                                if sh == 0 {
                                    get_b(x, &bounds)
                                } else if sh <= 8 {
                                    match get_b(x, &bounds) {
                                        Some(LoopBound::Const(c)) => c
                                            .checked_shl(sh)
                                            .filter(|&v| v <= u64::from(u32::MAX))
                                            .map(LoopBound::Const),
                                        Some(LoopBound::ScaleAdd { shift, add })
                                            if shift + sh <= 8 =>
                                        {
                                            add.checked_shl(sh)
                                                .filter(|&a| a <= u64::from(u32::MAX))
                                                .map(|a| LoopBound::ScaleAdd {
                                                    shift: shift + sh,
                                                    add: a,
                                                })
                                        }
                                        _ => None,
                                    }
                                } else {
                                    None
                                }
                            }
                            Op::I32BinImm(IntBinOp::Mul, x, imm)
                                if imm > 0 && (imm as u32).is_power_of_two() =>
                            {
                                let sh = (imm as u32).trailing_zeros();
                                if sh == 0 {
                                    get_b(x, &bounds)
                                } else if sh <= 8 {
                                    match get_b(x, &bounds) {
                                        Some(LoopBound::Const(c)) => c
                                            .checked_shl(sh)
                                            .filter(|&v| v <= u64::from(u32::MAX))
                                            .map(LoopBound::Const),
                                        Some(LoopBound::ScaleAdd { shift, add })
                                            if shift + sh <= 8 =>
                                        {
                                            add.checked_shl(sh)
                                                .filter(|&a| a <= u64::from(u32::MAX))
                                                .map(|a| LoopBound::ScaleAdd {
                                                    shift: shift + sh,
                                                    add: a,
                                                })
                                        }
                                        _ => None,
                                    }
                                } else {
                                    None
                                }
                            }
                            Op::I32BinImm(IntBinOp::And, _, mask) => {
                                Some(LoopBound::Const(u64::from(mask as u32)))
                            }
                            Op::I32Bin(IntBinOp::And, x, y) => const_of(y, &def_inst)
                                .or_else(|| const_of(x, &def_inst))
                                .map(LoopBound::Const),
                            Op::CmpSelect {
                                kind,
                                a: ca,
                                b: cb,
                                tv,
                                fv,
                            } => eval_cmp_select_bound(kind, ca, cb, tv, fv, &bounds, lt_facts),
                            Op::Select { cond, a: tv, b: fv } => match def_inst[cond.0 as usize] {
                                Some(Op::I32Eqz(x)) => eval_cmp_select_bound(
                                    CmpBranchKind::I32Imm(CmpOp::Eq, 0),
                                    x,
                                    x,
                                    tv,
                                    fv,
                                    &bounds,
                                    lt_facts,
                                ),
                                Some(Op::I32Cmp(ccop, ca, cb)) => eval_cmp_select_bound(
                                    CmpBranchKind::I32(ccop),
                                    ca,
                                    cb,
                                    tv,
                                    fv,
                                    &bounds,
                                    lt_facts,
                                ),
                                Some(Op::I32CmpImm(ccop, ca, imm)) => eval_cmp_select_bound(
                                    CmpBranchKind::I32Imm(ccop, imm),
                                    ca,
                                    ca,
                                    tv,
                                    fv,
                                    &bounds,
                                    lt_facts,
                                ),
                                _ => eval_cmp_select_bound(
                                    CmpBranchKind::I32Imm(CmpOp::Ne, 0),
                                    cond,
                                    cond,
                                    tv,
                                    fv,
                                    &bounds,
                                    lt_facts,
                                ),
                            },
                            _ => None,
                        };
                        if let Some(b) = computed {
                            bounds.insert(res, b);
                        }
                    }

                    // Check whether unchecked memory ops are provably bounded under `limit <= max_safe_limit`.
                    match inst.op {
                        Op::Load {
                            kind,
                            addr,
                            offset,
                            checked: false,
                        } => {
                            let end_off = offset.saturating_add(kind.bytes());
                            if let Some(bnd) = get_b(addr, &bounds)
                                && let Some(lim) =
                                    max_safe_limit_for_bound(bnd, end_off, mem_min_bytes)
                            {
                                max_safe_limit = max_safe_limit.min(lim);
                                proven_ops.insert((bb_id, ii), ProvenMemOp::LoadStore);
                            }
                        }
                        Op::Store {
                            kind,
                            addr,
                            offset,
                            checked: false,
                            ..
                        } => {
                            let end_off = offset.saturating_add(kind.bytes());
                            if let Some(bnd) = get_b(addr, &bounds)
                                && let Some(lim) =
                                    max_safe_limit_for_bound(bnd, end_off, mem_min_bytes)
                            {
                                max_safe_limit = max_safe_limit.min(lim);
                                proven_ops.insert((bb_id, ii), ProvenMemOp::LoadStore);
                            }
                        }
                        Op::MemCopyConst {
                            dst,
                            src,
                            len,
                            dst_checked,
                            src_checked,
                        } if !dst_checked || !src_checked => {
                            let end_off = u64::from(len);
                            let mut p_dst = false;
                            let mut p_src = false;
                            if !dst_checked
                                && let Some(bnd) = get_b(dst, &bounds)
                                && let Some(lim) =
                                    max_safe_limit_for_bound(bnd, end_off, mem_min_bytes)
                            {
                                max_safe_limit = max_safe_limit.min(lim);
                                p_dst = true;
                            }
                            if !src_checked
                                && let Some(bnd) = get_b(src, &bounds)
                                && let Some(lim) =
                                    max_safe_limit_for_bound(bnd, end_off, mem_min_bytes)
                            {
                                max_safe_limit = max_safe_limit.min(lim);
                                p_src = true;
                            }
                            if p_dst || p_src {
                                proven_ops.insert(
                                    (bb_id, ii),
                                    ProvenMemOp::MemCopy {
                                        dst: p_dst,
                                        src: p_src,
                                    },
                                );
                            }
                        }
                        Op::MemFillConst {
                            dst,
                            len,
                            checked: false,
                            ..
                        } => {
                            let end_off = u64::from(len);
                            if let Some(bnd) = get_b(dst, &bounds)
                                && let Some(lim) =
                                    max_safe_limit_for_bound(bnd, end_off, mem_min_bytes)
                            {
                                max_safe_limit = max_safe_limit.min(lim);
                                proven_ops.insert((bb_id, ii), ProvenMemOp::MemFill);
                            }
                        }
                        Op::BoundsCheck { addr, end_off, .. } => {
                            if let Some(bnd) = get_b(addr, &bounds)
                                && let Some(lim) =
                                    max_safe_limit_for_bound(bnd, end_off, mem_min_bytes)
                            {
                                max_safe_limit = max_safe_limit.min(lim);
                                proven_ops.insert((bb_id, ii), ProvenMemOp::BoundsCheck);
                            }
                        }
                        Op::Load {
                            kind: _,
                            addr,
                            offset,
                            checked: true,
                        }
                        | Op::Store {
                            kind: _,
                            addr,
                            offset,
                            checked: true,
                            ..
                        } if fold_add.contains_key(&addr) => {
                            let bytes = match inst.op {
                                Op::Load { kind, .. } => kind.bytes(),
                                Op::Store { kind, .. } => kind.bytes(),
                                _ => unreachable!(),
                            };
                            let end_off = offset.saturating_add(bytes);
                            if let Some(bnd) = get_b(addr, &bounds)
                                && let Some(lim) =
                                    max_safe_limit_for_bound(bnd, end_off, mem_min_bytes)
                                && lim >= 4
                            {
                                fold_checked_ops.push((bb_id, ii, lim));
                            }
                        }
                        _ => {}
                    }
                }
            }

            if cand_ind.is_empty() {
                ind_guard_val = None;
                break;
            }
            let prev_len = cand_ind.len();
            cand_ind.retain(|&pi| {
                backedges.iter().all(|&(src_bb, args_r)| {
                    let sl = ir.pool_slice(args_r);
                    if pi >= sl.len() {
                        return false;
                    }
                    let av = sl[pi];
                    let pred_facts: &[Val] = bb_lt_limit.get(&src_bb).map_or(&[], Vec::as_slice);
                    let ab = if edge_lt_limit(src_bb, hdr) == Some(av) || pred_facts.contains(&av) {
                        Some(LoopBound::ScaleAdd { shift: 0, add: 0 })
                    } else {
                        get_bound(av, &bounds)
                    };
                    matches!(
                        ab,
                        Some(LoopBound::ScaleAdd { shift: 0, add: 0 }) | Some(LoopBound::Const(0))
                    )
                })
            });
            if cand_ind.len() != prev_len {
                continue;
            }
            // Allow at most 1 explicit preheader guard `entry_v <u limit` for non-zero entry args.
            let mut need_guards: Vec<usize> = Vec::new();
            for &pi in &cand_ind {
                let ev = entry_args_vec_scan[pi];
                if const_of(ev, &def_inst) != Some(0) && !is_limit_minus_1(ev) {
                    need_guards.push(pi);
                }
            }
            if need_guards.len() > 1 {
                let keep_pi = need_guards[0];
                cand_ind.retain(|&pi| !need_guards.contains(&pi) || pi == keep_pi);
                continue;
            }
            ind_guard_val = need_guards.first().map(|&pi| entry_args_vec_scan[pi]);
            break;
        }

        if proven_ops.is_empty() || max_safe_limit < 4 {
            continue;
        }
        for (bb_id, ii, lim) in fold_checked_ops {
            if max_safe_limit.min(lim) >= 4 {
                max_safe_limit = max_safe_limit.min(lim);
                proven_ops.insert((bb_id, ii), ProvenMemOp::LoadStore);
            }
        }

        // Check outside uses of values defined inside `body_set`: because both `hdr` and
        // `fast_hdr` will jump to `exit_bb`, any escaping value must be defined in `hdr` and
        // used solely inside `exit_bb`'s dominator subtree so we can promote it to `exit_bb.params`.
        let mut promoted_hdr_vals: Vec<Val> = Vec::new();
        let mut rewrite_blocks: Vec<usize> = Vec::new();
        let mut outside_ok = true;
        for b_idx in 0..ir.blocks.len() {
            ver_steps += 1;
            if let Some(bg) = budget
                && ver_steps >= 4096
            {
                ver_steps = 0;
                bg.check_deadline()?;
            }
            if body_set.contains(&(b_idx as u32)) {
                continue;
            }
            let mut block_uses_body = false;
            let check_one = |v: Val,
                             outside_ok: &mut bool,
                             block_uses_body: &mut bool,
                             promoted: &mut Vec<Val>| {
                if !*outside_ok {
                    return;
                }
                let db = def_block[v.0 as usize];
                if db != u32::MAX && body_set.contains(&db) {
                    if !can_promote_exit || db != hdr || !dom.dominates(exit_bb.0, b_idx as u32) {
                        *outside_ok = false;
                        return;
                    }
                    *block_uses_body = true;
                    if !promoted.contains(&v) {
                        promoted.push(v);
                    }
                }
            };
            for inst in &ir.blocks[b_idx].insts {
                inst.op.for_each_use(&ir.val_pool, |v| {
                    check_one(
                        v,
                        &mut outside_ok,
                        &mut block_uses_body,
                        &mut promoted_hdr_vals,
                    );
                });
                if !outside_ok {
                    break;
                }
            }
            if outside_ok {
                ir.blocks[b_idx]
                    .term
                    .for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                        check_one(
                            v,
                            &mut outside_ok,
                            &mut block_uses_body,
                            &mut promoted_hdr_vals,
                        );
                    });
            }
            if !outside_ok {
                break;
            }
            if block_uses_body {
                rewrite_blocks.push(b_idx);
            }
        }
        if !outside_ok {
            continue;
        }

        // Pre-check all IR caps BEFORE mutating any block or pool.
        let added_vals: usize = body
            .iter()
            .map(|&b| {
                ir.blocks[b as usize].params.len()
                    + ir.blocks[b as usize]
                        .insts
                        .iter()
                        .filter(|ins| ins.res.is_some())
                        .count()
            })
            .sum::<usize>()
            + promoted_hdr_vals.len();
        let mut needed_pool = entry_args.len as usize;
        for &bb_id in &body {
            for ins in &ir.blocks[bb_id as usize].insts {
                if let Op::SlpWideChain { args, .. } | Op::SimdOuterLoop { args, .. } = ins.op {
                    needed_pool += args.len as usize;
                }
            }
            match ir.blocks[bb_id as usize].term {
                Term::Jump { args, .. } => needed_pool += args.len as usize,
                Term::BranchIf {
                    then_args,
                    else_args,
                    ..
                }
                | Term::CmpBranch {
                    then_args,
                    else_args,
                    ..
                } => {
                    needed_pool += (then_args.len as usize) + (else_args.len as usize);
                }
                Term::Return { vals } => needed_pool += vals.len as usize,
                Term::ReturnCall { args, .. } | Term::ReturnCallIndirect { args, .. } => {
                    needed_pool += args.len as usize;
                }
                Term::Unreachable
                | Term::ThrowActive
                | Term::BrTable { .. }
                | Term::CallCatch { .. }
                | Term::CallIndirectCatch { .. } => {}
            }
        }
        let extra_guard_blocks = usize::from(ind_guard_val.is_some());
        if ind_guard_val.is_some() {
            needed_pool += entry_args.len as usize;
        }
        if !promoted_hdr_vals.is_empty() {
            needed_pool += (exit_args.len as usize) + 2 * promoted_hdr_vals.len();
        }
        if ir.blocks.len() + body.len() + extra_guard_blocks > MAX_BLOCKS_PER_FN
            || ir.val_tys.len() + added_vals > MAX_IR_VALS_PER_FN
            || ir.val_pool.len() + needed_pool > MAX_VAL_POOL_PER_FN
        {
            continue;
        }

        // Allocate `fast_entry_args` and optional `hdr_exit_args_new` / `ind_slow_entry_args` first.
        let entry_args_vec: Vec<Val> = ir.pool_slice(entry_args).to_vec();
        let Ok(fast_entry_args) = ir.push_pool(&entry_args_vec) else {
            continue;
        };
        let ind_slow_entry_args: Option<ValRange> = if ind_guard_val.is_some() {
            let Ok(r) = ir.push_pool(&entry_args_vec) else {
                continue;
            };
            Some(r)
        } else {
            None
        };
        let hdr_exit_args_new: Option<ValRange> = if promoted_hdr_vals.is_empty() {
            None
        } else {
            let mut v = Vec::with_capacity((exit_args.len as usize) + promoted_hdr_vals.len());
            v.extend_from_slice(ir.pool_slice(exit_args));
            v.extend_from_slice(&promoted_hdr_vals);
            let Ok(hr) = ir.push_pool(&v) else {
                continue;
            };
            Some(hr)
        };

        // Assign cloned BlockIds and cloned SSA Vals for every block in `body`.
        let base_new_block = ir.blocks.len() as u32;
        let mut block_map: HashMap<u32, BlockId> = fx_map_cap(body.len());
        for (i, &old_b) in body.iter().enumerate() {
            block_map.insert(old_b, BlockId(base_new_block + i as u32));
        }
        let mut val_map: HashMap<Val, Val> = fx_map_cap(added_vals);
        let mut new_params_per_block: Vec<Vec<Val>> = Vec::with_capacity(body.len());
        for &old_b in &body {
            let new_b = block_map[&old_b].0;
            let old_params: Vec<Val> = ir.blocks[old_b as usize].params.clone();
            let mut nparams = Vec::with_capacity(old_params.len());
            for p in old_params {
                let np = ir.push_val(ir.val_tys[p.0 as usize]);
                def_block.push(new_b);
                def_inst.push(None);
                val_map.insert(p, np);
                nparams.push(np);
            }
            new_params_per_block.push(nparams);
            let old_res_list: Vec<(Val, Op)> = ir.blocks[old_b as usize]
                .insts
                .iter()
                .filter_map(|ins| ins.res.map(|r| (r, ins.op)))
                .collect();
            for (r, _op) in old_res_list {
                let nr = ir.push_val(ir.val_tys[r.0 as usize]);
                def_block.push(new_b);
                def_inst.push(None);
                val_map.insert(r, nr);
            }
        }

        let map_val = |v: Val| -> Val { val_map.get(&v).copied().unwrap_or(v) };
        let map_range = |ir: &mut IrFunc, r: ValRange, extra: &[Val]| -> Res<ValRange> {
            if r.len == 0 && extra.is_empty() {
                return Ok(ValRange::EMPTY);
            }
            let mut v = Vec::with_capacity((r.len as usize) + extra.len());
            for &x in ir.pool_slice(r) {
                v.push(map_val(x));
            }
            for &x in extra {
                v.push(map_val(x));
            }
            ir.push_pool(&v)
        };

        // Construct cloned `fast_*` blocks with proven bounds checks elided and wrap-safe
        // address additions folded into `Load`/`Store` offsets.
        let mut fast_blocks: Vec<Block> = Vec::with_capacity(body.len());
        let mut extra_exit_preds: Vec<u32> = Vec::new();
        for (bi_idx, &old_b) in body.iter().enumerate() {
            let old_insts = ir.blocks[old_b as usize].insts.clone();
            let old_term = ir.blocks[old_b as usize].term;
            let old_preds = ir.blocks[old_b as usize].preds;
            let lt_facts_old: &[Val] = bb_lt_limit.get(&old_b).map_or(&[], Vec::as_slice);
            let mut fast_insts = Vec::with_capacity(old_insts.len());
            for (ii, mut inst) in old_insts.into_iter().enumerate() {
                let orig_res = inst.res;
                let orig_op = inst.op;
                let orig_addr_opt = match inst.op {
                    Op::Load { addr, .. } | Op::Store { addr, .. } => Some(addr),
                    _ => None,
                };
                if let Some(r) = inst.res {
                    inst.res = Some(val_map[&r]);
                }
                remap_op_uses_map(&mut inst.op, &val_map);
                if let Op::SlpWideChain { args, .. } | Op::SimdOuterLoop { args, .. } = &mut inst.op
                {
                    *args = map_range(ir, *args, &[])?;
                }
                // Record provably non-wrapping scaled address values `(base << 1..=3)` in `fast_*`
                // so the post-SLP SIB pass can fold them into `[r14 + base*scale + disp]` safely.
                if old_b != hdr
                    && let Some(nr) = inst.res
                    && let Some(_orig_r) = orig_res
                {
                    let sh_base: Option<(Val, u32)> = match orig_op {
                        Op::I32BinImm(IntBinOp::Shl, base, imm) => {
                            let sh = (imm as u32) & 31;
                            (1..=3).contains(&sh).then_some((base, sh))
                        }
                        Op::I32BinImm(IntBinOp::Mul, base, imm) if matches!(imm, 2 | 4 | 8) => {
                            Some((base, (imm as u32).trailing_zeros()))
                        }
                        _ => None,
                    };
                    if let Some((base, sh)) = sh_base {
                        let base_bnd = if lt_facts_old.contains(&base) || base == idx {
                            Some(LoopBound::ScaleAdd { shift: 0, add: 0 })
                        } else if let Some(&b) = bounds.get(&base) {
                            Some(b)
                        } else {
                            match def_inst[base.0 as usize] {
                                Some(Op::ConstI32(c)) => {
                                    Some(LoopBound::Const(u64::from(c as u32)))
                                }
                                _ => None,
                            }
                        };
                        let no_wrap = match base_bnd {
                            Some(LoopBound::Const(c)) => c < (1u64 << (32 - sh)),
                            Some(LoopBound::ScaleAdd { shift: 0, add }) => {
                                u64::from(max_safe_limit.saturating_sub(1))
                                    .saturating_add(add)
                                    .checked_shl(sh)
                                    .is_some_and(|v| v <= u64::from(u32::MAX))
                            }
                            _ => false,
                        };
                        if no_wrap {
                            non_wrap_scaled.insert(nr);
                        }
                    }
                }
                if old_b != hdr
                    && let Some(&proven) = proven_ops.get(&(old_b, ii))
                {
                    match (proven, &mut inst.op) {
                        (
                            ProvenMemOp::LoadStore,
                            Op::Load {
                                addr,
                                offset,
                                checked,
                                ..
                            },
                        )
                        | (
                            ProvenMemOp::LoadStore,
                            Op::Store {
                                addr,
                                offset,
                                checked,
                                ..
                            },
                        ) => {
                            *checked = true;
                            if let Some(orig_addr) = orig_addr_opt
                                && let Some(&(orig_base, k)) = fold_add.get(&orig_addr)
                                && (*offset).saturating_add(u64::from(k)) <= i32::MAX as u64
                            {
                                *addr = map_val(orig_base);
                                *offset += u64::from(k);
                            }
                        }
                        (
                            ProvenMemOp::MemCopy {
                                dst: p_dst,
                                src: p_src,
                            },
                            Op::MemCopyConst {
                                dst_checked,
                                src_checked,
                                ..
                            },
                        ) => {
                            if p_dst {
                                *dst_checked = true;
                            }
                            if p_src {
                                *src_checked = true;
                            }
                        }
                        (ProvenMemOp::MemFill, Op::MemFillConst { checked, .. }) => {
                            *checked = true;
                        }
                        (ProvenMemOp::BoundsCheck, Op::BoundsCheck { .. }) => {
                            continue;
                        }
                        _ => {}
                    }
                }
                if let Some(nr) = inst.res {
                    def_inst[nr.0 as usize] = Some(inst.op);
                }
                fast_insts.push(inst);
            }

            let fast_term = match old_term {
                Term::Jump { target, args } => {
                    if let Some(&mapped) = block_map.get(&target.0) {
                        Term::Jump {
                            target: mapped,
                            args: map_range(ir, args, &[])?,
                        }
                    } else {
                        extra_exit_preds.push(target.0);
                        Term::Jump {
                            target,
                            args: map_range(ir, args, &[])?,
                        }
                    }
                }
                Term::BranchIf {
                    cond,
                    then_bb: tb,
                    then_args: ta,
                    else_bb: eb,
                    else_args: ea,
                } => {
                    let ntb = if let Some(&mapped) = block_map.get(&tb.0) {
                        mapped
                    } else {
                        extra_exit_preds.push(tb.0);
                        tb
                    };
                    let neb = if let Some(&mapped) = block_map.get(&eb.0) {
                        mapped
                    } else {
                        extra_exit_preds.push(eb.0);
                        eb
                    };
                    Term::BranchIf {
                        cond: map_val(cond),
                        then_bb: ntb,
                        then_args: map_range(ir, ta, &[])?,
                        else_bb: neb,
                        else_args: map_range(ir, ea, &[])?,
                    }
                }
                Term::CmpBranch {
                    kind,
                    a: ca,
                    b: cb,
                    then_bb: tb,
                    then_args: ta,
                    else_bb: eb,
                    else_args: ea,
                } => {
                    let na = map_val(ca);
                    let nb =
                        if matches!(kind, CmpBranchKind::I32Imm(..) | CmpBranchKind::I64Imm(..)) {
                            na
                        } else {
                            map_val(cb)
                        };
                    let (ntb, nta) = if let Some(&mapped) = block_map.get(&tb.0) {
                        (mapped, map_range(ir, ta, &[])?)
                    } else {
                        extra_exit_preds.push(tb.0);
                        let extra = if tb == exit_bb {
                            promoted_hdr_vals.as_slice()
                        } else {
                            &[]
                        };
                        (tb, map_range(ir, ta, extra)?)
                    };
                    let (neb, nea) = if let Some(&mapped) = block_map.get(&eb.0) {
                        (mapped, map_range(ir, ea, &[])?)
                    } else {
                        extra_exit_preds.push(eb.0);
                        let extra = if eb == exit_bb {
                            promoted_hdr_vals.as_slice()
                        } else {
                            &[]
                        };
                        (eb, map_range(ir, ea, extra)?)
                    };
                    Term::CmpBranch {
                        kind,
                        a: na,
                        b: nb,
                        then_bb: ntb,
                        then_args: nta,
                        else_bb: neb,
                        else_args: nea,
                    }
                }
                Term::Return { vals } => Term::Return {
                    vals: map_range(ir, vals, &[])?,
                },
                Term::ReturnCall { func, args } => Term::ReturnCall {
                    func,
                    args: map_range(ir, args, &[])?,
                },
                Term::ReturnCallIndirect { ci_id, idx, args } => Term::ReturnCallIndirect {
                    ci_id,
                    idx: map_val(idx),
                    args: map_range(ir, args, &[])?,
                },
                Term::Unreachable => Term::Unreachable,
                Term::ThrowActive => Term::ThrowActive,
                Term::BrTable { .. } | Term::CallCatch { .. } | Term::CallIndirectCatch { .. } => {
                    unreachable!("BrTable/CallCatch excluded above")
                }
            };

            fast_blocks.push(Block {
                params: std::mem::take(&mut new_params_per_block[bi_idx]),
                insts: fast_insts,
                term: fast_term,
                is_loop_header: old_b == hdr,
                preds: old_preds,
            });
        }
        ir.blocks.extend(fast_blocks);

        // Promote escaping header values to `exit_bb.params` and rewrite outside uses.
        if let Some(hr) = hdr_exit_args_new {
            let mut subst: Vec<Val> = (0..ir.val_tys.len() as u32).map(Val).collect();
            for &hp in &promoted_hdr_vals {
                let ty = ir.val_tys[hp.0 as usize];
                let np = ir.push_val(ty);
                def_block.push(exit_bb.0);
                def_inst.push(None);
                ir.blocks[exit_bb.0 as usize].params.push(np);
                subst.push(np);
                subst[hp.0 as usize] = np;
            }
            if let Term::CmpBranch {
                then_args,
                else_args,
                ..
            } = &mut ir.blocks[hdr as usize].term
            {
                if body_on_then {
                    *else_args = hr;
                } else {
                    *then_args = hr;
                }
            }
            let mut pool = std::mem::take(&mut ir.val_pool);
            for b_idx in rewrite_blocks {
                for inst in &mut ir.blocks[b_idx].insts {
                    rewrite_op_uses(&mut inst.op, &mut pool, &subst);
                }
                rewrite_term_uses(&mut ir.blocks[b_idx].term, &mut pool, &ir.br_tables, &subst);
            }
            ir.val_pool = pool;
        }

        // Dispatch from `pre` to `fast_hdr` when `limit <=u max_safe_limit` (plus optional
        // `entry_v <u limit` guard for inductive header params), else original `hdr`.
        let fast_hdr = block_map[&hdr];
        if let (Some(gv), Some(slow_args_2)) = (ind_guard_val, ind_slow_entry_args) {
            let guard_bb = BlockId(ir.blocks.len() as u32);
            ir.blocks.push(Block {
                params: Vec::new(),
                insts: Vec::new(),
                term: Term::CmpBranch {
                    kind: CmpBranchKind::I32(CmpOp::LtU),
                    a: gv,
                    b: limit,
                    then_bb: fast_hdr,
                    then_args: fast_entry_args,
                    else_bb: BlockId(hdr),
                    else_args: slow_args_2,
                },
                is_loop_header: false,
                preds: 1,
            });
            ir.blocks[pre as usize].term = Term::CmpBranch {
                kind: CmpBranchKind::I32Imm(CmpOp::LeU, max_safe_limit as i32),
                a: limit,
                b: limit,
                then_bb: guard_bb,
                then_args: ValRange::EMPTY,
                else_bb: BlockId(hdr),
                else_args: entry_args,
            };
            ir.blocks[hdr as usize].preds = ir.blocks[hdr as usize].preds.saturating_add(1);
        } else {
            ir.blocks[pre as usize].term = Term::CmpBranch {
                kind: CmpBranchKind::I32Imm(CmpOp::LeU, max_safe_limit as i32),
                a: limit,
                b: limit,
                then_bb: fast_hdr,
                then_args: fast_entry_args,
                else_bb: BlockId(hdr),
                else_args: entry_args,
            };
        }
        for ext_b in extra_exit_preds {
            ir.blocks[ext_b as usize].preds = ir.blocks[ext_b as usize].preds.saturating_add(1);
            versioned_exits.insert(ext_b);
        }

        versioned_pres.insert(pre);
        versioned_exits.insert(exit_bb.0);
        for &(pb, pi) in proven_ops.keys() {
            match ir.blocks[pb as usize].insts[pi].op {
                Op::Load { addr, .. }
                | Op::Store { addr, .. }
                | Op::BoundsCheck { addr, .. }
                | Op::MemFillConst { dst: addr, .. } => {
                    versioned_slow_addrs.insert(addr);
                }
                Op::MemCopyConst { dst, src, .. } => {
                    versioned_slow_addrs.insert(dst);
                    versioned_slow_addrs.insert(src);
                }
                _ => {}
            }
        }
        for &b in &body {
            versioned_body_blocks.insert(b);
        }
        versioned_count += 1;
        versioned_any = true;
        if body.len() >= 3 {
            *versioned_diamond = true;
        }
    }

    Ok(versioned_any)
}

/// Dynamic preheader-guarded counted-loop BCE versioning against runtime `Op::MemSize << 16`.
///
/// Runs right after `rotate_counted_loops` so both originally bottom-tested loops (`body.len() == 1`,
/// e.g. Blot / `rustc` `do { ... } while (i < limit)`) and rotated/multi-block counted loops are
/// handled uniformly. Supports:
/// - Preheaders ending in `Term::Jump`, `Term::CmpBranch`, or `Term::BranchIf` (inserting a
///   lightweight dispatch block on the unique `pre -> hdr` edge).
/// - Loop-invariant non-zero array base pointers (`base + scale * idx + add`) and constant-stride
///   co-inductive pointer header params (`p_init`, `p += m * step` per iteration).
/// - Runtime 64-bit bounds checks against `Op::MemSize << 16` (exact up to full 4 GiB `memory32`,
///   consolidating bases that share `(scale, tail)` via `max_u32` into one check).
/// - Exact preservation of the original checked loop on the slow path whenever any guard fails.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DynBound {
    Const(u64),
    Affine {
        base: Option<Val>,
        scale: u64,
        add: u64,
    },
}

pub(super) fn version_dynamic_counted_loops(
    ir: &mut IrFunc,
    dom: &CfgDom,
    module: &X64Module,
    budget: Option<&CompileBudget>,
    non_wrap_scaled: &mut HashSet<Val>,
    skip_slow_addrs: &HashSet<Val>,
) -> Res<bool> {
    const DYN_VER_MAX_BLOCKS: usize = 8;
    const DYN_VER_MAX_INSTS: usize = 192;
    const DYN_VER_MAX_PER_FN: usize = 8;
    const DYN_VER_MAX_CHECK_GROUPS: usize = 4;

    if ir.blocks.len() <= 1 || dom.rpo.is_empty() || module.memory64 || module.memory.is_none() {
        return Ok(false);
    }

    // Discover natural loops by backedge `b -> s` where `dom.dominates(s, b)`.
    let mut loops_by_hdr: HashMap<u32, HashSet<u32>> = fx_map();
    for &b in &dom.rpo {
        let bp = dom.rpo_pos[b as usize];
        for &s in dom.succs(b) {
            if dom.rpo_pos[s as usize] <= bp && dom.dominates(s, b) {
                let body = loops_by_hdr.entry(s).or_insert_with(fx_set);
                body.insert(s);
                if body.insert(b) {
                    let mut wl = vec![b];
                    while let Some(cur) = wl.pop() {
                        for &p in dom.preds(cur) {
                            if body.insert(p) {
                                wl.push(p);
                            }
                        }
                    }
                }
            }
        }
    }
    if loops_by_hdr.is_empty() {
        return Ok(false);
    }

    let has_unchecked_mem = |set: &HashSet<u32>| -> bool {
        set.iter().any(|&b| {
            ir.blocks[b as usize].insts.iter().any(|ins| {
                matches!(
                    ins.op,
                    Op::Load { checked: false, .. }
                        | Op::Store { checked: false, .. }
                        | Op::BoundsCheck { .. }
                        | Op::MemCopyConst {
                            dst_checked: false,
                            ..
                        }
                        | Op::MemCopyConst {
                            src_checked: false,
                            ..
                        }
                        | Op::MemFillConst { checked: false, .. }
                )
            })
        })
    };

    let mut loops: Vec<(u32, Vec<u32>)> = loops_by_hdr
        .into_iter()
        .filter(|&(h, ref set)| {
            h != 0
                && !set.is_empty()
                && set.len() <= DYN_VER_MAX_BLOCKS
                && set
                    .iter()
                    .map(|&b| ir.blocks[b as usize].insts.len())
                    .sum::<usize>()
                    <= DYN_VER_MAX_INSTS
                && has_unchecked_mem(set)
        })
        .map(|(h, set)| {
            let mut v: Vec<u32> = set.into_iter().collect();
            v.sort_by_key(|&b| dom.rpo_pos[b as usize]);
            (h, v)
        })
        .collect();
    if loops.is_empty() {
        return Ok(false);
    }
    loops.sort_by_key(|(h, body)| (body.len(), *h));

    let mut def_block = vec![u32::MAX; ir.val_tys.len()];
    let mut def_inst: Vec<Option<Op>> = vec![None; ir.val_tys.len()];
    for (bi, bb) in ir.blocks.iter().enumerate() {
        for &p in &bb.params {
            def_block[p.0 as usize] = bi as u32;
        }
        for inst in &bb.insts {
            if let Some(r) = inst.res {
                def_block[r.0 as usize] = bi as u32;
                def_inst[r.0 as usize] = Some(inst.op);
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

    let mut versioned_any = false;
    let mut versioned_count = 0usize;
    let mut versioned_body_blocks: HashSet<u32> = fx_set();
    let mut versioned_pres: HashSet<u32> = fx_set();
    let mut versioned_exits: HashSet<u32> = fx_set();
    let mut ver_steps = 0usize;

    for (hdr, body) in loops {
        if versioned_count >= DYN_VER_MAX_PER_FN {
            break;
        }
        if let Some(bg) = budget {
            bg.check_deadline()?;
        }
        if body
            .iter()
            .any(|b| versioned_body_blocks.contains(b) || versioned_pres.contains(b))
            || versioned_exits.contains(&hdr)
        {
            continue;
        }
        let body_insts: usize = body
            .iter()
            .map(|&b| ir.blocks[b as usize].insts.len())
            .sum();
        if body_insts > DYN_VER_MAX_INSTS {
            continue;
        }

        let body_set: HashSet<u32> = body.iter().copied().collect();
        let outside_preds: Vec<u32> = dom
            .preds(hdr)
            .iter()
            .copied()
            .filter(|p| !body_set.contains(p))
            .collect();
        if outside_preds.len() != 1 {
            continue;
        }
        let pre = outside_preds[0];
        if versioned_body_blocks.contains(&pre) || versioned_pres.contains(&pre) {
            continue;
        }
        if !dom.dominates(pre, hdr) {
            continue;
        }
        // Extract unique `pre -> hdr` edge args (`Jump`, `BranchIf`, or `CmpBranch`).
        let entry_args: ValRange = match ir.blocks[pre as usize].term {
            Term::Jump { target, args } if target.0 == hdr => args,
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
            } if (then_bb.0 == hdr) ^ (else_bb.0 == hdr) => {
                if then_bb.0 == hdr {
                    then_args
                } else {
                    else_args
                }
            }
            _ => continue,
        };

        // Ensure body has no calls, memory.grow, br_table, or EH ops.
        let mut body_clean = true;
        for &bb_id in &body {
            let bb = &ir.blocks[bb_id as usize];
            if matches!(
                bb.term,
                Term::BrTable { .. }
                    | Term::ReturnCall { .. }
                    | Term::ReturnCallIndirect { .. }
                    | Term::CallCatch { .. }
                    | Term::CallIndirectCatch { .. }
                    | Term::ThrowActive
            ) {
                body_clean = false;
                break;
            }
            if bb.insts.iter().any(|ins| {
                matches!(
                    ins.op,
                    Op::Call { .. }
                        | Op::CallIndirect { .. }
                        | Op::MemGrow(_)
                        | Op::MemGrowIdx { .. }
                        | Op::ExnAlloc { .. }
                        | Op::ExnSetActive(_)
                        | Op::ExnGetActive
                        | Op::ExnClearActive
                        | Op::ExnGetTag(_)
                        | Op::ExnGetPayload { .. }
                        | Op::PgoFuncEnter(_)
                        | Op::PgoRecordCi { .. }
                ) || ins.op.is_gc_op()
            }) {
                body_clean = false;
                break;
            }
            bb.term.for_each_succ(&ir.br_tables, |s| {
                if !body_set.contains(&s.0) && s.0 == 0 {
                    body_clean = false;
                }
            });
            if !body_clean {
                break;
            }
        }
        if !body_clean {
            continue;
        }

        // Collect all backedges `(src_bb, args)` into `hdr`.
        let mut backedges: Vec<(u32, ValRange)> = Vec::new();
        for &bb_id in &body {
            match ir.blocks[bb_id as usize].term {
                Term::Jump { target, args } if target.0 == hdr => backedges.push((bb_id, args)),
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
                    if then_bb.0 == hdr {
                        backedges.push((bb_id, then_args));
                    }
                    if else_bb.0 == hdr {
                        backedges.push((bb_id, else_args));
                    }
                }
                _ => {}
            }
        }
        if backedges.is_empty() {
            continue;
        }

        let const_of = |v: Val, di: &[Option<Op>]| -> Option<u64> {
            match di[v.0 as usize] {
                Some(Op::ConstI32(c)) => Some(u64::from(c as u32)),
                _ => None,
            }
        };
        let is_inv_i32 = |v: Val, db: &[u32]| -> bool {
            let vi = v.0 as usize;
            if ir.val_tys[vi] != Ty::I32 {
                return false;
            }
            let b = db[vi];
            b != u32::MAX
                && !body_set.contains(&b)
                && !versioned_body_blocks.contains(&b)
                && dom.dominates(b, pre)
        };
        let const_step_of = |next_v: Val, base_v: Val, di: &[Option<Op>]| -> Option<u32> {
            match di[next_v.0 as usize] {
                Some(Op::I32BinImm(IntBinOp::Add, x, s))
                    if x == base_v && (1..=65_536).contains(&s) =>
                {
                    Some(s as u32)
                }
                Some(Op::I32Bin(IntBinOp::Add, x, y)) if x == base_v => {
                    const_of(y, di).and_then(|c| (1..=65_536).contains(&c).then_some(c as u32))
                }
                Some(Op::I32Bin(IntBinOp::Add, x, y)) if y == base_v => {
                    const_of(x, di).and_then(|c| (1..=65_536).contains(&c).then_some(c as u32))
                }
                _ => None,
            }
        };

        #[derive(Clone, Copy)]
        enum LimitSpec {
            Val(Val),
            Const(u32),
        }

        // Identify Mode A (bottom-tested: unique latch branches `idx_next < limit -> hdr | exit`)
        // or Mode B (top-tested: `body.len() >= 2`, `hdr` branches `idx < limit -> body_entry | exit`).
        let mut is_bottom_tested = false;
        let mut ctrl_bb = hdr;
        let mut exit_bb = BlockId(0);
        let mut exit_args = ValRange::EMPTY;
        let mut exit_on_else = true;
        let mut idx_pos = usize::MAX;
        let mut limit_spec = LimitSpec::Const(0);
        let mut is_signed = false;
        let mut is_inclusive = false;
        let mut exact_step: Option<u32> = None;

        // Try Mode A (bottom-tested) when there is a single backedge `latch -> hdr | exit_bb`.
        if backedges.len() == 1 {
            let (latch, be_args) = backedges[0];
            if let Term::CmpBranch {
                kind,
                a,
                b,
                then_bb,
                then_args,
                else_bb,
                else_args,
            } = ir.blocks[latch as usize].term
                && ((then_bb.0 == hdr && !body_set.contains(&else_bb.0) && else_bb.0 != 0)
                    || (else_bb.0 == hdr && !body_set.contains(&then_bb.0) && then_bb.0 != 0))
            {
                let stay_on_then = then_bb.0 == hdr;
                let parsed: Option<(Val, LimitSpec, bool, bool)> = match kind {
                    CmpBranchKind::I32(cop) => {
                        let ec = if stay_on_then { cop } else { cop.invert_int() };
                        match ec {
                            CmpOp::LtU => Some((a, LimitSpec::Val(b), false, false)),
                            CmpOp::GtU => Some((b, LimitSpec::Val(a), false, false)),
                            CmpOp::LeU => Some((a, LimitSpec::Val(b), false, true)),
                            CmpOp::GeU => Some((b, LimitSpec::Val(a), false, true)),
                            CmpOp::LtS => Some((a, LimitSpec::Val(b), true, false)),
                            CmpOp::GtS => Some((b, LimitSpec::Val(a), true, false)),
                            CmpOp::LeS => Some((a, LimitSpec::Val(b), true, true)),
                            CmpOp::GeS => Some((b, LimitSpec::Val(a), true, true)),
                            _ => None,
                        }
                    }
                    CmpBranchKind::I32Imm(cop, imm) => {
                        let ec = if stay_on_then { cop } else { cop.invert_int() };
                        match ec {
                            CmpOp::LtU if (imm as u32) >= 1 => {
                                Some((a, LimitSpec::Const(imm as u32), false, false))
                            }
                            CmpOp::LeU => Some((a, LimitSpec::Const(imm as u32), false, true)),
                            CmpOp::LtS if imm >= 1 => {
                                Some((a, LimitSpec::Const(imm as u32), true, false))
                            }
                            CmpOp::LeS if imm >= 0 => {
                                Some((a, LimitSpec::Const(imm as u32), true, true))
                            }
                            _ => None,
                        }
                    }
                    _ => None,
                };
                if let Some((idx_next, lim, signed, inclusive)) = parsed {
                    let lim_ok = match lim {
                        LimitSpec::Val(lv) => is_inv_i32(lv, &def_block),
                        LimitSpec::Const(c) => {
                            (inclusive || c >= 1) && (!signed || c <= i32::MAX as u32)
                        }
                    };
                    if lim_ok {
                        let be_sl = ir.pool_slice(be_args);
                        let ent_sl = ir.pool_slice(entry_args);
                        if let Some(pos) = be_sl.iter().position(|&v| v == idx_next)
                            && pos < ir.blocks[hdr as usize].params.len()
                            && pos < ent_sl.len()
                        {
                            let cand_idx = ir.blocks[hdr as usize].params[pos];
                            if ir.val_tys[cand_idx.0 as usize] == Ty::I32 {
                                let step_opt = const_step_of(idx_next, cand_idx, &def_inst);
                                if !signed || step_opt.is_some() {
                                    is_bottom_tested = true;
                                    ctrl_bb = latch;
                                    exit_on_else = stay_on_then;
                                    exit_bb = if stay_on_then { else_bb } else { then_bb };
                                    exit_args = if stay_on_then { else_args } else { then_args };
                                    idx_pos = pos;
                                    limit_spec = lim;
                                    is_signed = signed;
                                    is_inclusive = inclusive;
                                    exact_step = step_opt;
                                }
                            }
                        }
                    }
                }
            }
        }

        // Fall back to Mode B (top-tested multi-block loop, `body.len() >= 2`).
        if idx_pos == usize::MAX
            && body.len() >= 2
            && let Term::CmpBranch {
                kind,
                a,
                b,
                then_bb,
                then_args,
                else_bb,
                else_args,
            } = ir.blocks[hdr as usize].term
        {
            let then_in = body_set.contains(&then_bb.0);
            let else_in = body_set.contains(&else_bb.0);
            if then_in != else_in {
                let body_on_then = then_in;
                let (body_entry, ex_bb, ex_args) = if body_on_then {
                    (then_bb.0, else_bb, else_args)
                } else {
                    (else_bb.0, then_bb, then_args)
                };
                if body_entry != hdr
                    && dom.preds(body_entry).len() == 1
                    && dom.preds(body_entry)[0] == hdr
                    && ex_bb.0 != 0
                {
                    let parsed: Option<(Val, LimitSpec, bool, bool)> = match kind {
                        CmpBranchKind::I32(cop) => {
                            let ec = if body_on_then { cop } else { cop.invert_int() };
                            match ec {
                                CmpOp::LtU => Some((a, LimitSpec::Val(b), false, false)),
                                CmpOp::GtU => Some((b, LimitSpec::Val(a), false, false)),
                                CmpOp::LeU => Some((a, LimitSpec::Val(b), false, true)),
                                CmpOp::GeU => Some((b, LimitSpec::Val(a), false, true)),
                                CmpOp::LtS => Some((a, LimitSpec::Val(b), true, false)),
                                CmpOp::GtS => Some((b, LimitSpec::Val(a), true, false)),
                                CmpOp::LeS => Some((a, LimitSpec::Val(b), true, true)),
                                CmpOp::GeS => Some((b, LimitSpec::Val(a), true, true)),
                                _ => None,
                            }
                        }
                        CmpBranchKind::I32Imm(cop, imm) => {
                            let ec = if body_on_then { cop } else { cop.invert_int() };
                            match ec {
                                CmpOp::LtU if (imm as u32) >= 1 => {
                                    Some((a, LimitSpec::Const(imm as u32), false, false))
                                }
                                CmpOp::LeU => Some((a, LimitSpec::Const(imm as u32), false, true)),
                                CmpOp::LtS if imm >= 1 => {
                                    Some((a, LimitSpec::Const(imm as u32), true, false))
                                }
                                CmpOp::LeS if imm >= 0 => {
                                    Some((a, LimitSpec::Const(imm as u32), true, true))
                                }
                                _ => None,
                            }
                        }
                        _ => None,
                    };
                    if let Some((cand_idx, lim, signed, inclusive)) = parsed {
                        let lim_ok = match lim {
                            LimitSpec::Val(lv) => is_inv_i32(lv, &def_block),
                            LimitSpec::Const(c) => {
                                (inclusive || c >= 1) && (!signed || c <= i32::MAX as u32)
                            }
                        };
                        let ent_sl = ir.pool_slice(entry_args);
                        if lim_ok
                            && let Some(pos) = ir.blocks[hdr as usize]
                                .params
                                .iter()
                                .position(|&p| p == cand_idx)
                            && pos < ent_sl.len()
                            && ir.val_tys[cand_idx.0 as usize] == Ty::I32
                        {
                            let mut same_step: Option<u32> = None;
                            let mut all_const_step = true;
                            for &(_, be_args) in &backedges {
                                let sl = ir.pool_slice(be_args);
                                let st = (pos < sl.len())
                                    .then(|| const_step_of(sl[pos], cand_idx, &def_inst))
                                    .flatten();
                                match (same_step, st) {
                                    (None, Some(s)) => same_step = Some(s),
                                    (Some(s0), Some(s1)) if s0 == s1 => {}
                                    _ => {
                                        all_const_step = false;
                                        same_step = None;
                                        break;
                                    }
                                }
                            }
                            if !signed || all_const_step {
                                is_bottom_tested = false;
                                ctrl_bb = hdr;
                                exit_on_else = body_on_then;
                                exit_bb = ex_bb;
                                exit_args = ex_args;
                                idx_pos = pos;
                                limit_spec = lim;
                                is_signed = signed;
                                is_inclusive = inclusive;
                                exact_step = if all_const_step { same_step } else { None };
                            }
                        }
                    }
                }
            }
        }

        if idx_pos == usize::MAX {
            continue;
        }
        let idx = ir.blocks[hdr as usize].params[idx_pos];
        let entry_args_vec: Vec<Val> = ir.pool_slice(entry_args).to_vec();
        let init_idx = entry_args_vec[idx_pos];
        if ir.val_tys[init_idx.0 as usize] != Ty::I32 {
            continue;
        }

        // Discover co-inductive constant-stride header params `p += m * step` (when `exact_step` is known).
        let mut bounds: HashMap<Val, DynBound> = fx_map();
        let mut co_ind_vals: HashSet<Val> = fx_set();
        bounds.insert(
            idx,
            DynBound::Affine {
                base: None,
                scale: 1,
                add: 0,
            },
        );
        if let Some(step) = exact_step {
            for (pi, &hp) in ir.blocks[hdr as usize].params.iter().enumerate() {
                if pi == idx_pos
                    || ir.val_tys[hp.0 as usize] != Ty::I32
                    || pi >= entry_args_vec.len()
                {
                    continue;
                }
                let p_init = entry_args_vec[pi];
                let mut same_stride: Option<u32> = None;
                let mut ok = true;
                for &(_, be_args) in &backedges {
                    let sl = ir.pool_slice(be_args);
                    let st = (pi < sl.len())
                        .then(|| const_step_of(sl[pi], hp, &def_inst))
                        .flatten();
                    match (same_stride, st) {
                        (None, Some(s)) if s % step == 0 => same_stride = Some(s),
                        (Some(s0), Some(s1)) if s0 == s1 => {}
                        _ => {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok && let Some(stride_p) = same_stride {
                    let m = u64::from(stride_p / step);
                    if (1..=65_536).contains(&m) {
                        if let Some(c) = const_of(p_init, &def_inst) {
                            bounds.insert(
                                hp,
                                DynBound::Affine {
                                    base: None,
                                    scale: m,
                                    add: c,
                                },
                            );
                            co_ind_vals.insert(hp);
                        } else if is_inv_i32(p_init, &def_block) {
                            bounds.insert(
                                hp,
                                DynBound::Affine {
                                    base: Some(p_init),
                                    scale: m,
                                    add: 0,
                                },
                            );
                            co_ind_vals.insert(hp);
                        }
                    }
                }
            }
        }

        // Propagate monotone non-wrapping affine bounds and identify provably in-bounds memory ops.
        #[derive(Clone, Copy)]
        enum DynProvenOp {
            LoadStore,
            MemCopy { dst: bool, src: bool },
            MemFill,
            BoundsCheck,
        }
        let mut proven_ops: HashMap<(u32, usize), DynProvenOp> = fx_map();
        let mut depends_on_co_ind: HashSet<Val> = co_ind_vals.clone();
        let mut used_co_ind = false;
        // Key: `(base, scale)` -> `max_tail = max(add + end_off)`.
        let mut req_by_base_scale: HashMap<(Option<Val>, u64), u64> = fx_map();

        let get_dyn_bound = |v: Val, bmap: &HashMap<Val, DynBound>| -> Option<DynBound> {
            if let Some(&b) = bmap.get(&v) {
                return Some(b);
            }
            const_of(v, &def_inst).map(DynBound::Const)
        };

        let mut record_req = |bnd: DynBound, end_off: u64, uses_co: bool| -> bool {
            if end_off == 0 || end_off > u64::from(u32::MAX) {
                return false;
            }
            match bnd {
                DynBound::Const(c) => {
                    let Some(tail) = c.checked_add(end_off) else {
                        return false;
                    };
                    if tail > u64::from(u32::MAX) + 1 {
                        return false;
                    }
                    let e = req_by_base_scale.entry((None, 0)).or_insert(0);
                    *e = (*e).max(tail);
                    true
                }
                DynBound::Affine { base, scale, add } => {
                    let Some(tail) = add.checked_add(end_off) else {
                        return false;
                    };
                    if tail > u64::from(u32::MAX) + 1 {
                        return false;
                    }
                    if uses_co {
                        used_co_ind = true;
                    }
                    let e = req_by_base_scale.entry((base, scale)).or_insert(0);
                    *e = (*e).max(tail);
                    true
                }
            }
        };

        for &bb_id in &body {
            if !is_bottom_tested && bb_id == hdr {
                continue;
            }
            for (ii, inst) in ir.blocks[bb_id as usize].insts.iter().enumerate() {
                if let Some(res) = inst.res
                    && ir.val_tys[res.0 as usize] == Ty::I32
                {
                    let (computed, from_co): (Option<DynBound>, bool) = match inst.op {
                        Op::ConstI32(c) => (Some(DynBound::Const(u64::from(c as u32))), false),
                        Op::Copy(x) => (get_dyn_bound(x, &bounds), depends_on_co_ind.contains(&x)),
                        Op::I32BinImm(IntBinOp::Add, x, imm) if imm >= 0 => {
                            let k = imm as u64;
                            let co = depends_on_co_ind.contains(&x);
                            let b = match get_dyn_bound(x, &bounds) {
                                Some(DynBound::Const(c)) => c
                                    .checked_add(k)
                                    .filter(|&v| v <= u64::from(u32::MAX))
                                    .map(DynBound::Const),
                                Some(DynBound::Affine { base, scale, add }) => add
                                    .checked_add(k)
                                    .filter(|&na| na <= u64::from(u32::MAX))
                                    .map(|na| DynBound::Affine {
                                        base,
                                        scale,
                                        add: na,
                                    }),
                                None if is_inv_i32(x, &def_block) => Some(DynBound::Affine {
                                    base: Some(x),
                                    scale: 0,
                                    add: k,
                                }),
                                None => None,
                            };
                            (b, co)
                        }
                        Op::I32Bin(IntBinOp::Add, x, y) => {
                            if let Some(k) = const_of(y, &def_inst)
                                && k <= i32::MAX as u64
                            {
                                let co = depends_on_co_ind.contains(&x);
                                let b = match get_dyn_bound(x, &bounds) {
                                    Some(DynBound::Const(c)) => c
                                        .checked_add(k)
                                        .filter(|&v| v <= u64::from(u32::MAX))
                                        .map(DynBound::Const),
                                    Some(DynBound::Affine { base, scale, add }) => add
                                        .checked_add(k)
                                        .filter(|&na| na <= u64::from(u32::MAX))
                                        .map(|na| DynBound::Affine {
                                            base,
                                            scale,
                                            add: na,
                                        }),
                                    None => None,
                                };
                                (b, co)
                            } else if let Some(k) = const_of(x, &def_inst)
                                && k <= i32::MAX as u64
                            {
                                let co = depends_on_co_ind.contains(&y);
                                let b = match get_dyn_bound(y, &bounds) {
                                    Some(DynBound::Const(c)) => c
                                        .checked_add(k)
                                        .filter(|&v| v <= u64::from(u32::MAX))
                                        .map(DynBound::Const),
                                    Some(DynBound::Affine { base, scale, add }) => add
                                        .checked_add(k)
                                        .filter(|&na| na <= u64::from(u32::MAX))
                                        .map(|na| DynBound::Affine {
                                            base,
                                            scale,
                                            add: na,
                                        }),
                                    None => None,
                                };
                                (b, co)
                            } else if let Some(DynBound::Affine {
                                base: None,
                                scale,
                                add,
                            }) = get_dyn_bound(y, &bounds)
                                && is_inv_i32(x, &def_block)
                            {
                                (
                                    Some(DynBound::Affine {
                                        base: Some(x),
                                        scale,
                                        add,
                                    }),
                                    depends_on_co_ind.contains(&y),
                                )
                            } else if let Some(DynBound::Affine {
                                base: None,
                                scale,
                                add,
                            }) = get_dyn_bound(x, &bounds)
                                && is_inv_i32(y, &def_block)
                            {
                                (
                                    Some(DynBound::Affine {
                                        base: Some(y),
                                        scale,
                                        add,
                                    }),
                                    depends_on_co_ind.contains(&x),
                                )
                            } else {
                                (None, false)
                            }
                        }
                        Op::I32BinImm(IntBinOp::Shl, x, imm) => {
                            let sh = (imm as u32) & 31;
                            let co = depends_on_co_ind.contains(&x);
                            let b = if sh == 0 {
                                get_dyn_bound(x, &bounds)
                            } else if sh <= 8 {
                                match get_dyn_bound(x, &bounds) {
                                    Some(DynBound::Const(c)) => c
                                        .checked_shl(sh)
                                        .filter(|&v| v <= u64::from(u32::MAX))
                                        .map(DynBound::Const),
                                    Some(DynBound::Affine {
                                        base: None,
                                        scale,
                                        add,
                                    }) => scale
                                        .checked_shl(sh)
                                        .filter(|&ns| ns <= 65_536)
                                        .and_then(|ns| {
                                            add.checked_shl(sh)
                                                .filter(|&na| na <= u64::from(u32::MAX))
                                                .map(|na| DynBound::Affine {
                                                    base: None,
                                                    scale: ns,
                                                    add: na,
                                                })
                                        }),
                                    _ => None,
                                }
                            } else {
                                None
                            };
                            (b, co)
                        }
                        Op::I32BinImm(IntBinOp::Mul, x, imm) if (1..=256).contains(&imm) => {
                            let mult = imm as u64;
                            let co = depends_on_co_ind.contains(&x);
                            let b = match get_dyn_bound(x, &bounds) {
                                Some(DynBound::Const(c)) => c
                                    .checked_mul(mult)
                                    .filter(|&v| v <= u64::from(u32::MAX))
                                    .map(DynBound::Const),
                                Some(DynBound::Affine {
                                    base: None,
                                    scale,
                                    add,
                                }) => scale.checked_mul(mult).filter(|&ns| ns <= 65_536).and_then(
                                    |ns| {
                                        add.checked_mul(mult)
                                            .filter(|&na| na <= u64::from(u32::MAX))
                                            .map(|na| DynBound::Affine {
                                                base: None,
                                                scale: ns,
                                                add: na,
                                            })
                                    },
                                ),
                                _ => None,
                            };
                            (b, co)
                        }
                        Op::I32BinImm(IntBinOp::And, _, mask) => {
                            (Some(DynBound::Const(u64::from(mask as u32))), false)
                        }
                        Op::I32Bin(IntBinOp::And, x, y) => (
                            const_of(y, &def_inst)
                                .or_else(|| const_of(x, &def_inst))
                                .map(DynBound::Const),
                            false,
                        ),
                        _ => (None, false),
                    };
                    if let Some(b) = computed {
                        bounds.insert(res, b);
                        if from_co {
                            depends_on_co_ind.insert(res);
                        }
                    }
                }

                match inst.op {
                    Op::Load {
                        kind,
                        addr,
                        offset,
                        checked: false,
                    } => {
                        let end_off = offset.saturating_add(kind.bytes());
                        if let Some(bnd) = get_dyn_bound(addr, &bounds)
                            && record_req(bnd, end_off, depends_on_co_ind.contains(&addr))
                        {
                            proven_ops.insert((bb_id, ii), DynProvenOp::LoadStore);
                        }
                    }
                    Op::Store {
                        kind,
                        addr,
                        offset,
                        checked: false,
                        ..
                    } => {
                        let end_off = offset.saturating_add(kind.bytes());
                        if let Some(bnd) = get_dyn_bound(addr, &bounds)
                            && record_req(bnd, end_off, depends_on_co_ind.contains(&addr))
                        {
                            proven_ops.insert((bb_id, ii), DynProvenOp::LoadStore);
                        }
                    }
                    Op::MemCopyConst {
                        dst,
                        src,
                        len,
                        dst_checked,
                        src_checked,
                    } if !dst_checked || !src_checked => {
                        let end_off = u64::from(len);
                        let p_dst = !dst_checked
                            && get_dyn_bound(dst, &bounds).is_some_and(|b| {
                                record_req(b, end_off, depends_on_co_ind.contains(&dst))
                            });
                        let p_src = !src_checked
                            && get_dyn_bound(src, &bounds).is_some_and(|b| {
                                record_req(b, end_off, depends_on_co_ind.contains(&src))
                            });
                        if p_dst || p_src {
                            proven_ops.insert(
                                (bb_id, ii),
                                DynProvenOp::MemCopy {
                                    dst: p_dst,
                                    src: p_src,
                                },
                            );
                        }
                    }
                    Op::MemFillConst {
                        dst,
                        len,
                        checked: false,
                        ..
                    } => {
                        if let Some(bnd) = get_dyn_bound(dst, &bounds)
                            && record_req(bnd, u64::from(len), depends_on_co_ind.contains(&dst))
                        {
                            proven_ops.insert((bb_id, ii), DynProvenOp::MemFill);
                        }
                    }
                    Op::BoundsCheck { addr, end_off, .. } => {
                        if let Some(bnd) = get_dyn_bound(addr, &bounds)
                            && record_req(bnd, end_off, depends_on_co_ind.contains(&addr))
                        {
                            proven_ops.insert((bb_id, ii), DynProvenOp::BoundsCheck);
                        }
                    }
                    _ => {}
                }
            }
        }

        if proven_ops.is_empty() || req_by_base_scale.is_empty() {
            continue;
        }
        if !skip_slow_addrs.is_empty()
            && proven_ops
                .keys()
                .all(|&(pb, pi)| match ir.blocks[pb as usize].insts[pi].op {
                    Op::Load { addr, .. }
                    | Op::Store { addr, .. }
                    | Op::BoundsCheck { addr, .. }
                    | Op::MemFillConst { dst: addr, .. } => skip_slow_addrs.contains(&addr),
                    Op::MemCopyConst { dst, src, .. } => {
                        skip_slow_addrs.contains(&dst) && skip_slow_addrs.contains(&src)
                    }
                    _ => false,
                })
        {
            continue;
        }

        // Consolidate checks: bases sharing the exact same `(scale, tail)` combine via `max_u32`.
        let mut grouped: Vec<(Vec<Val>, u64, u64)> = Vec::new();
        let mut req_list: Vec<((Option<Val>, u64), u64)> = req_by_base_scale.into_iter().collect();
        req_list.sort_by_key(|&((b, sc), tail)| (sc, tail, b.map_or(0, |v| v.0 + 1)));
        for ((base_opt, scale), tail) in req_list {
            match base_opt {
                Some(bv) => {
                    if let Some(g) = grouped
                        .iter_mut()
                        .find(|g| !g.0.is_empty() && g.1 == scale && g.2 == tail)
                    {
                        if !g.0.contains(&bv) {
                            g.0.push(bv);
                        }
                    } else {
                        grouped.push((vec![bv], scale, tail));
                    }
                }
                None => {
                    grouped.push((Vec::new(), scale, tail));
                }
            }
        }
        if grouped.len() > DYN_VER_MAX_CHECK_GROUPS {
            continue;
        }

        // Check if any value defined inside `body_set` escapes to blocks outside `body_set`.
        let mut has_inner_exit = false;
        for &bb_id in &body {
            if bb_id != ctrl_bb {
                if matches!(ir.blocks[bb_id as usize].term, Term::Return { .. }) {
                    has_inner_exit = true;
                }
                ir.blocks[bb_id as usize]
                    .term
                    .for_each_succ(&ir.br_tables, |s| {
                        if !body_set.contains(&s.0) {
                            has_inner_exit = true;
                        }
                    });
            }
        }
        let single_exit_bb = exit_bb.0 != 0
            && !versioned_body_blocks.contains(&exit_bb.0)
            && !versioned_exits.contains(&exit_bb.0)
            && dom.preds(exit_bb.0).len() == 1
            && dom.preds(exit_bb.0)[0] == ctrl_bb;
        let can_promote_exit = single_exit_bb && !has_inner_exit;

        let mut promoted_ctrl_vals: Vec<Val> = Vec::new();
        let mut rewrite_blocks: Vec<usize> = Vec::new();
        let mut outside_ok = true;
        for b_idx in 0..ir.blocks.len() {
            ver_steps += 1;
            if let Some(bg) = budget
                && ver_steps >= 4096
            {
                ver_steps = 0;
                bg.check_deadline()?;
            }
            if body_set.contains(&(b_idx as u32)) {
                continue;
            }
            let mut block_uses_body = false;
            let check_one = |v: Val,
                             outside_ok: &mut bool,
                             block_uses_body: &mut bool,
                             promoted: &mut Vec<Val>| {
                if !*outside_ok {
                    return;
                }
                let db = def_block[v.0 as usize];
                if db != u32::MAX && body_set.contains(&db) {
                    if !can_promote_exit || db != ctrl_bb || !dom.dominates(exit_bb.0, b_idx as u32)
                    {
                        *outside_ok = false;
                        return;
                    }
                    *block_uses_body = true;
                    if !promoted.contains(&v) {
                        promoted.push(v);
                    }
                }
            };
            for inst in &ir.blocks[b_idx].insts {
                inst.op.for_each_use(&ir.val_pool, |v| {
                    check_one(
                        v,
                        &mut outside_ok,
                        &mut block_uses_body,
                        &mut promoted_ctrl_vals,
                    );
                });
                if !outside_ok {
                    break;
                }
            }
            if outside_ok {
                ir.blocks[b_idx]
                    .term
                    .for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                        check_one(
                            v,
                            &mut outside_ok,
                            &mut block_uses_body,
                            &mut promoted_ctrl_vals,
                        );
                    });
            }
            if !outside_ok {
                break;
            }
            if block_uses_body {
                rewrite_blocks.push(b_idx);
            }
        }
        if !outside_ok {
            continue;
        }

        // Decide whether we can use exact power-of-2 mask `max_idx = (limit - 1) & !(step - 1)`.
        let exact_pow2_step = exact_step.filter(|&st| {
            st >= 2 && st.is_power_of_two() && const_of(init_idx, &def_inst) == Some(0)
        });
        let need_step_cap_guard = !is_signed
            && ((used_co_ind && exact_step.is_some_and(|st| st > 1)) || exact_pow2_step.is_some());
        let step_for_cap = exact_step.unwrap_or(1);

        // Estimate added blocks, values, and pool entries BEFORE mutating IR.
        let max_guard_blocks = 3 + usize::from(is_signed) + grouped.len();
        let added_body_vals: usize = body
            .iter()
            .map(|&b| {
                ir.blocks[b as usize].params.len()
                    + ir.blocks[b as usize]
                        .insts
                        .iter()
                        .filter(|ins| ins.res.is_some())
                        .count()
            })
            .sum::<usize>();
        let est_guard_vals = 16 + grouped.len() * 8 + promoted_ctrl_vals.len();
        let mut needed_pool = (entry_args.len as usize) * (max_guard_blocks + 2);
        for &bb_id in &body {
            for ins in &ir.blocks[bb_id as usize].insts {
                if let Op::SlpWideChain { args, .. } | Op::SimdOuterLoop { args, .. } = ins.op {
                    needed_pool += args.len as usize;
                }
            }
            match ir.blocks[bb_id as usize].term {
                Term::Jump { args, .. } => needed_pool += args.len as usize,
                Term::BranchIf {
                    then_args,
                    else_args,
                    ..
                }
                | Term::CmpBranch {
                    then_args,
                    else_args,
                    ..
                } => needed_pool += (then_args.len as usize) + (else_args.len as usize),
                Term::Return { vals } => needed_pool += vals.len as usize,
                Term::ReturnCall { args, .. } | Term::ReturnCallIndirect { args, .. } => {
                    needed_pool += args.len as usize;
                }
                _ => {}
            }
        }
        if !promoted_ctrl_vals.is_empty() {
            needed_pool += (exit_args.len as usize) + 2 * promoted_ctrl_vals.len();
        }
        if ir.blocks.len() + body.len() + max_guard_blocks > MAX_BLOCKS_PER_FN
            || ir.val_tys.len() + added_body_vals + est_guard_vals > MAX_IR_VALS_PER_FN
            || ir.val_pool.len() + needed_pool > MAX_VAL_POOL_PER_FN
        {
            continue;
        }

        let Ok(fast_entry_args) = ir.push_pool(&entry_args_vec) else {
            continue;
        };
        let ctrl_exit_args_new: Option<ValRange> = if promoted_ctrl_vals.is_empty() {
            None
        } else {
            let mut v = Vec::with_capacity((exit_args.len as usize) + promoted_ctrl_vals.len());
            v.extend_from_slice(ir.pool_slice(exit_args));
            v.extend_from_slice(&promoted_ctrl_vals);
            let Ok(hr) = ir.push_pool(&v) else {
                continue;
            };
            Some(hr)
        };

        // Clone `body` into `fast_*` blocks with proven bounds checks elided.
        let base_new_block = ir.blocks.len() as u32;
        let mut block_map: HashMap<u32, BlockId> = fx_map_cap(body.len());
        for (i, &old_b) in body.iter().enumerate() {
            block_map.insert(old_b, BlockId(base_new_block + i as u32));
        }
        let mut val_map: HashMap<Val, Val> = fx_map_cap(added_body_vals);
        let mut new_params_per_block: Vec<Vec<Val>> = Vec::with_capacity(body.len());
        for &old_b in &body {
            let new_b = block_map[&old_b].0;
            let old_params: Vec<Val> = ir.blocks[old_b as usize].params.clone();
            let mut nparams = Vec::with_capacity(old_params.len());
            for p in old_params {
                let np = ir.push_val(ir.val_tys[p.0 as usize]);
                def_block.push(new_b);
                def_inst.push(None);
                val_map.insert(p, np);
                nparams.push(np);
            }
            new_params_per_block.push(nparams);
            let old_res_list: Vec<Val> = ir.blocks[old_b as usize]
                .insts
                .iter()
                .filter_map(|ins| ins.res)
                .collect();
            for r in old_res_list {
                let nr = ir.push_val(ir.val_tys[r.0 as usize]);
                def_block.push(new_b);
                def_inst.push(None);
                val_map.insert(r, nr);
            }
        }

        let map_val = |v: Val| -> Val { val_map.get(&v).copied().unwrap_or(v) };
        let map_range = |ir: &mut IrFunc, r: ValRange, extra: &[Val]| -> Res<ValRange> {
            if r.len == 0 && extra.is_empty() {
                return Ok(ValRange::EMPTY);
            }
            let mut v = Vec::with_capacity((r.len as usize) + extra.len());
            for &x in ir.pool_slice(r) {
                v.push(map_val(x));
            }
            for &x in extra {
                v.push(map_val(x));
            }
            ir.push_pool(&v)
        };

        let mut fast_blocks: Vec<Block> = Vec::with_capacity(body.len());
        let mut extra_exit_preds: Vec<u32> = Vec::new();
        for (bi_idx, &old_b) in body.iter().enumerate() {
            let old_insts = ir.blocks[old_b as usize].insts.clone();
            let old_term = ir.blocks[old_b as usize].term;
            let old_preds = ir.blocks[old_b as usize].preds;
            let mut fast_insts = Vec::with_capacity(old_insts.len());
            for (ii, mut inst) in old_insts.into_iter().enumerate() {
                let orig_op = inst.op;
                if let Some(r) = inst.res {
                    inst.res = Some(val_map[&r]);
                }
                remap_op_uses_map(&mut inst.op, &val_map);
                if let Op::SlpWideChain { args, .. } | Op::SimdOuterLoop { args, .. } = &mut inst.op
                {
                    *args = map_range(ir, *args, &[])?;
                }
                // Mark provably non-wrapping `idx << 1..=3` in fast loop for SIB folding.
                if (is_bottom_tested || old_b != hdr)
                    && let Some(nr) = inst.res
                    && let Some(&DynBound::Affine {
                        base: None,
                        scale,
                        add,
                    }) = bounds.get(&ir.blocks[old_b as usize].insts[ii].res.unwrap())
                    && scale > 0
                    && add == 0
                {
                    let is_shift = matches!(
                        orig_op,
                        Op::I32BinImm(IntBinOp::Shl, _, imm) if (1..=3).contains(&((imm as u32) & 31))
                    ) || matches!(
                        orig_op,
                        Op::I32BinImm(IntBinOp::Mul, _, 2 | 4 | 8)
                    );
                    if is_shift && grouped.iter().any(|(_, g_sc, _)| *g_sc >= scale) {
                        non_wrap_scaled.insert(nr);
                    }
                }
                if (is_bottom_tested || old_b != hdr)
                    && let Some(&proven) = proven_ops.get(&(old_b, ii))
                {
                    match (proven, &mut inst.op) {
                        (DynProvenOp::LoadStore, Op::Load { checked, .. })
                        | (DynProvenOp::LoadStore, Op::Store { checked, .. }) => {
                            *checked = true;
                        }
                        (
                            DynProvenOp::MemCopy {
                                dst: p_dst,
                                src: p_src,
                            },
                            Op::MemCopyConst {
                                dst_checked,
                                src_checked,
                                ..
                            },
                        ) => {
                            if p_dst {
                                *dst_checked = true;
                            }
                            if p_src {
                                *src_checked = true;
                            }
                        }
                        (DynProvenOp::MemFill, Op::MemFillConst { checked, .. }) => {
                            *checked = true;
                        }
                        (DynProvenOp::BoundsCheck, Op::BoundsCheck { .. }) => {
                            continue;
                        }
                        _ => {}
                    }
                }
                if let Some(nr) = inst.res {
                    def_inst[nr.0 as usize] = Some(inst.op);
                }
                fast_insts.push(inst);
            }

            let fast_term = match old_term {
                Term::Jump { target, args } => {
                    if let Some(&mapped) = block_map.get(&target.0) {
                        Term::Jump {
                            target: mapped,
                            args: map_range(ir, args, &[])?,
                        }
                    } else {
                        extra_exit_preds.push(target.0);
                        Term::Jump {
                            target,
                            args: map_range(ir, args, &[])?,
                        }
                    }
                }
                Term::BranchIf {
                    cond,
                    then_bb: tb,
                    then_args: ta,
                    else_bb: eb,
                    else_args: ea,
                } => {
                    let ntb = if let Some(&mapped) = block_map.get(&tb.0) {
                        mapped
                    } else {
                        extra_exit_preds.push(tb.0);
                        tb
                    };
                    let neb = if let Some(&mapped) = block_map.get(&eb.0) {
                        mapped
                    } else {
                        extra_exit_preds.push(eb.0);
                        eb
                    };
                    Term::BranchIf {
                        cond: map_val(cond),
                        then_bb: ntb,
                        then_args: map_range(ir, ta, &[])?,
                        else_bb: neb,
                        else_args: map_range(ir, ea, &[])?,
                    }
                }
                Term::CmpBranch {
                    kind,
                    a: ca,
                    b: cb,
                    then_bb: tb,
                    then_args: ta,
                    else_bb: eb,
                    else_args: ea,
                } => {
                    let na = map_val(ca);
                    let nb =
                        if matches!(kind, CmpBranchKind::I32Imm(..) | CmpBranchKind::I64Imm(..)) {
                            na
                        } else {
                            map_val(cb)
                        };
                    let (ntb, nta) = if let Some(&mapped) = block_map.get(&tb.0) {
                        (mapped, map_range(ir, ta, &[])?)
                    } else {
                        extra_exit_preds.push(tb.0);
                        let extra = if old_b == ctrl_bb && tb == exit_bb {
                            promoted_ctrl_vals.as_slice()
                        } else {
                            &[]
                        };
                        (tb, map_range(ir, ta, extra)?)
                    };
                    let (neb, nea) = if let Some(&mapped) = block_map.get(&eb.0) {
                        (mapped, map_range(ir, ea, &[])?)
                    } else {
                        extra_exit_preds.push(eb.0);
                        let extra = if old_b == ctrl_bb && eb == exit_bb {
                            promoted_ctrl_vals.as_slice()
                        } else {
                            &[]
                        };
                        (eb, map_range(ir, ea, extra)?)
                    };
                    Term::CmpBranch {
                        kind,
                        a: na,
                        b: nb,
                        then_bb: ntb,
                        then_args: nta,
                        else_bb: neb,
                        else_args: nea,
                    }
                }
                Term::Return { vals } => Term::Return {
                    vals: map_range(ir, vals, &[])?,
                },
                Term::ReturnCall { func, args } => Term::ReturnCall {
                    func,
                    args: map_range(ir, args, &[])?,
                },
                Term::ReturnCallIndirect { ci_id, idx, args } => Term::ReturnCallIndirect {
                    ci_id,
                    idx: map_val(idx),
                    args: map_range(ir, args, &[])?,
                },
                Term::Unreachable => Term::Unreachable,
                Term::ThrowActive => Term::ThrowActive,
                Term::BrTable { .. } | Term::CallCatch { .. } | Term::CallIndirectCatch { .. } => {
                    unreachable!("BrTable/CallCatch excluded above")
                }
            };

            fast_blocks.push(Block {
                params: std::mem::take(&mut new_params_per_block[bi_idx]),
                insts: fast_insts,
                term: fast_term,
                is_loop_header: old_b == hdr,
                preds: old_preds,
            });
        }
        ir.blocks.extend(fast_blocks);

        // Promote escaping ctrl_bb values to `exit_bb.params` and rewrite outside uses.
        if let Some(hr) = ctrl_exit_args_new {
            let mut subst: Vec<Val> = (0..ir.val_tys.len() as u32).map(Val).collect();
            for &hp in &promoted_ctrl_vals {
                let ty = ir.val_tys[hp.0 as usize];
                let np = ir.push_val(ty);
                def_block.push(exit_bb.0);
                def_inst.push(None);
                ir.blocks[exit_bb.0 as usize].params.push(np);
                subst.push(np);
                subst[hp.0 as usize] = np;
            }
            if let Term::CmpBranch {
                then_args,
                else_args,
                ..
            } = &mut ir.blocks[ctrl_bb as usize].term
            {
                if exit_on_else {
                    *else_args = hr;
                } else {
                    *then_args = hr;
                }
            }
            let mut pool = std::mem::take(&mut ir.val_pool);
            for b_idx in rewrite_blocks {
                for inst in &mut ir.blocks[b_idx].insts {
                    rewrite_op_uses(&mut inst.op, &mut pool, &subst);
                }
                rewrite_term_uses(&mut ir.blocks[b_idx].term, &mut pool, &ir.br_tables, &subst);
            }
            ir.val_pool = pool;
        }

        // Build the preheader dispatch chain starting at `dispatch_bb`.
        // Every failing check falls back to original `hdr(entry_args)`.
        let fast_hdr = block_map[&hdr];
        let dispatch_bb = BlockId(ir.blocks.len() as u32);

        // Retarget `pre`'s unique `hdr` edge to `dispatch_bb` (with empty args).
        match &mut ir.blocks[pre as usize].term {
            Term::Jump { target, args } if target.0 == hdr => {
                *target = dispatch_bb;
                *args = ValRange::EMPTY;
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
                if then_bb.0 == hdr {
                    *then_bb = dispatch_bb;
                    *then_args = ValRange::EMPTY;
                } else {
                    *else_bb = dispatch_bb;
                    *else_args = ValRange::EMPTY;
                }
            }
            _ => unreachable!(),
        }

        // Emit chain of guard blocks; track extra `hdr` preds cleanly.
        let mut cur_insts: Vec<Inst> = Vec::new();
        let mut cur_bb_id = dispatch_bb;
        let mut slow_edges_added = 0u32;

        let push_guard_branch = |ir: &mut IrFunc,
                                 def_block: &mut Vec<u32>,
                                 def_inst: &mut Vec<Option<Op>>,
                                 cur_insts: &mut Vec<Inst>,
                                 cur_bb_id: &mut BlockId,
                                 slow_edges_added: &mut u32,
                                 kind: CmpBranchKind,
                                 a: Val,
                                 b: Val,
                                 is_final: bool|
         -> Res<()> {
            let slow_args = if *slow_edges_added == 0 {
                entry_args
            } else {
                ir.push_pool(&entry_args_vec)?
            };
            *slow_edges_added += 1;
            let (then_bb, then_args) = if is_final {
                (fast_hdr, fast_entry_args)
            } else {
                (BlockId(cur_bb_id.0 + 1), ValRange::EMPTY)
            };
            let bb_idx = cur_bb_id.0;
            for ins in cur_insts.iter() {
                if let Some(r) = ins.res {
                    def_block[r.0 as usize] = bb_idx;
                    def_inst[r.0 as usize] = Some(ins.op);
                }
            }
            ir.blocks.push(Block {
                params: Vec::new(),
                insts: std::mem::take(cur_insts),
                term: Term::CmpBranch {
                    kind,
                    a,
                    b,
                    then_bb,
                    then_args,
                    else_bb: BlockId(hdr),
                    else_args: slow_args,
                },
                is_loop_header: false,
                preds: 1,
            });
            if !is_final {
                *cur_bb_id = then_bb;
            }
            Ok(())
        };

        let emit_val = |ir: &mut IrFunc,
                        def_block: &mut Vec<u32>,
                        def_inst: &mut Vec<Option<Op>>,
                        cur_insts: &mut Vec<Inst>,
                        ty: Ty,
                        op: Op|
         -> Val {
            let v = ir.push_val(ty);
            def_block.push(u32::MAX);
            def_inst.push(Some(op));
            cur_insts.push(Inst { res: Some(v), op });
            v
        };

        // 1. Signed non-negative init guard (`init_idx >=s 0`), if signed and not statically >= 0.
        if is_signed {
            let init_nonneg =
                matches!(def_inst[init_idx.0 as usize], Some(Op::ConstI32(c)) if c >= 0);
            if !init_nonneg {
                push_guard_branch(
                    ir,
                    &mut def_block,
                    &mut def_inst,
                    &mut cur_insts,
                    &mut cur_bb_id,
                    &mut slow_edges_added,
                    CmpBranchKind::I32Imm(CmpOp::GeS, 0),
                    init_idx,
                    init_idx,
                    false,
                )?;
            }
        }

        // 2. Entry range guard `init_idx < limit` (or `<=` when `is_inclusive`).
        match limit_spec {
            LimitSpec::Val(lv) => {
                let cop = match (is_signed, is_inclusive) {
                    (false, false) => CmpOp::LtU,
                    (false, true) => CmpOp::LeU,
                    (true, false) => CmpOp::LtS,
                    (true, true) => CmpOp::LeS,
                };
                push_guard_branch(
                    ir,
                    &mut def_block,
                    &mut def_inst,
                    &mut cur_insts,
                    &mut cur_bb_id,
                    &mut slow_edges_added,
                    CmpBranchKind::I32(cop),
                    init_idx,
                    lv,
                    false,
                )?;
            }
            LimitSpec::Const(c) => {
                let init_known_ok = match def_inst[init_idx.0 as usize] {
                    Some(Op::ConstI32(ic)) if is_signed => {
                        ic >= 0
                            && if is_inclusive {
                                (ic as u32) <= c
                            } else {
                                (ic as u32) < c
                            }
                    }
                    Some(Op::ConstI32(ic)) => {
                        if is_inclusive {
                            (ic as u32) <= c
                        } else {
                            (ic as u32) < c
                        }
                    }
                    _ => false,
                };
                if !init_known_ok {
                    let cop = match (is_signed, is_inclusive) {
                        (false, false) => CmpOp::LtU,
                        (false, true) => CmpOp::LeU,
                        (true, false) => CmpOp::LtS,
                        (true, true) => CmpOp::LeS,
                    };
                    push_guard_branch(
                        ir,
                        &mut def_block,
                        &mut def_inst,
                        &mut cur_insts,
                        &mut cur_bb_id,
                        &mut slow_edges_added,
                        CmpBranchKind::I32Imm(cop, c as i32),
                        init_idx,
                        init_idx,
                        false,
                    )?;
                }
            }
        }

        // 3. Optional no-wrap counter cap `limit <= max_lim` (for signed or step > 1 co-inductive).
        if is_signed {
            let sub_cap = if is_inclusive {
                step_for_cap
            } else {
                step_for_cap - 1
            };
            let cap = (i32::MAX as u32).saturating_sub(sub_cap);
            match limit_spec {
                LimitSpec::Val(lv) => {
                    push_guard_branch(
                        ir,
                        &mut def_block,
                        &mut def_inst,
                        &mut cur_insts,
                        &mut cur_bb_id,
                        &mut slow_edges_added,
                        CmpBranchKind::I32Imm(CmpOp::LeS, cap as i32),
                        lv,
                        lv,
                        false,
                    )?;
                }
                LimitSpec::Const(c) if c > cap => {
                    // Always fails signed wrap cap — unreachable due to earlier filter unless huge step.
                    let z = emit_val(
                        ir,
                        &mut def_block,
                        &mut def_inst,
                        &mut cur_insts,
                        Ty::I32,
                        Op::ConstI32(0),
                    );
                    push_guard_branch(
                        ir,
                        &mut def_block,
                        &mut def_inst,
                        &mut cur_insts,
                        &mut cur_bb_id,
                        &mut slow_edges_added,
                        CmpBranchKind::I32Imm(CmpOp::Ne, 0),
                        z,
                        z,
                        false,
                    )?;
                }
                LimitSpec::Const(_) => {}
            }
        } else if need_step_cap_guard {
            let sub_cap = if is_inclusive {
                step_for_cap
            } else {
                step_for_cap - 1
            };
            let cap = u32::MAX.saturating_sub(sub_cap);
            match limit_spec {
                LimitSpec::Val(lv) => {
                    push_guard_branch(
                        ir,
                        &mut def_block,
                        &mut def_inst,
                        &mut cur_insts,
                        &mut cur_bb_id,
                        &mut slow_edges_added,
                        CmpBranchKind::I32Imm(CmpOp::LeU, cap as i32),
                        lv,
                        lv,
                        false,
                    )?;
                }
                LimitSpec::Const(c) if c > cap => {
                    let z = emit_val(
                        ir,
                        &mut def_block,
                        &mut def_inst,
                        &mut cur_insts,
                        Ty::I32,
                        Op::ConstI32(0),
                    );
                    push_guard_branch(
                        ir,
                        &mut def_block,
                        &mut def_inst,
                        &mut cur_insts,
                        &mut cur_bb_id,
                        &mut slow_edges_added,
                        CmpBranchKind::I32Imm(CmpOp::Ne, 0),
                        z,
                        z,
                        false,
                    )?;
                }
                LimitSpec::Const(_) => {}
            }
        }

        // 4. Compute runtime `mem_bytes_64 = u64(Op::MemSize) << 16` and `max_idx_64` once.
        let mem_pages = emit_val(
            ir,
            &mut def_block,
            &mut def_inst,
            &mut cur_insts,
            Ty::I32,
            Op::MemSize,
        );
        let mem_pages_64 = emit_val(
            ir,
            &mut def_block,
            &mut def_inst,
            &mut cur_insts,
            Ty::I64,
            Op::I64ExtendI32U(mem_pages),
        );
        let mem_bytes_64 = emit_val(
            ir,
            &mut def_block,
            &mut def_inst,
            &mut cur_insts,
            Ty::I64,
            Op::I64BinImm(IntBinOp::Shl, mem_pages_64, 16),
        );

        let any_scaled = grouped.iter().any(|(_, sc, _)| *sc > 0);
        let max_idx_const_or_val: Option<Result<u64, Val>> = if !any_scaled {
            None
        } else {
            match limit_spec {
                LimitSpec::Const(c) => {
                    let mut m = if is_inclusive { c } else { c - 1 };
                    if let Some(st) = exact_pow2_step {
                        m &= !(st - 1);
                    }
                    Some(Ok(u64::from(m)))
                }
                LimitSpec::Val(lv) => {
                    let lm = if is_inclusive {
                        lv
                    } else {
                        emit_val(
                            ir,
                            &mut def_block,
                            &mut def_inst,
                            &mut cur_insts,
                            Ty::I32,
                            Op::I32BinImm(IntBinOp::Sub, lv, 1),
                        )
                    };
                    let m32 = if let Some(st) = exact_pow2_step {
                        emit_val(
                            ir,
                            &mut def_block,
                            &mut def_inst,
                            &mut cur_insts,
                            Ty::I32,
                            Op::I32BinImm(IntBinOp::And, lm, (!(st - 1)) as i32),
                        )
                    } else {
                        lm
                    };
                    let m64 = emit_val(
                        ir,
                        &mut def_block,
                        &mut def_inst,
                        &mut cur_insts,
                        Ty::I64,
                        Op::I64ExtendI32U(m32),
                    );
                    Some(Err(m64))
                }
            }
        };

        // 5. Emit one 64-bit `req_64 <=u mem_bytes_64` check per consolidated group.
        let n_groups = grouped.len();
        for (gi, (bases, scale, tail)) in grouped.into_iter().enumerate() {
            let mut acc: Option<Val> = None;
            let mut const_tail = tail;

            if !bases.is_empty() {
                let mut cur_b = bases[0];
                for &nb in &bases[1..] {
                    cur_b = emit_val(
                        ir,
                        &mut def_block,
                        &mut def_inst,
                        &mut cur_insts,
                        Ty::I32,
                        Op::CmpSelect {
                            kind: CmpBranchKind::I32(CmpOp::GtU),
                            a: cur_b,
                            b: nb,
                            tv: cur_b,
                            fv: nb,
                        },
                    );
                }
                acc = Some(emit_val(
                    ir,
                    &mut def_block,
                    &mut def_inst,
                    &mut cur_insts,
                    Ty::I64,
                    Op::I64ExtendI32U(cur_b),
                ));
            }

            if scale > 0 {
                match max_idx_const_or_val.unwrap() {
                    Ok(m_const) => {
                        const_tail = const_tail.saturating_add(scale.saturating_mul(m_const));
                    }
                    Err(m64) => {
                        let scaled = if scale == 1 {
                            m64
                        } else if scale.is_power_of_two() {
                            emit_val(
                                ir,
                                &mut def_block,
                                &mut def_inst,
                                &mut cur_insts,
                                Ty::I64,
                                Op::I64BinImm(IntBinOp::Shl, m64, scale.trailing_zeros() as i32),
                            )
                        } else {
                            emit_val(
                                ir,
                                &mut def_block,
                                &mut def_inst,
                                &mut cur_insts,
                                Ty::I64,
                                Op::I64BinImm(IntBinOp::Mul, m64, scale as i32),
                            )
                        };
                        acc = Some(match acc {
                            None => scaled,
                            Some(a0) => emit_val(
                                ir,
                                &mut def_block,
                                &mut def_inst,
                                &mut cur_insts,
                                Ty::I64,
                                Op::I64Bin(IntBinOp::Add, a0, scaled),
                            ),
                        });
                    }
                }
            }

            let req_64 = match (acc, const_tail) {
                (None, c) => emit_val(
                    ir,
                    &mut def_block,
                    &mut def_inst,
                    &mut cur_insts,
                    Ty::I64,
                    Op::ConstI64(c as i64),
                ),
                (Some(a0), 0) => a0,
                (Some(a0), c) if c <= i32::MAX as u64 => emit_val(
                    ir,
                    &mut def_block,
                    &mut def_inst,
                    &mut cur_insts,
                    Ty::I64,
                    Op::I64BinImm(IntBinOp::Add, a0, c as i32),
                ),
                (Some(a0), c) => {
                    let cv = emit_val(
                        ir,
                        &mut def_block,
                        &mut def_inst,
                        &mut cur_insts,
                        Ty::I64,
                        Op::ConstI64(c as i64),
                    );
                    emit_val(
                        ir,
                        &mut def_block,
                        &mut def_inst,
                        &mut cur_insts,
                        Ty::I64,
                        Op::I64Bin(IntBinOp::Add, a0, cv),
                    )
                }
            };

            let is_final = gi + 1 == n_groups;
            push_guard_branch(
                ir,
                &mut def_block,
                &mut def_inst,
                &mut cur_insts,
                &mut cur_bb_id,
                &mut slow_edges_added,
                CmpBranchKind::I64(CmpOp::LeU),
                req_64,
                mem_bytes_64,
                is_final,
            )?;
        }

        // Update predecessor counts (`hdr` lost 1 from `pre`, gained `slow_edges_added`).
        if slow_edges_added > 1 {
            ir.blocks[hdr as usize].preds = ir.blocks[hdr as usize]
                .preds
                .saturating_add(slow_edges_added - 1);
        }
        for ext_b in extra_exit_preds {
            ir.blocks[ext_b as usize].preds = ir.blocks[ext_b as usize].preds.saturating_add(1);
            versioned_exits.insert(ext_b);
        }

        versioned_pres.insert(pre);
        versioned_exits.insert(exit_bb.0);
        for &b in &body {
            versioned_body_blocks.insert(b);
        }
        versioned_count += 1;
        versioned_any = true;
    }

    Ok(versioned_any)
}
