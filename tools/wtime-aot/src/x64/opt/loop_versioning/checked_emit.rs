//! Fast-loop cloning, exit promotion, and preheader dispatch emission for static counted-loop BCE.

use super::super::cfg::{LoopMembers, remap_op_uses_map, rewrite_op_uses, rewrite_term_uses};
use super::super::{CfgDom, HashMap, HashSet, Res, fx_map_cap};
use super::checked::{LoopBound, ProvenMemOp};
use crate::x64::ir::{
    Block, BlockId, CmpBranchKind, CmpOp, IntBinOp, IrFunc, Op, Term, Val, ValRange,
};
use crate::x64::module::{
    CompileBudget, MAX_BLOCKS_PER_FN, MAX_IR_VALS_PER_FN, MAX_VAL_POOL_PER_FN,
};

pub(super) struct CheckedLoopPlan<'a> {
    pub(super) hdr: u32,
    pub(super) body: &'a [u32],
    pub(super) body_set: &'a LoopMembers,
    pub(super) pre: u32,
    pub(super) entry_args: ValRange,
    pub(super) exit_bb: BlockId,
    pub(super) exit_args: ValRange,
    pub(super) body_on_then: bool,
    pub(super) can_promote_exit: bool,
    pub(super) idx: Val,
    pub(super) limit: Val,
    pub(super) ind_guard_val: Option<Val>,
    pub(super) max_safe_limit: u32,
    pub(super) bb_lt_limit: &'a HashMap<u32, Vec<Val>>,
    pub(super) bounds: &'a HashMap<Val, LoopBound>,
    pub(super) fold_add: &'a HashMap<Val, (Val, u32)>,
    pub(super) proven_ops: &'a HashMap<(u32, usize), ProvenMemOp>,
}

pub(super) struct CheckedEmitCtx<'a> {
    pub(super) ir: &'a mut IrFunc,
    pub(super) dom: &'a CfgDom,
    pub(super) budget: Option<&'a CompileBudget>,
    pub(super) def_block: &'a mut Vec<u32>,
    pub(super) def_inst: &'a mut Vec<Option<Op>>,
    pub(super) ver_steps: &'a mut usize,
    pub(super) non_wrap_scaled: &'a mut HashSet<Val>,
    pub(super) versioned_body_blocks: &'a mut HashSet<u32>,
    pub(super) versioned_pres: &'a mut HashSet<u32>,
    pub(super) versioned_exits: &'a mut HashSet<u32>,
    pub(super) versioned_slow_addrs: &'a mut HashSet<Val>,
}

pub(super) fn try_emit_checked_versioned_loop(
    plan: CheckedLoopPlan<'_>,
    ctx: CheckedEmitCtx<'_>,
) -> Res<bool> {
    let CheckedLoopPlan {
        hdr,
        body,
        body_set,
        pre,
        entry_args,
        exit_bb,
        exit_args,
        body_on_then,
        can_promote_exit,
        idx,
        limit,
        ind_guard_val,
        max_safe_limit,
        bb_lt_limit,
        bounds,
        fold_add,
        proven_ops,
    } = plan;
    let CheckedEmitCtx {
        ir,
        dom,
        budget,
        def_block,
        def_inst,
        ver_steps,
        non_wrap_scaled,
        versioned_body_blocks,
        versioned_pres,
        versioned_exits,
        versioned_slow_addrs,
    } = ctx;
    // Check outside uses of values defined inside `body_set`: because both `hdr` and
    // `fast_hdr` will jump to `exit_bb`, any escaping value must be defined in `hdr` and
    // used solely inside `exit_bb`'s dominator subtree so we can promote it to `exit_bb.params`.
    let mut promoted_hdr_vals: Vec<Val> = Vec::new();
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
        return Ok(false);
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
        return Ok(false);
    }

    // Allocate `fast_entry_args` and optional `hdr_exit_args_new` / `ind_slow_entry_args` first.
    let entry_args_vec: Vec<Val> = ir.pool_slice(entry_args).to_vec();
    let Ok(fast_entry_args) = ir.push_pool(&entry_args_vec) else {
        return Ok(false);
    };
    let ind_slow_entry_args: Option<ValRange> = if ind_guard_val.is_some() {
        let Ok(r) = ir.push_pool(&entry_args_vec) else {
            return Ok(false);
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
            return Ok(false);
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
            if let Op::SlpWideChain { args, .. } | Op::SimdOuterLoop { args, .. } = &mut inst.op {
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
                            Some(Op::ConstI32(c)) => Some(LoopBound::Const(u64::from(c as u32))),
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
                let nb = if matches!(kind, CmpBranchKind::I32Imm(..) | CmpBranchKind::I64Imm(..)) {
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
    for &b in body {
        versioned_body_blocks.insert(b);
    }

    Ok(true)
}
