//! Fast-loop cloning, exit promotion, and runtime `MemSize << 16` guard-chain emission.

use super::super::cfg::{LoopMembers, remap_op_uses_map, rewrite_op_uses, rewrite_term_uses};
use super::super::{CfgDom, HashMap, HashSet, Res, fx_map_cap};
use super::dynamic::{DynBound, DynProvenOp, LimitSpec};
use crate::x64::ir::{
    Block, BlockId, CmpBranchKind, CmpOp, Inst, IntBinOp, IrFunc, Op, Term, Ty, Val, ValRange,
};
use crate::x64::module::{
    CompileBudget, MAX_BLOCKS_PER_FN, MAX_IR_VALS_PER_FN, MAX_VAL_POOL_PER_FN,
};

pub(super) struct DynLoopPlan<'a> {
    pub(super) hdr: u32,
    pub(super) body: &'a [u32],
    pub(super) body_set: &'a LoopMembers,
    pub(super) pre: u32,
    pub(super) entry_args: ValRange,
    pub(super) entry_args_vec: &'a [Val],
    pub(super) is_bottom_tested: bool,
    pub(super) ctrl_bb: u32,
    pub(super) exit_bb: BlockId,
    pub(super) exit_args: ValRange,
    pub(super) exit_on_else: bool,
    pub(super) init_idx: Val,
    pub(super) limit_spec: LimitSpec,
    pub(super) is_signed: bool,
    pub(super) is_inclusive: bool,
    pub(super) exact_step: Option<u32>,
    pub(super) used_co_ind: bool,
    pub(super) bounds: &'a HashMap<Val, DynBound>,
    pub(super) proven_ops: &'a HashMap<(u32, usize), DynProvenOp>,
    pub(super) grouped: Vec<(Vec<Val>, u64, u64)>,
}

pub(super) struct DynEmitCtx<'a> {
    pub(super) ir: &'a mut IrFunc,
    pub(super) dom: &'a CfgDom,
    pub(super) mem_page_size_log2: u8,
    pub(super) budget: Option<&'a CompileBudget>,
    pub(super) def_block: &'a mut Vec<u32>,
    pub(super) def_inst: &'a mut Vec<Option<Op>>,
    pub(super) ver_steps: &'a mut usize,
    pub(super) non_wrap_scaled: &'a mut HashSet<Val>,
    pub(super) versioned_body_blocks: &'a mut HashSet<u32>,
    pub(super) versioned_pres: &'a mut HashSet<u32>,
    pub(super) versioned_exits: &'a mut HashSet<u32>,
}

fn const_of(v: Val, di: &[Option<Op>]) -> Option<u64> {
    match di[v.0 as usize] {
        Some(Op::ConstI32(c)) => Some(u64::from(c as u32)),
        _ => None,
    }
}

pub(super) fn try_emit_dynamic_versioned_loop(
    plan: DynLoopPlan<'_>,
    ctx: DynEmitCtx<'_>,
) -> Res<bool> {
    let DynLoopPlan {
        hdr,
        body,
        body_set,
        pre,
        entry_args,
        entry_args_vec,
        is_bottom_tested,
        ctrl_bb,
        exit_bb,
        exit_args,
        exit_on_else,
        init_idx,
        limit_spec,
        is_signed,
        is_inclusive,
        exact_step,
        used_co_ind,
        bounds,
        proven_ops,
        grouped,
    } = plan;
    let DynEmitCtx {
        ir,
        dom,
        mem_page_size_log2,
        budget,
        def_block,
        def_inst,
        ver_steps,
        non_wrap_scaled,
        versioned_body_blocks,
        versioned_pres,
        versioned_exits,
    } = ctx;
    // Check if any value defined inside `body_set` escapes to blocks outside `body_set`.
    let mut has_inner_exit = false;
    for &bb_id in body {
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
        *ver_steps += 1;
        if let Some(bg) = budget
            && *ver_steps >= 4096
        {
            *ver_steps = 0;
            bg.check_deadline()?;
        }
        if body_set.contains(&(b_idx as u32)) {
            continue;
        }
        let mut block_uses_body = false;
        let check_one =
            |v: Val, outside_ok: &mut bool, block_uses_body: &mut bool, promoted: &mut Vec<Val>| {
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
        return Ok(false);
    }

    // Decide whether we can use exact power-of-2 mask `max_idx = (limit - 1) & !(step - 1)`.
    let exact_pow2_step = exact_step
        .filter(|&st| st >= 2 && st.is_power_of_two() && const_of(init_idx, def_inst) == Some(0));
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
    for &bb_id in body {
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
        return Ok(false);
    }

    let Ok(fast_entry_args) = ir.push_pool(entry_args_vec) else {
        return Ok(false);
    };
    let ctrl_exit_args_new: Option<ValRange> = if promoted_ctrl_vals.is_empty() {
        None
    } else {
        let mut v = Vec::with_capacity((exit_args.len as usize) + promoted_ctrl_vals.len());
        v.extend_from_slice(ir.pool_slice(exit_args));
        v.extend_from_slice(&promoted_ctrl_vals);
        let Ok(hr) = ir.push_pool(&v) else {
            return Ok(false);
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
    for &old_b in body {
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
            if let Op::SlpWideChain { args, .. } | Op::SimdOuterLoop { args, .. } = &mut inst.op {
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
                ) || matches!(orig_op, Op::I32BinImm(IntBinOp::Mul, _, 2 | 4 | 8));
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
                let nb = if matches!(kind, CmpBranchKind::I32Imm(..) | CmpBranchKind::I64Imm(..)) {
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
            ir.push_pool(entry_args_vec)?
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
        let init_nonneg = matches!(def_inst[init_idx.0 as usize], Some(Op::ConstI32(c)) if c >= 0);
        if !init_nonneg {
            push_guard_branch(
                ir,
                def_block,
                def_inst,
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
                def_block,
                def_inst,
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
                    def_block,
                    def_inst,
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
                    def_block,
                    def_inst,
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
                    def_block,
                    def_inst,
                    &mut cur_insts,
                    Ty::I32,
                    Op::ConstI32(0),
                );
                push_guard_branch(
                    ir,
                    def_block,
                    def_inst,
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
                    def_block,
                    def_inst,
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
                    def_block,
                    def_inst,
                    &mut cur_insts,
                    Ty::I32,
                    Op::ConstI32(0),
                );
                push_guard_branch(
                    ir,
                    def_block,
                    def_inst,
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
        def_block,
        def_inst,
        &mut cur_insts,
        Ty::I32,
        Op::MemSize,
    );
    let mem_pages_64 = emit_val(
        ir,
        def_block,
        def_inst,
        &mut cur_insts,
        Ty::I64,
        Op::I64ExtendI32U(mem_pages),
    );
    let mem_bytes_64 = if mem_page_size_log2 == 0 {
        mem_pages_64
    } else {
        emit_val(
            ir,
            def_block,
            def_inst,
            &mut cur_insts,
            Ty::I64,
            Op::I64BinImm(IntBinOp::Shl, mem_pages_64, i32::from(mem_page_size_log2)),
        )
    };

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
                        def_block,
                        def_inst,
                        &mut cur_insts,
                        Ty::I32,
                        Op::I32BinImm(IntBinOp::Sub, lv, 1),
                    )
                };
                let m32 = if let Some(st) = exact_pow2_step {
                    emit_val(
                        ir,
                        def_block,
                        def_inst,
                        &mut cur_insts,
                        Ty::I32,
                        Op::I32BinImm(IntBinOp::And, lm, (!(st - 1)) as i32),
                    )
                } else {
                    lm
                };
                let m64 = emit_val(
                    ir,
                    def_block,
                    def_inst,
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
                    def_block,
                    def_inst,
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
                def_block,
                def_inst,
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
                            def_block,
                            def_inst,
                            &mut cur_insts,
                            Ty::I64,
                            Op::I64BinImm(IntBinOp::Shl, m64, scale.trailing_zeros() as i32),
                        )
                    } else {
                        emit_val(
                            ir,
                            def_block,
                            def_inst,
                            &mut cur_insts,
                            Ty::I64,
                            Op::I64BinImm(IntBinOp::Mul, m64, scale as i32),
                        )
                    };
                    acc = Some(match acc {
                        None => scaled,
                        Some(a0) => emit_val(
                            ir,
                            def_block,
                            def_inst,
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
                def_block,
                def_inst,
                &mut cur_insts,
                Ty::I64,
                Op::ConstI64(c as i64),
            ),
            (Some(a0), 0) => a0,
            (Some(a0), c) if c <= i32::MAX as u64 => emit_val(
                ir,
                def_block,
                def_inst,
                &mut cur_insts,
                Ty::I64,
                Op::I64BinImm(IntBinOp::Add, a0, c as i32),
            ),
            (Some(a0), c) => {
                let cv = emit_val(
                    ir,
                    def_block,
                    def_inst,
                    &mut cur_insts,
                    Ty::I64,
                    Op::ConstI64(c as i64),
                );
                emit_val(
                    ir,
                    def_block,
                    def_inst,
                    &mut cur_insts,
                    Ty::I64,
                    Op::I64Bin(IntBinOp::Add, a0, cv),
                )
            }
        };

        let is_final = gi + 1 == n_groups;
        push_guard_branch(
            ir,
            def_block,
            def_inst,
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
    for &b in body {
        versioned_body_blocks.insert(b);
    }

    Ok(true)
}
