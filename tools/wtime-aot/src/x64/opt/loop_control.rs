//! Counted-loop rotation, unrolling, narrowing, and peeling.

use super::cfg::{
    remap_op_uses_map, rewrite_op_uses, rewrite_op_uses_with, rewrite_term_uses,
    rewrite_term_uses_with,
};
use super::{CfgDom, HashMap, HashSet, PassResult, Res, fx_map, fx_map_cap, fx_set};
use crate::x64::ir::{
    Block, BlockId, CmpBranchKind, CmpOp, Inst, IntBinOp, IrFunc, Op, StoreKind, Term, Ty, Val,
    ValRange,
};
use crate::x64::module::{
    CompileBudget, MAX_BLOCKS_PER_FN, MAX_IR_VALS_PER_FN, MAX_VAL_POOL_PER_FN, X64Module,
};

/// Loop rotation: converts top-tested counted natural loops whose empty header block branches
/// via an integer `CmpBranch` into a single-pred `body_entry` and `exit_bb` into bottom-tested
/// loops with `hdr` acting as the pre-loop entry guard and `body_entry` becoming the new
/// `is_loop_header`. Eliminates the unconditional backedge `jmp` on every iteration.
pub(super) fn rotate_counted_loops(
    ir: &mut IrFunc,
    dom: &CfgDom,
    budget: Option<&CompileBudget>,
) -> Res<(bool, bool, bool)> {
    if ir.blocks.len() <= 1 || dom.rpo.is_empty() {
        return Ok((false, false, false));
    }

    // Pre-filter natural loops through all cheap structural checks BEFORE allocating
    // `def_block` or scanning the entire function for cross-block uses!
    struct RotateCand<'a> {
        lp: &'a super::cfg::NaturalLoop,
        body_entry: u32,
        exit_bb: BlockId,
        exit_args: ValRange,
        eff_kind: CmpBranchKind,
        latches: [(u32, ValRange); 2],
        n_latches: usize,
        single_outside_pred: u32,
    }
    let mut cands: Vec<RotateCand<'_>> = Vec::new();
    for lp in dom.natural_loops() {
        let hdr = lp.header;
        if hdr == 0 || lp.body.len() < 2 || !ir.blocks[hdr as usize].insts.is_empty() {
            continue;
        }
        let (kind, then_bb, then_args, else_bb, else_args) = match ir.blocks[hdr as usize].term {
            Term::CmpBranch {
                kind:
                    kind @ (CmpBranchKind::I32(_)
                    | CmpBranchKind::I32Imm(_, _)
                    | CmpBranchKind::I64(_)
                    | CmpBranchKind::I64Imm(_, _)),
                then_bb,
                then_args,
                else_bb,
                else_args,
                ..
            } => (kind, then_bb, then_args, else_bb, else_args),
            Term::BranchIf {
                cond,
                then_bb,
                then_args,
                else_bb,
                else_args,
            } if ir.val_tys[cond.0 as usize] == Ty::I32 => (
                CmpBranchKind::I32Imm(CmpOp::Ne, 0),
                then_bb,
                then_args,
                else_bb,
                else_args,
            ),
            _ => continue,
        };
        let body_set = &lp.members;
        let then_in = body_set.contains(&then_bb.0);
        let else_in = body_set.contains(&else_bb.0);
        if then_in == else_in {
            continue;
        }
        let (body_entry, body_args, exit_bb, exit_args, eff_kind) = if then_in {
            (then_bb.0, then_args, else_bb, else_args, kind)
        } else {
            let inv = match kind {
                CmpBranchKind::I32(c) => CmpBranchKind::I32(c.invert_int()),
                CmpBranchKind::I32Imm(c, imm) => CmpBranchKind::I32Imm(c.invert_int(), imm),
                CmpBranchKind::I64(c) => CmpBranchKind::I64(c.invert_int()),
                CmpBranchKind::I64Imm(c, imm) => CmpBranchKind::I64Imm(c.invert_int(), imm),
                _ => unreachable!(),
            };
            (else_bb.0, else_args, then_bb, then_args, inv)
        };
        if body_entry == hdr
            || exit_bb.0 == hdr
            || exit_bb.0 == 0
            || body_args.len != 0
            || !ir.blocks[body_entry as usize].params.is_empty()
            || dom.preds(body_entry).len() != 1
            || dom.preds(body_entry)[0] != hdr
        {
            continue;
        }
        let mut outside_preds_count = 0usize;
        let mut single_outside_pred = u32::MAX;
        let mut latches = [(0u32, ValRange::EMPTY); 2];
        let mut n_latches = 0usize;
        let mut latches_ok = true;
        let hdr_params_len = ir.blocks[hdr as usize].params.len();
        for &p in dom.preds(hdr) {
            if !body_set.contains(&p) {
                outside_preds_count += 1;
                single_outside_pred = if outside_preds_count == 1 {
                    p
                } else {
                    u32::MAX
                };
            } else if p == hdr || n_latches >= 2 {
                latches_ok = false;
                break;
            } else if let Term::Jump { target, args } = ir.blocks[p as usize].term
                && target.0 == hdr
                && args.len as usize == hdr_params_len
            {
                latches[n_latches] = (p, args);
                n_latches += 1;
            } else {
                latches_ok = false;
                break;
            }
        }
        if outside_preds_count == 0 || n_latches == 0 || !latches_ok {
            continue;
        }
        cands.push(RotateCand {
            lp,
            body_entry,
            exit_bb,
            exit_args,
            eff_kind,
            latches,
            n_latches,
            single_outside_pred,
        });
    }
    if cands.is_empty() {
        return Ok((false, false, false));
    }

    // Track ONLY blocks that belong to at least one surviving candidate loop, and collect
    // cross-block uses ONLY for values defined in those blocks using a flat CSR table
    // (eliminating `vec![Vec::new(); n_blocks]` heap churn on giant functions!).
    let n_blocks = ir.blocks.len();
    let mut in_any_cand = vec![false; n_blocks];
    for c in &cands {
        for &b in &c.lp.body {
            in_any_cand[b as usize] = true;
        }
    }
    let mut def_block = vec![u32::MAX; ir.val_tys.len()];
    for (bi, bb) in ir.blocks.iter().enumerate() {
        if !in_any_cand[bi] {
            continue;
        }
        let b = bi as u32;
        for &p in &bb.params {
            def_block[p.0 as usize] = b;
        }
        for inst in &bb.insts {
            if let Some(r) = inst.res {
                def_block[r.0 as usize] = b;
            }
            match inst.op {
                Op::Call { rets, .. } | Op::CallIndirect { rets, .. } => {
                    for &rv in ir.pool_slice(rets) {
                        def_block[rv.0 as usize] = b;
                    }
                }
                _ => {}
            }
        }
    }

    // Two-pass flat CSR over ONLY cross-block uses of candidate-loop definitions.
    let mut ext_raw: Vec<(u32, u32, Val)> = Vec::new();
    let mut ext_counts = vec![0u32; n_blocks];
    for (b_idx, bb) in ir.blocks.iter().enumerate() {
        let use_bb = b_idx as u32;
        for inst in &bb.insts {
            inst.op.for_each_use(&ir.val_pool, |v| {
                let db = def_block[v.0 as usize];
                if db != u32::MAX && db != use_bb {
                    ext_counts[db as usize] += 1;
                    ext_raw.push((db, use_bb, v));
                }
            });
        }
        bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
            let db = def_block[v.0 as usize];
            if db != u32::MAX && db != use_bb {
                ext_counts[db as usize] += 1;
                ext_raw.push((db, use_bb, v));
            }
        });
    }
    let mut ext_offs = Vec::with_capacity(n_blocks + 1);
    let mut cur_off = 0u32;
    for bi in 0..n_blocks {
        ext_offs.push(cur_off);
        cur_off += ext_counts[bi];
        ext_counts[bi] = ext_offs[bi];
    }
    ext_offs.push(cur_off);
    let mut ext_data = vec![(0u32, Val(0)); ext_raw.len()];
    for (db, use_bb, v) in ext_raw {
        let pos = ext_counts[db as usize] as usize;
        ext_counts[db as usize] = (pos + 1) as u32;
        ext_data[pos] = (use_bb, v);
    }

    let mut ext_extra: Vec<(u32, u32, Val)> = Vec::new();
    let max_ir_vals = budget.map_or(MAX_IR_VALS_PER_FN, |b| b.fn_limits().max_ir_vals_per_fn);
    let max_val_pool = budget.map_or(MAX_VAL_POOL_PER_FN, |b| b.fn_limits().max_val_pool_per_fn);

    let mut rotated_any = false;
    let mut need_opt_ir = false;
    let mut need_prune_params = false;
    let mut touched: HashSet<u32> = fx_set();
    let mut scan_steps = 0usize;

    for cand in cands {
        let (hdr, body, body_set) = (cand.lp.header, &cand.lp.body, &cand.lp.members);
        if let Some(bg) = budget {
            bg.check_deadline()?;
        }
        if body.iter().any(|b| touched.contains(b)) || touched.contains(&cand.exit_bb.0) {
            continue;
        }
        // Rotating a preceding loop may promote a value used by this
        // guard to an exit parameter. Read the current operands, even
        // when this candidate's control-flow shape has not changed.
        let (a, b) = match ir.blocks[hdr as usize].term {
            Term::CmpBranch { a, b, .. } => (a, b),
            Term::BranchIf { cond, .. } => (cond, cond),
            _ => continue,
        };
        let body_entry = cand.body_entry;
        let exit_bb = cand.exit_bb;
        let exit_args = cand.exit_args;
        let eff_kind = cand.eff_kind;
        let latches = &cand.latches[..cand.n_latches];
        let hdr_params_len = ir.blocks[hdr as usize].params.len();

        // Check outside uses of values defined inside `body_set`:
        // - If any value defined in `body \ {hdr}` escapes, skip.
        // - Any escaping `hdr.params` value must be used only under `exit_bb` where EVERY
        //   predecessor of `exit_bb` lies in `body_set` with a patchable branch/jump terminator,
        //   so we can promote it to `exit_bb.params` (receiving `p_i` from `hdr`, `body_p_i` from
        //   inner early-exit preds in `body \ {hdr}`, and `back_i` from each rotated latch).
        let other_exit_preds: Vec<u32> = dom
            .preds(exit_bb.0)
            .iter()
            .copied()
            .filter(|&p| p != hdr)
            .collect();
        let exit_preds_ok = !dom.preds(exit_bb.0).is_empty()
            && dom.preds(exit_bb.0).contains(&hdr)
            && other_exit_preds.iter().all(|&p| {
                body_set.contains(&p)
                    && matches!(
                        ir.blocks[p as usize].term,
                        Term::Jump { .. } | Term::BranchIf { .. } | Term::CmpBranch { .. }
                    )
            });
        let mut promoted_hdr_vals: Vec<Val> = Vec::new();
        let mut rewrite_blocks: Vec<usize> = Vec::new();
        let mut rewrite_blocks_seen: HashSet<u32> = fx_set();
        let mut outside_ok = true;
        'outside_check: for &db in body {
            let es = ext_offs[db as usize] as usize;
            let ee = ext_offs[db as usize + 1] as usize;
            let mut check_use = |use_bb: u32, v: Val| -> Res<bool> {
                scan_steps += 1;
                if let Some(bg) = budget
                    && scan_steps >= 4096
                {
                    scan_steps = 0;
                    bg.check_deadline()?;
                }
                if body_set.contains(&use_bb) {
                    return Ok(true);
                }
                if db != hdr || !exit_preds_ok || !dom.dominates(exit_bb.0, use_bb) {
                    return Ok(false);
                }
                if !promoted_hdr_vals.contains(&v) {
                    promoted_hdr_vals.push(v);
                }
                if rewrite_blocks_seen.insert(use_bb) {
                    rewrite_blocks.push(use_bb as usize);
                }
                Ok(true)
            };
            for &(use_bb, v) in &ext_data[es..ee] {
                if !check_use(use_bb, v)? {
                    outside_ok = false;
                    break 'outside_check;
                }
            }
            if !ext_extra.is_empty() {
                for &(edb, use_bb, v) in &ext_extra {
                    if edb == db && !check_use(use_bb, v)? {
                        outside_ok = false;
                        break 'outside_check;
                    }
                }
            }
        }
        if !outside_ok {
            continue;
        }

        // Pre-check IR caps before allocating vals or pool slices.
        let added_vals = hdr_params_len + promoted_hdr_vals.len();
        let exit_extra_len = (exit_args.len as usize) + promoted_hdr_vals.len();
        let other_exit_pool = if promoted_hdr_vals.is_empty() {
            0
        } else {
            other_exit_preds.len() * exit_extra_len * 2
        };
        let needed_pool = hdr_params_len * (1 + latches.len())
            + exit_extra_len * (1 + latches.len())
            + other_exit_pool;
        if ir.val_tys.len() + added_vals > max_ir_vals
            || ir.val_pool.len() + needed_pool > max_val_pool
        {
            continue;
        }

        let hdr_params: Vec<Val> = ir.blocks[hdr as usize].params.clone();
        let hdr_param_pos: HashMap<Val, usize> = hdr_params
            .iter()
            .enumerate()
            .map(|(i, &p)| (p, i))
            .collect();
        let old_exit_args: Vec<Val> = ir.pool_slice(exit_args).to_vec();
        let old_latch_args: Vec<(u32, Vec<Val>)> = latches
            .iter()
            .map(|&(lp, r)| (lp, ir.pool_slice(r).to_vec()))
            .collect();

        // Create fresh `body_entry.params` mirroring `hdr.params`.
        let mut body_params: Vec<Val> = Vec::with_capacity(hdr_params_len);
        let mut body_val_map: HashMap<Val, (Val, usize)> = fx_map_cap(hdr_params_len);
        for (pi, &hp) in hdr_params.iter().enumerate() {
            let bp = ir.push_val(ir.val_tys[hp.0 as usize]);
            def_block.push(body_entry);
            body_params.push(bp);
            body_val_map.insert(hp, (bp, pi));
        }
        let bp_used_mask = std::cell::Cell::new(0u64);
        let mark_bp_used = |pi: usize| {
            if pi < 64 {
                bp_used_mask.set(bp_used_mask.get() | (1u64 << pi));
            }
        };

        // Check if `hdr` has a single untouched outside `Jump` preheader we can fold in place,
        // eliminating `hdr.params` so downstream `cfg.prune` skips a full-function `subst` scan.
        let fold_pre = if cand.single_outside_pred != u32::MAX {
            let pre = cand.single_outside_pred;
            if !touched.contains(&pre)
                && pre != exit_bb.0
                && pre != hdr
                && !body_set.contains(&pre)
                && let Term::Jump { target, args } = ir.blocks[pre as usize].term
                && target.0 == hdr
                && args.len as usize == hdr_params_len
            {
                Some((pre, args))
            } else {
                None
            }
        } else {
            None
        };

        // Prepare pool slices for `hdr` (or folded `pre`) and every `latch` before mutating blocks.
        let folded_pre_term: Option<(u32, Term)> = if let Some((pre, entry_args)) = fold_pre {
            let entry_slice: Vec<Val> = ir.pool_slice(entry_args).to_vec();
            let subst_pre = |v: Val| -> Val {
                if let Some(&pos) = hdr_param_pos.get(&v) {
                    entry_slice[pos]
                } else {
                    v
                }
            };
            let pa = subst_pre(a);
            let pb = if matches!(
                eff_kind,
                CmpBranchKind::I32Imm(_, _) | CmpBranchKind::I64Imm(_, _)
            ) {
                pa
            } else {
                subst_pre(b)
            };
            let pre_else_args = if old_exit_args.is_empty() && promoted_hdr_vals.is_empty() {
                ValRange::EMPTY
            } else {
                let mut v = Vec::with_capacity(old_exit_args.len() + promoted_hdr_vals.len());
                for &ev in &old_exit_args {
                    v.push(subst_pre(ev));
                }
                for &hp in &promoted_hdr_vals {
                    v.push(subst_pre(hp));
                }
                let Ok(r) = ir.push_pool_with_cap(&v, max_val_pool) else {
                    continue;
                };
                r
            };
            Some((
                pre,
                Term::CmpBranch {
                    kind: eff_kind,
                    a: pa,
                    b: pb,
                    then_bb: BlockId(body_entry),
                    then_args: entry_args,
                    else_bb: exit_bb,
                    else_args: pre_else_args,
                },
            ))
        } else {
            None
        };
        let (hdr_then_args, hdr_else_args) = if folded_pre_term.is_some() {
            (ValRange::EMPTY, ValRange::EMPTY)
        } else {
            let ta = if hdr_params.is_empty() {
                ValRange::EMPTY
            } else {
                let Ok(r) = ir.push_pool_with_cap(&hdr_params, max_val_pool) else {
                    continue;
                };
                r
            };
            let ea = if promoted_hdr_vals.is_empty() {
                exit_args
            } else {
                let mut v = Vec::with_capacity(old_exit_args.len() + promoted_hdr_vals.len());
                v.extend_from_slice(&old_exit_args);
                v.extend_from_slice(&promoted_hdr_vals);
                let Ok(r) = ir.push_pool_with_cap(&v, max_val_pool) else {
                    continue;
                };
                r
            };
            (ta, ea)
        };

        let mut latch_new_terms: Vec<(u32, Term)> = Vec::with_capacity(old_latch_args.len());
        let mut pool_ok = true;
        for (lp, orig_bargs) in &old_latch_args {
            let mut rew_bargs: Vec<Val> = Vec::with_capacity(orig_bargs.len());
            for (k, &v) in orig_bargs.iter().enumerate() {
                if let Some(&(bp, pi)) = body_val_map.get(&v) {
                    if pi != k {
                        mark_bp_used(pi);
                    }
                    rew_bargs.push(bp);
                } else {
                    rew_bargs.push(v);
                }
            }
            let subst_hdr = |v: Val| -> Val {
                if let Some(&pos) = hdr_param_pos.get(&v) {
                    rew_bargs[pos]
                } else {
                    v
                }
            };
            let la = subst_hdr(a);
            if let Some(&(_, pi)) = body_val_map.get(&a)
                && rew_bargs[pi] == body_params[pi]
            {
                mark_bp_used(pi);
            }
            let lb = if matches!(
                eff_kind,
                CmpBranchKind::I32Imm(_, _) | CmpBranchKind::I64Imm(_, _)
            ) {
                la
            } else {
                if let Some(&(_, pi)) = body_val_map.get(&b)
                    && rew_bargs[pi] == body_params[pi]
                {
                    mark_bp_used(pi);
                }
                subst_hdr(b)
            };
            let latch_then_args = if rew_bargs.is_empty() {
                ValRange::EMPTY
            } else {
                match ir.push_pool_with_cap(&rew_bargs, max_val_pool) {
                    Ok(r) => r,
                    Err(_) => {
                        pool_ok = false;
                        break;
                    }
                }
            };
            let latch_else_args = if old_exit_args.is_empty() && promoted_hdr_vals.is_empty() {
                ValRange::EMPTY
            } else {
                let mut v = Vec::with_capacity(old_exit_args.len() + promoted_hdr_vals.len());
                for &ev in &old_exit_args {
                    let sv = subst_hdr(ev);
                    if let Some(&(_, pi)) = body_val_map.get(&ev)
                        && sv == body_params[pi]
                    {
                        mark_bp_used(pi);
                    }
                    v.push(sv);
                }
                for &hp in &promoted_hdr_vals {
                    let sv = subst_hdr(hp);
                    if let Some(&(_, pi)) = body_val_map.get(&hp)
                        && sv == body_params[pi]
                    {
                        mark_bp_used(pi);
                    }
                    v.push(sv);
                }
                match ir.push_pool_with_cap(&v, max_val_pool) {
                    Ok(r) => r,
                    Err(_) => {
                        pool_ok = false;
                        break;
                    }
                }
            };
            latch_new_terms.push((
                *lp,
                Term::CmpBranch {
                    kind: eff_kind,
                    a: la,
                    b: lb,
                    then_bb: BlockId(body_entry),
                    then_args: latch_then_args,
                    else_bb: exit_bb,
                    else_args: latch_else_args,
                },
            ));
        }
        if !pool_ok {
            continue;
        }

        // Rewrite all uses of `hdr.params` inside `body \ {hdr}` to `body_entry.params`.
        if !hdr_params.is_empty() {
            let mut pool = std::mem::take(&mut ir.val_pool);
            for &bb_id in body {
                if bb_id == hdr {
                    continue;
                }
                for inst in &mut ir.blocks[bb_id as usize].insts {
                    rewrite_op_uses_with(&mut inst.op, &mut pool, |v| {
                        if let Some(&(bp, pi)) = body_val_map.get(v) {
                            *v = bp;
                            mark_bp_used(pi);
                        }
                    });
                }
                if !latches.iter().any(|&(l, _)| l == bb_id) {
                    rewrite_term_uses_with(
                        &mut ir.blocks[bb_id as usize].term,
                        &mut pool,
                        &ir.br_tables,
                        |v| {
                            if let Some(&(bp, pi)) = body_val_map.get(v) {
                                *v = bp;
                                mark_bp_used(pi);
                            }
                        },
                    );
                }
            }
            ir.val_pool = pool;
        }

        // Install rotated `body_entry` header, entry guard (`pre` or `hdr`), and bottom-tested `latch`es.
        ir.blocks[body_entry as usize].params = body_params;
        ir.blocks[body_entry as usize].is_loop_header = true;
        ir.blocks[hdr as usize].is_loop_header = false;
        // Later rotations must also rewrite guards moved into preheaders
        // and latches. The original cross-block use index predates both.
        let mut record_guard_uses = |block: u32, term: Term| {
            term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                let db = def_block[v.0 as usize];
                if db != u32::MAX && db != block {
                    ext_extra.push((db, block, v));
                }
            });
        };
        let folded_pre_blk = if let Some((pre, pre_term)) = folded_pre_term {
            record_guard_uses(pre, pre_term);
            ir.blocks[hdr as usize].params.clear();
            ir.blocks[hdr as usize].term = Term::Unreachable;
            if !need_opt_ir
                && let Term::CmpBranch {
                    kind, a: pa, b: pb, ..
                } = pre_term
            {
                let is_imm = matches!(kind, CmpBranchKind::I32Imm(..) | CmpBranchKind::I64Imm(..));
                let mut a_const = false;
                let mut b_const = is_imm;
                for ins in ir.blocks[pre as usize].insts.iter().rev() {
                    if ins.op.is_gc_safepoint() {
                        break;
                    }
                    if !a_const && ins.res == Some(pa) {
                        a_const = matches!(ins.op, Op::ConstI32(_) | Op::ConstI64(_));
                        if !a_const {
                            break;
                        }
                    }
                    if !b_const && ins.res == Some(pb) {
                        b_const = matches!(ins.op, Op::ConstI32(_) | Op::ConstI64(_));
                        if !b_const {
                            break;
                        }
                    }
                    if a_const && b_const {
                        need_opt_ir = true;
                        break;
                    }
                }
            }
            ir.blocks[pre as usize].term = pre_term;
            Some(pre)
        } else {
            ir.blocks[hdr as usize].term = Term::CmpBranch {
                kind: eff_kind,
                a,
                b,
                then_bb: BlockId(body_entry),
                then_args: hdr_then_args,
                else_bb: exit_bb,
                else_args: hdr_else_args,
            };
            None
        };
        let all_bp_used = if hdr_params_len == 0 {
            true
        } else if hdr_params_len <= 64 {
            let full = if hdr_params_len == 64 {
                u64::MAX
            } else {
                (1u64 << hdr_params_len) - 1
            };
            bp_used_mask.get() == full
        } else {
            false
        };
        if folded_pre_blk.is_none() || !promoted_hdr_vals.is_empty() || !all_bp_used {
            need_prune_params = true;
        }
        for (lp, term) in latch_new_terms {
            if !need_opt_ir
                && let Term::CmpBranch {
                    kind, a: la, b: lb, ..
                } = term
                && def_block.get(la.0 as usize).copied() == Some(lp)
            {
                let is_imm = matches!(kind, CmpBranchKind::I32Imm(..) | CmpBranchKind::I64Imm(..));
                if is_imm || def_block.get(lb.0 as usize).copied() == Some(lp) {
                    let mut a_const = false;
                    let mut b_const = is_imm;
                    for ins in ir.blocks[lp as usize].insts.iter().rev() {
                        if ins.op.is_gc_safepoint() {
                            break;
                        }
                        if !a_const && ins.res == Some(la) {
                            a_const = matches!(ins.op, Op::ConstI32(_) | Op::ConstI64(_));
                            if !a_const {
                                break;
                            }
                        }
                        if !b_const && ins.res == Some(lb) {
                            b_const = matches!(ins.op, Op::ConstI32(_) | Op::ConstI64(_));
                            if !b_const {
                                break;
                            }
                        }
                        if a_const && b_const {
                            need_opt_ir = true;
                            break;
                        }
                    }
                }
            }
            record_guard_uses(lp, term);
            ir.blocks[lp as usize].term = term;
        }

        // Promote escaping `hdr.params` values to `exit_bb.params` and rewrite outside uses.
        if !promoted_hdr_vals.is_empty() {
            if !other_exit_preds.is_empty() {
                let promoted_body_vals: Vec<Val> = promoted_hdr_vals
                    .iter()
                    .map(|hp| body_val_map[hp].0)
                    .collect();
                for &ep in &other_exit_preds {
                    let term = ir.blocks[ep as usize].term;
                    match term {
                        Term::Jump { target, args } if target == exit_bb => {
                            let mut v = ir.pool_slice(args).to_vec();
                            v.extend_from_slice(&promoted_body_vals);
                            let nr = ir.push_pool_with_cap(&v, max_val_pool)?;
                            ir.blocks[ep as usize].term = Term::Jump { target, args: nr };
                        }
                        Term::BranchIf {
                            cond,
                            then_bb,
                            mut then_args,
                            else_bb,
                            mut else_args,
                        } => {
                            if then_bb == exit_bb {
                                let mut v = ir.pool_slice(then_args).to_vec();
                                v.extend_from_slice(&promoted_body_vals);
                                then_args = ir.push_pool_with_cap(&v, max_val_pool)?;
                            }
                            if else_bb == exit_bb {
                                let mut v = ir.pool_slice(else_args).to_vec();
                                v.extend_from_slice(&promoted_body_vals);
                                else_args = ir.push_pool_with_cap(&v, max_val_pool)?;
                            }
                            ir.blocks[ep as usize].term = Term::BranchIf {
                                cond,
                                then_bb,
                                then_args,
                                else_bb,
                                else_args,
                            };
                        }
                        Term::CmpBranch {
                            kind,
                            a,
                            b,
                            then_bb,
                            mut then_args,
                            else_bb,
                            mut else_args,
                        } => {
                            if then_bb == exit_bb {
                                let mut v = ir.pool_slice(then_args).to_vec();
                                v.extend_from_slice(&promoted_body_vals);
                                then_args = ir.push_pool_with_cap(&v, max_val_pool)?;
                            }
                            if else_bb == exit_bb {
                                let mut v = ir.pool_slice(else_args).to_vec();
                                v.extend_from_slice(&promoted_body_vals);
                                else_args = ir.push_pool_with_cap(&v, max_val_pool)?;
                            }
                            ir.blocks[ep as usize].term = Term::CmpBranch {
                                kind,
                                a,
                                b,
                                then_bb,
                                then_args,
                                else_bb,
                                else_args,
                            };
                        }
                        _ => unreachable!(),
                    }
                }
            }
            let mut promoted_val_map: HashMap<Val, Val> = fx_map_cap(promoted_hdr_vals.len());
            for &hp in &promoted_hdr_vals {
                let np = ir.push_val(ir.val_tys[hp.0 as usize]);
                def_block.push(exit_bb.0);
                ir.blocks[exit_bb.0 as usize].params.push(np);
                promoted_val_map.insert(hp, np);
            }
            let mut pool = std::mem::take(&mut ir.val_pool);
            for b_idx in rewrite_blocks {
                for inst in &mut ir.blocks[b_idx].insts {
                    rewrite_op_uses_with(&mut inst.op, &mut pool, |v| {
                        if let Some(&np) = promoted_val_map.get(v) {
                            *v = np;
                        }
                    });
                }
                rewrite_term_uses_with(&mut ir.blocks[b_idx].term, &mut pool, &ir.br_tables, |v| {
                    if let Some(&np) = promoted_val_map.get(v) {
                        *v = np;
                    }
                });
            }
            ir.val_pool = pool;
        }

        for &bb_id in body {
            touched.insert(bb_id);
        }
        if let Some(pre) = folded_pre_blk {
            touched.insert(pre);
        }
        if !promoted_hdr_vals.is_empty() {
            touched.insert(exit_bb.0);
        }
        rotated_any = true;
    }

    Ok((rotated_any, need_opt_ir, need_prune_params))
}

/// Full unrolling for tiny innermost bottom-tested constant-trip counted loops (`1..=4` iterations),
/// e.g. 3x3 stencil loops `for dy in -1..2 { for dx in -1..2 { ... } }`.
/// Strictly bounded in block/instruction/value count and verified SSA-safe (no escaping body defs).
pub(super) fn unroll_small_constant_loops(
    ir: &mut IrFunc,
    dom: &CfgDom,
    max_body_insts: usize,
) -> bool {
    const MAX_TRIP: usize = 4;
    const MAX_BODY_BLOCKS: usize = 12;
    const MAX_FN_BLOCKS_FOR_UNROLL: usize = 1024;
    const MAX_FN_INSTS_FOR_UNROLL: usize = 8192;

    let orig_blocks = ir.blocks.len();
    if !(2..=MAX_FN_BLOCKS_FOR_UNROLL).contains(&orig_blocks) {
        return false;
    }
    // Zero-allocation pre-filter: require at least one loop header with non-empty params,
    // exactly 2 preds (1 outside entry + 1 dominated CmpBranch latch), within the function cap.
    let mut has_candidate_hdr = false;
    let mut total_fn_insts = 0usize;
    for (bi, bb) in ir.blocks.iter().enumerate() {
        total_fn_insts += bb.insts.len();
        if total_fn_insts > MAX_FN_INSTS_FOR_UNROLL {
            return false;
        }
        if bi > 0 && bb.is_loop_header && !bb.params.is_empty() {
            let hdr = bi as u32;
            let ps = dom.preds(hdr);
            if ps.len() == 2 {
                let d0 = dom.dominates(hdr, ps[0]);
                let d1 = dom.dominates(hdr, ps[1]);
                if d0 != d1 {
                    let latch = if d0 { ps[0] } else { ps[1] };
                    if matches!(ir.blocks[latch as usize].term, Term::CmpBranch { .. }) {
                        has_candidate_hdr = true;
                    }
                }
            }
        }
    }
    if !has_candidate_hdr {
        return false;
    }

    let eval_cmp_i32 = |op: CmpOp, x: i32, y: i32| match op {
        CmpOp::Eq => x == y,
        CmpOp::Ne => x != y,
        CmpOp::LtS => x < y,
        CmpOp::LtU => (x as u32) < (y as u32),
        CmpOp::GtS => x > y,
        CmpOp::GtU => (x as u32) > (y as u32),
        CmpOp::LeS => x <= y,
        CmpOp::LeU => (x as u32) <= (y as u32),
        CmpOp::GeS => x >= y,
        CmpOp::GeU => (x as u32) >= (y as u32),
    };
    let eval_cmp_i64 = |op: CmpOp, x: i64, y: i64| match op {
        CmpOp::Eq => x == y,
        CmpOp::Ne => x != y,
        CmpOp::LtS => x < y,
        CmpOp::LtU => (x as u64) < (y as u64),
        CmpOp::GtS => x > y,
        CmpOp::GtU => (x as u64) > (y as u64),
        CmpOp::LeS => x <= y,
        CmpOp::LeU => (x as u64) <= (y as u64),
        CmpOp::GeS => x >= y,
        CmpOp::GeU => (x as u64) >= (y as u64),
    };

    // Lazily populated only if at least one candidate loop passes structural/size filters.
    type DefTables = (Vec<Option<i32>>, HashMap<Val, i64>, Vec<Option<Op>>);
    let mut def_tables: Option<DefTables> = None;
    let mut touched = vec![false; orig_blocks];
    let mut unrolled_any = false;
    // Keep an identity map across candidates. Each iteration overwrites just the
    // loop's definitions, and the original mappings are restored after the loop.
    let mut subst = Vec::new();
    let mut body_defs = Vec::new();

    for hdr in 1..orig_blocks as u32 {
        if !ir.blocks[hdr as usize].is_loop_header
            || ir.blocks[hdr as usize].params.is_empty()
            || touched[hdr as usize]
        {
            continue;
        }
        // Require exactly 1 backedge latch and 1 outside entry predecessor (via CSR `dom.preds`).
        let ps = dom.preds(hdr);
        if ps.len() != 2 {
            continue;
        }
        let d0 = dom.dominates(hdr, ps[0]);
        let d1 = dom.dominates(hdr, ps[1]);
        if d0 == d1 {
            continue;
        }
        let (latch, pre) = if d0 { (ps[0], ps[1]) } else { (ps[1], ps[0]) };
        if touched[latch as usize]
            || touched[pre as usize]
            || !matches!(ir.blocks[latch as usize].term, Term::CmpBranch { .. })
        {
            continue;
        }

        // Collect natural loop body blocks.
        let mut in_body = vec![false; orig_blocks];
        let mut body: Vec<u32> = vec![hdr];
        in_body[hdr as usize] = true;
        if !in_body[latch as usize] {
            in_body[latch as usize] = true;
            body.push(latch);
            let mut work = vec![latch];
            while let Some(u) = work.pop() {
                for &p in dom.preds(u) {
                    if !in_body[p as usize] {
                        in_body[p as usize] = true;
                        body.push(p);
                        work.push(p);
                    }
                }
            }
        }
        if body.len() > MAX_BODY_BLOCKS {
            continue;
        }
        // Must be an innermost loop (no nested loop header, no touched blocks, no br_table/EH).
        let mut body_insts = 0usize;
        let mut ok_body = true;
        for &b in &body {
            if touched[b as usize] || (b != hdr && ir.blocks[b as usize].is_loop_header) {
                ok_body = false;
                break;
            }
            let bb = &ir.blocks[b as usize];
            body_insts += bb.insts.len();
            if matches!(
                bb.term,
                Term::BrTable { .. }
                    | Term::CallCatch { .. }
                    | Term::CallIndirectCatch { .. }
                    | Term::ThrowActive
            ) || bb.insts.iter().any(|ins| {
                matches!(
                    ins.op,
                    Op::ExnAlloc { .. }
                        | Op::ExnSetActive(_)
                        | Op::ExnGetActive
                        | Op::ExnClearActive
                        | Op::ExnGetTag(_)
                        | Op::ExnGetPayload { .. }
                        | Op::PgoFuncEnter(_)
                        | Op::PgoRecordCi { .. }
                ) || ins.op.is_gc_op()
                    || ins.op.is_cont_op()
            }) {
                ok_body = false;
                break;
            }
            // No non-hdr body block may have an incoming edge from outside the loop.
            if b != hdr && dom.preds(b).iter().any(|&p| !in_body[p as usize]) {
                ok_body = false;
                break;
            }
        }
        if !ok_body || body_insts > max_body_insts {
            continue;
        }

        // Extract the single outside entry edge `(pre -> hdr)` and verify `pre` only targets `hdr` once.
        let mut pre_edge_count = 0usize;
        let mut pre_args_opt: Option<ValRange> = None;
        match ir.blocks[pre as usize].term {
            Term::Jump { target, args } if target == BlockId(hdr) => {
                pre_edge_count += 1;
                pre_args_opt = Some(args);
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
                if then_bb == BlockId(hdr) {
                    pre_edge_count += 1;
                    pre_args_opt = Some(then_args);
                }
                if else_bb == BlockId(hdr) {
                    pre_edge_count += 1;
                    pre_args_opt = Some(else_args);
                }
            }
            _ => {}
        }
        let Some(pre_args_range) = pre_args_opt else {
            continue;
        };
        if pre_edge_count != 1 {
            continue;
        }

        // Latch must be a bottom-tested `Term::CmpBranch` with one edge to `hdr` and one edge outside `body`.
        let Term::CmpBranch {
            kind,
            a,
            b,
            then_bb,
            then_args,
            else_bb,
            else_args,
        } = ir.blocks[latch as usize].term
        else {
            continue;
        };
        let (stay_on_then, back_args_range, exit_bb, exit_args_range) = if then_bb == BlockId(hdr)
            && (else_bb.0 as usize) < orig_blocks
            && !in_body[else_bb.0 as usize]
        {
            (true, then_args, else_bb, else_args)
        } else if else_bb == BlockId(hdr)
            && (then_bb.0 as usize) < orig_blocks
            && !in_body[then_bb.0 as usize]
        {
            (false, else_args, then_bb, then_args)
        } else {
            continue;
        };

        let hdr_params = &ir.blocks[hdr as usize].params;
        if hdr_params.is_empty()
            || pre_args_range.len as usize != hdr_params.len()
            || back_args_range.len as usize != hdr_params.len()
        {
            continue;
        }

        // Lazily populate constant/op lookup tables ONLY when a structurally eligible small loop exists.
        let (const32, const64, def_op) = def_tables.get_or_insert_with(|| {
            let n_vals = ir.val_tys.len();
            let mut c32: Vec<Option<i32>> = vec![None; n_vals];
            let mut c64: HashMap<Val, i64> = fx_map();
            let mut d_op: Vec<Option<Op>> = vec![None; n_vals];
            for bb in &ir.blocks[..orig_blocks] {
                for inst in &bb.insts {
                    if let Some(r) = inst.res {
                        let ri = r.0 as usize;
                        if ri < n_vals {
                            d_op[ri] = Some(inst.op);
                            match inst.op {
                                Op::ConstI32(c) => c32[ri] = Some(c),
                                Op::ConstI64(c) => {
                                    c64.insert(r, c);
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            (c32, c64, d_op)
        });
        let lookup_c32 = |v: Val| const32.get(v.0 as usize).copied().flatten();
        let lookup_def = |v: Val| def_op.get(v.0 as usize).copied().flatten();

        // Find induction variable `iv = hdr.params[pos]` with constant init, constant step, and constant bound.
        let mut found_trip: Option<usize> = None;
        for (pos, &iv) in hdr_params.iter().enumerate() {
            let init_v = ir.pool_slice(pre_args_range)[pos];
            let back_v = ir.pool_slice(back_args_range)[pos];
            match ir.val_tys[iv.0 as usize] {
                Ty::I32 => {
                    let Some(init_c) = lookup_c32(init_v) else {
                        continue;
                    };
                    let step_c = match lookup_def(back_v) {
                        Some(Op::I32BinImm(IntBinOp::Add, x, s)) if x == iv => Some(s),
                        Some(Op::I32BinImm(IntBinOp::Sub, x, s)) if x == iv => {
                            Some(s.wrapping_neg())
                        }
                        Some(Op::I32Bin(IntBinOp::Add, x, y)) if x == iv => lookup_c32(y),
                        Some(Op::I32Bin(IntBinOp::Add, x, y)) if y == iv => lookup_c32(x),
                        Some(Op::I32Bin(IntBinOp::Sub, x, y)) if x == iv => {
                            lookup_c32(y).map(|c| c.wrapping_neg())
                        }
                        _ => None,
                    };
                    let Some(step) = step_c.filter(|&s| s != 0) else {
                        continue;
                    };
                    let cmp_info = match kind {
                        CmpBranchKind::I32Imm(cop, imm) if a == back_v => Some((cop, imm)),
                        CmpBranchKind::I32(cop) if a == back_v => lookup_c32(b).map(|c| (cop, c)),
                        CmpBranchKind::I32(cop) if b == back_v => {
                            lookup_c32(a).map(|c| (cop.swap(), c))
                        }
                        _ => None,
                    };
                    let Some((cop, bound)) = cmp_info else {
                        continue;
                    };
                    let mut cur = init_c;
                    for k in 1..=MAX_TRIP {
                        let next = cur.wrapping_add(step);
                        let cond_val = eval_cmp_i32(cop, next, bound);
                        let stay = if stay_on_then { cond_val } else { !cond_val };
                        if !stay {
                            found_trip = Some(k);
                            break;
                        }
                        cur = next;
                    }
                    if found_trip.is_some() {
                        break;
                    }
                }
                Ty::I64 => {
                    let Some(&init_c) = const64.get(&init_v) else {
                        continue;
                    };
                    let step_c = match lookup_def(back_v) {
                        Some(Op::I64BinImm(IntBinOp::Add, x, s)) if x == iv => Some(i64::from(s)),
                        Some(Op::I64BinImm(IntBinOp::Sub, x, s)) if x == iv => {
                            Some(i64::from(s).wrapping_neg())
                        }
                        Some(Op::I64Bin(IntBinOp::Add, x, y)) if x == iv => {
                            const64.get(&y).copied()
                        }
                        Some(Op::I64Bin(IntBinOp::Add, x, y)) if y == iv => {
                            const64.get(&x).copied()
                        }
                        Some(Op::I64Bin(IntBinOp::Sub, x, y)) if x == iv => {
                            const64.get(&y).copied().map(|c| c.wrapping_neg())
                        }
                        _ => None,
                    };
                    let Some(step) = step_c.filter(|&s| s != 0) else {
                        continue;
                    };
                    let cmp_info = match kind {
                        CmpBranchKind::I64Imm(cop, imm) if a == back_v => {
                            Some((cop, i64::from(imm)))
                        }
                        CmpBranchKind::I64(cop) if a == back_v => {
                            const64.get(&b).copied().map(|c| (cop, c))
                        }
                        CmpBranchKind::I64(cop) if b == back_v => {
                            const64.get(&a).copied().map(|c| (cop.swap(), c))
                        }
                        _ => None,
                    };
                    let Some((cop, bound)) = cmp_info else {
                        continue;
                    };
                    let mut cur = init_c;
                    for k in 1..=MAX_TRIP {
                        let next = cur.wrapping_add(step);
                        let cond_val = eval_cmp_i64(cop, next, bound);
                        let stay = if stay_on_then { cond_val } else { !cond_val };
                        if !stay {
                            found_trip = Some(k);
                            break;
                        }
                        cur = next;
                    }
                    if found_trip.is_some() {
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(trip) = found_trip else {
            continue;
        };

        // Check budgets & ensure NO value defined inside `body` is directly used outside `body`.
        let mut defined_in_body = vec![false; ir.val_tys.len()];
        body_defs.clear();
        for &b in &body {
            for &p in &ir.blocks[b as usize].params {
                defined_in_body[p.0 as usize] = true;
                body_defs.push(p);
            }
            for ins in &ir.blocks[b as usize].insts {
                if let Some(r) = ins.res {
                    defined_in_body[r.0 as usize] = true;
                    body_defs.push(r);
                }
                if let Op::Call { rets, .. } | Op::CallIndirect { rets, .. } = ins.op {
                    for &rv in ir.pool_slice(rets) {
                        defined_in_body[rv.0 as usize] = true;
                        body_defs.push(rv);
                    }
                }
            }
        }
        let body_pool_need: usize = body
            .iter()
            .map(|&b| {
                let bb = &ir.blocks[b as usize];
                let mut n = 16usize;
                for ins in &bb.insts {
                    if let Op::Call { args, rets, .. } | Op::CallIndirect { args, rets, .. } =
                        ins.op
                    {
                        n += args.len as usize + rets.len as usize;
                    }
                }
                match bb.term {
                    Term::Jump { args, .. }
                    | Term::ReturnCall { args, .. }
                    | Term::ReturnCallIndirect { args, .. } => {
                        n += args.len as usize;
                    }
                    Term::Return { vals } => n += vals.len as usize,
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
                        n += then_args.len as usize + else_args.len as usize;
                    }
                    _ => {}
                }
                n
            })
            .sum();
        if ir.blocks.len() + trip * body.len() > MAX_BLOCKS_PER_FN
            || ir.val_tys.len() + trip * body_defs.len() > MAX_IR_VALS_PER_FN
            || ir.val_pool.len() + trip * (body_pool_need + hdr_params.len()) > MAX_VAL_POOL_PER_FN
        {
            continue;
        }
        let mut escapes = false;
        for (bi, bb) in ir.blocks.iter().enumerate() {
            if bi < orig_blocks && in_body[bi] {
                continue;
            }
            for ins in &bb.insts {
                ins.op.for_each_use(&ir.val_pool, |v| {
                    if (v.0 as usize) < defined_in_body.len() && defined_in_body[v.0 as usize] {
                        escapes = true;
                    }
                });
                if escapes {
                    break;
                }
            }
            if escapes {
                break;
            }
            bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                if (v.0 as usize) < defined_in_body.len() && defined_in_body[v.0 as usize] {
                    escapes = true;
                }
            });
            if escapes {
                break;
            }
        }
        let mut single_exit = true;
        for &b in &body {
            if b != latch {
                ir.blocks[b as usize]
                    .term
                    .for_each_succ(&ir.br_tables, |s| {
                        if (s.0 as usize) >= orig_blocks || !in_body[s.0 as usize] {
                            single_exit = false;
                        }
                    });
            }
        }
        if escapes && !single_exit {
            continue;
        }

        // Snapshot original body blocks & args before mutating `ir`.
        let first_new_bb = ir.blocks.len();
        let hdr_params_vec: Vec<Val> = ir.blocks[hdr as usize].params.clone();
        let pre_args_vec: Vec<Val> = ir.pool_slice(pre_args_range).to_vec();
        let back_args_vec: Vec<Val> = ir.pool_slice(back_args_range).to_vec();
        let exit_args_vec: Vec<Val> = ir.pool_slice(exit_args_range).to_vec();

        // Pre-allocate BlockIds for `trip` iterations of `body`.
        let mut body_idx_of: Vec<Option<usize>> = vec![None; orig_blocks];
        for (idx, &b) in body.iter().enumerate() {
            body_idx_of[b as usize] = Some(idx);
        }
        let mut clone_bbs: Vec<Vec<BlockId>> = Vec::with_capacity(trip);
        for _ in 0..trip {
            let mut row = Vec::with_capacity(body.len());
            for _ in 0..body.len() {
                let id = BlockId(ir.blocks.len() as u32);
                ir.blocks.push(Block {
                    params: Vec::new(),
                    insts: Vec::new(),
                    term: Term::Unreachable,
                    preds: 0,
                    is_loop_header: false,
                });
                row.push(id);
            }
            clone_bbs.push(row);
        }

        let mut incoming_args = pre_args_vec;
        subst.extend((subst.len() as u32..ir.val_tys.len() as u32).map(Val));
        for k in 0..trip {
            for (&hp, &av) in hdr_params_vec.iter().zip(&incoming_args) {
                subst[hp.0 as usize] = av;
            }
            // Allocate fresh Vals for every non-hdr param and every inst result in `body`.
            for (bi_pos, &orig_b) in body.iter().enumerate() {
                let new_bb = clone_bbs[k][bi_pos];
                if orig_b != hdr {
                    let orig_params = ir.blocks[orig_b as usize].params.clone();
                    let mut new_params = Vec::with_capacity(orig_params.len());
                    for p in orig_params {
                        let nv = ir.push_val(ir.val_tys[p.0 as usize]);
                        subst[p.0 as usize] = nv;
                        new_params.push(nv);
                    }
                    ir.blocks[new_bb.0 as usize].params = new_params;
                }
                let orig_insts_res: Vec<Val> = ir.blocks[orig_b as usize]
                    .insts
                    .iter()
                    .filter_map(|ins| ins.res)
                    .collect();
                for r in orig_insts_res {
                    let nv = ir.push_val(ir.val_tys[r.0 as usize]);
                    subst[r.0 as usize] = nv;
                }
                let orig_call_rets: Vec<Val> = ir.blocks[orig_b as usize]
                    .insts
                    .iter()
                    .filter_map(|ins| match ins.op {
                        Op::Call { rets, .. } | Op::CallIndirect { rets, .. } => Some(rets),
                        _ => None,
                    })
                    .flat_map(|rets| ir.pool_slice(rets).iter().copied())
                    .collect();
                for rv in orig_call_rets {
                    let nv = ir.push_val(ir.val_tys[rv.0 as usize]);
                    subst[rv.0 as usize] = nv;
                }
            }
            subst.extend((subst.len() as u32..ir.val_tys.len() as u32).map(Val));

            let map_bb = |t: BlockId| -> BlockId {
                if (t.0 as usize) < orig_blocks
                    && let Some(pos) = body_idx_of[t.0 as usize]
                {
                    clone_bbs[k][pos]
                } else {
                    t
                }
            };

            // Clone instructions and terminators for iteration `k`.
            for (bi_pos, &orig_b) in body.iter().enumerate() {
                let new_bb = clone_bbs[k][bi_pos];
                let orig_insts = ir.blocks[orig_b as usize].insts.clone();
                let mut new_insts = Vec::with_capacity(orig_insts.len());
                for ins in orig_insts {
                    let new_res = ins.res.map(|r| subst[r.0 as usize]);
                    let new_op = match ins.op {
                        Op::Call { func, args, rets } => {
                            let av: Vec<Val> = ir
                                .pool_slice(args)
                                .iter()
                                .map(|&v| subst[v.0 as usize])
                                .collect();
                            let rv: Vec<Val> = ir
                                .pool_slice(rets)
                                .iter()
                                .map(|&v| subst[v.0 as usize])
                                .collect();
                            Op::Call {
                                func,
                                args: ir.push_pool(&av).unwrap(),
                                rets: ir.push_pool(&rv).unwrap(),
                            }
                        }
                        Op::CallIndirect {
                            ci_id,
                            idx,
                            args,
                            rets,
                        } => {
                            let av: Vec<Val> = ir
                                .pool_slice(args)
                                .iter()
                                .map(|&v| subst[v.0 as usize])
                                .collect();
                            let rv: Vec<Val> = ir
                                .pool_slice(rets)
                                .iter()
                                .map(|&v| subst[v.0 as usize])
                                .collect();
                            Op::CallIndirect {
                                ci_id,
                                idx: subst[idx.0 as usize],
                                args: ir.push_pool(&av).unwrap(),
                                rets: ir.push_pool(&rv).unwrap(),
                            }
                        }
                        mut op => {
                            rewrite_op_uses(&mut op, &mut ir.val_pool, &subst);
                            op
                        }
                    };
                    new_insts.push(Inst {
                        res: new_res,
                        op: new_op,
                    });
                }
                ir.blocks[new_bb.0 as usize].insts = new_insts;

                let new_term = if orig_b == latch {
                    if k + 1 < trip {
                        Term::Jump {
                            target: clone_bbs[k + 1][0],
                            args: ValRange::EMPTY,
                        }
                    } else {
                        let ev: Vec<Val> =
                            exit_args_vec.iter().map(|&v| subst[v.0 as usize]).collect();
                        Term::Jump {
                            target: exit_bb,
                            args: ir.push_pool(&ev).unwrap(),
                        }
                    }
                } else {
                    match ir.blocks[orig_b as usize].term {
                        Term::Jump { target, args } => {
                            let av: Vec<Val> = ir
                                .pool_slice(args)
                                .iter()
                                .map(|&v| subst[v.0 as usize])
                                .collect();
                            Term::Jump {
                                target: map_bb(target),
                                args: ir.push_pool(&av).unwrap(),
                            }
                        }
                        Term::BranchIf {
                            cond,
                            then_bb,
                            then_args,
                            else_bb,
                            else_args,
                        } => {
                            let tv: Vec<Val> = ir
                                .pool_slice(then_args)
                                .iter()
                                .map(|&v| subst[v.0 as usize])
                                .collect();
                            let ev: Vec<Val> = ir
                                .pool_slice(else_args)
                                .iter()
                                .map(|&v| subst[v.0 as usize])
                                .collect();
                            Term::BranchIf {
                                cond: subst[cond.0 as usize],
                                then_bb: map_bb(then_bb),
                                then_args: ir.push_pool(&tv).unwrap(),
                                else_bb: map_bb(else_bb),
                                else_args: ir.push_pool(&ev).unwrap(),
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
                            let tv: Vec<Val> = ir
                                .pool_slice(then_args)
                                .iter()
                                .map(|&v| subst[v.0 as usize])
                                .collect();
                            let ev: Vec<Val> = ir
                                .pool_slice(else_args)
                                .iter()
                                .map(|&v| subst[v.0 as usize])
                                .collect();
                            Term::CmpBranch {
                                kind,
                                a: subst[a.0 as usize],
                                b: subst[b.0 as usize],
                                then_bb: map_bb(then_bb),
                                then_args: ir.push_pool(&tv).unwrap(),
                                else_bb: map_bb(else_bb),
                                else_args: ir.push_pool(&ev).unwrap(),
                            }
                        }
                        Term::Return { vals } => {
                            let rv: Vec<Val> = ir
                                .pool_slice(vals)
                                .iter()
                                .map(|&v| subst[v.0 as usize])
                                .collect();
                            Term::Return {
                                vals: ir.push_pool(&rv).unwrap(),
                            }
                        }
                        Term::ReturnCall { func, args } => {
                            let av: Vec<Val> = ir
                                .pool_slice(args)
                                .iter()
                                .map(|&v| subst[v.0 as usize])
                                .collect();
                            Term::ReturnCall {
                                func,
                                args: ir.push_pool(&av).unwrap(),
                            }
                        }
                        Term::ReturnCallIndirect { ci_id, idx, args } => {
                            let av: Vec<Val> = ir
                                .pool_slice(args)
                                .iter()
                                .map(|&v| subst[v.0 as usize])
                                .collect();
                            Term::ReturnCallIndirect {
                                ci_id,
                                idx: subst[idx.0 as usize],
                                args: ir.push_pool(&av).unwrap(),
                            }
                        }
                        Term::Unreachable => Term::Unreachable,
                        Term::BrTable { .. }
                        | Term::CallCatch { .. }
                        | Term::CallIndirectCatch { .. }
                        | Term::ThrowActive => unreachable!(),
                    }
                };
                ir.blocks[new_bb.0 as usize].term = new_term;
            }

            incoming_args = back_args_vec.iter().map(|&v| subst[v.0 as usize]).collect();
        }
        if escapes {
            for (bi, bb) in ir.blocks.iter_mut().enumerate().take(first_new_bb) {
                if bi < orig_blocks && in_body[bi] {
                    continue;
                }
                for ins in &mut bb.insts {
                    rewrite_op_uses(&mut ins.op, &mut ir.val_pool, &subst);
                }
                rewrite_term_uses(&mut bb.term, &mut ir.val_pool, &ir.br_tables, &subst);
            }
            const32.resize(ir.val_tys.len(), None);
            def_op.resize(ir.val_tys.len(), None);
        }

        for &v in &body_defs {
            subst[v.0 as usize] = v;
        }

        // Redirect `pre`'s single edge to `hdr` -> `clone_bbs[0][0]` with EMPTY args.
        match &mut ir.blocks[pre as usize].term {
            Term::Jump { target, args } if *target == BlockId(hdr) => {
                *target = clone_bbs[0][0];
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
                if *then_bb == BlockId(hdr) {
                    *then_bb = clone_bbs[0][0];
                    *then_args = ValRange::EMPTY;
                }
                if *else_bb == BlockId(hdr) {
                    *else_bb = clone_bbs[0][0];
                    *else_args = ValRange::EMPTY;
                }
            }
            _ => unreachable!(),
        }
        ir.blocks[hdr as usize].is_loop_header = false;
        for &b in &body {
            touched[b as usize] = true;
        }
        touched[pre as usize] = true;
        unrolled_any = true;
    }

    unrolled_any
}

/// Narrows sparse equality-filtered counted `u32` loops (`for v in init..limit` with step `+1`)
/// whose header executes its body only when `v == k1` or `v == k1 || v == k2` (loop-invariant
/// `k1, k2`) and whose skip path directly increments `v` with zero side effects and unchanged
/// loop-carried state. Rewrites the loop to visit only matching indices in strictly ascending
/// order (at most 1 or 2 iterations), preserving exact side-effect, trap, and aliasing semantics
/// for all inputs including `k1 == k2`, `k1 > k2`, out-of-range keys, and `limit == u32::MAX`.
pub(super) fn narrow_equality_filtered_loops(ir: &mut IrFunc, dom: &CfgDom) -> bool {
    let orig_blocks = ir.blocks.len();
    if orig_blocks < 3 || !ir.blocks.iter().any(|b| b.is_loop_header) {
        return false;
    }
    let mut cand_headers: Vec<u32> = Vec::new();
    for (hi, bb) in ir.blocks.iter().enumerate().skip(1) {
        if bb.is_loop_header
            && bb.insts.is_empty()
            && !bb.params.is_empty()
            && matches!(
                bb.term,
                Term::CmpBranch {
                    kind: CmpBranchKind::I32(CmpOp::Eq | CmpOp::Ne),
                    ..
                }
            )
        {
            cand_headers.push(hi as u32);
        }
    }
    if cand_headers.is_empty() {
        return false;
    }

    let mut def_tables: Option<(Vec<u32>, Vec<Option<i32>>)> = None;

    let mut changed = false;
    let mut touched: HashSet<u32> = fx_set();

    for h in cand_headers {
        if touched.contains(&h) {
            continue;
        }
        let mut back_preds: Vec<u32> = Vec::new();
        let mut outside_preds: Vec<u32> = Vec::new();
        for &p in dom.preds(h) {
            if dom.dominates(h, p) {
                back_preds.push(p);
            } else {
                outside_preds.push(p);
            }
        }
        if back_preds.len() != 1 || outside_preds.is_empty() {
            continue;
        }
        let latch = back_preds[0];
        if latch == h || touched.contains(&latch) {
            continue;
        }
        if outside_preds.iter().any(|&ep| {
            touched.contains(&ep) || matches!(ir.blocks[ep as usize].term, Term::BrTable { .. })
        }) {
            continue;
        }

        let orient_eq = |term: Term| -> Option<(Val, Val, BlockId, ValRange, BlockId, ValRange)> {
            let Term::CmpBranch {
                kind: CmpBranchKind::I32(cop),
                a,
                b,
                then_bb,
                then_args,
                else_bb,
                else_args,
            } = term
            else {
                return None;
            };
            match cop {
                CmpOp::Eq => Some((a, b, then_bb, then_args, else_bb, else_args)),
                CmpOp::Ne => Some((a, b, else_bb, else_args, then_bb, then_args)),
                _ => None,
            }
        };

        let Some((a1, b1, match_bb, match_args, miss1_bb, miss1_args)) =
            orient_eq(ir.blocks[h as usize].term)
        else {
            continue;
        };
        if match_bb.0 == h || match_bb.0 == latch {
            continue;
        }
        if !ir.blocks[h as usize]
            .params
            .iter()
            .any(|&p| (p == a1 || p == b1) && ir.val_tys[p.0 as usize] == Ty::I32)
        {
            continue;
        }

        // Collect natural loop body blocks.
        let mut body_set: HashSet<u32> = fx_set();
        body_set.insert(h);
        body_set.insert(latch);
        let mut wl = vec![latch];
        while let Some(cur) = wl.pop() {
            for &p in dom.preds(cur) {
                if body_set.insert(p) {
                    wl.push(p);
                }
            }
        }
        if body_set.iter().any(|b| touched.contains(b)) || !body_set.contains(&match_bb.0) {
            continue;
        }

        let (def_block, const_i32) = def_tables.get_or_insert_with(|| {
            let mut db = vec![u32::MAX; ir.val_tys.len()];
            let mut ci = vec![None::<i32>; ir.val_tys.len()];
            for (bi, bb) in ir.blocks.iter().enumerate() {
                let bu = bi as u32;
                for &p in &bb.params {
                    db[p.0 as usize] = bu;
                }
                for inst in &bb.insts {
                    if let Some(r) = inst.res {
                        db[r.0 as usize] = bu;
                        if let Op::ConstI32(c) = inst.op {
                            ci[r.0 as usize] = Some(c);
                        }
                    }
                    match inst.op {
                        Op::Call { rets, .. } | Op::CallIndirect { rets, .. } => {
                            for &rv in ir.pool_slice(rets) {
                                db[rv.0 as usize] = bu;
                            }
                        }
                        _ => {}
                    }
                }
            }
            (db, ci)
        });

        let is_inv = |v: Val| -> bool {
            let db = def_block[v.0 as usize];
            db != u32::MAX
                && !body_set.contains(&db)
                && outside_preds.iter().all(|&ep| dom.dominates(db, ep))
        };

        let h_params: Vec<Val> = ir.blocks[h as usize].params.clone();
        let (iv_pos, v, k1) = if let Some(pos) = h_params.iter().position(|&p| p == a1)
            && ir.val_tys[a1.0 as usize] == Ty::I32
            && is_inv(b1)
        {
            (pos, a1, b1)
        } else if let Some(pos) = h_params.iter().position(|&p| p == b1)
            && ir.val_tys[b1.0 as usize] == Ty::I32
            && is_inv(a1)
        {
            (pos, b1, a1)
        } else {
            continue;
        };

        // Helper: resolve a direct edge to `latch` OR a 0-param, 0-inst empty `Jump` trampoline to `latch`.
        let resolve_skip_to_latch =
            |target: BlockId, args: ValRange| -> Option<(ValRange, Option<u32>)> {
                if target.0 == latch {
                    return Some((args, None));
                }
                if args.len == 0
                    && target.0 != h
                    && body_set.contains(&target.0)
                    && ir.blocks[target.0 as usize].params.is_empty()
                    && ir.blocks[target.0 as usize].insts.is_empty()
                    && let Term::Jump {
                        target: jt,
                        args: ja,
                    } = ir.blocks[target.0 as usize].term
                    && jt.0 == latch
                {
                    return Some((ja, Some(target.0)));
                }
                None
            };

        // Match 1-key (`v == k1`) or 2-key (`v == k1 || v == k2`) filter ending at `latch`
        // (directly or via an empty `Jump` trampoline block).
        let (keys, skip_args_range, filter2_bb): (Vec<Val>, ValRange, Option<u32>) =
            if let Some((sa, _)) = resolve_skip_to_latch(miss1_bb, miss1_args) {
                (vec![k1], sa, None)
            } else if miss1_bb.0 != h
                && miss1_bb.0 != match_bb.0
                && body_set.contains(&miss1_bb.0)
                && miss1_args.len == 0
                && ir.blocks[miss1_bb.0 as usize].params.is_empty()
                && ir.blocks[miss1_bb.0 as usize].insts.is_empty()
                && dom.preds(miss1_bb.0).len() == 1
                && dom.preds(miss1_bb.0)[0] == h
            {
                let Some((a2, b2, match2_bb, match2_args, miss2_bb, miss2_args)) =
                    orient_eq(ir.blocks[miss1_bb.0 as usize].term)
                else {
                    continue;
                };
                if match2_bb != match_bb || ir.pool_slice(match2_args) != ir.pool_slice(match_args)
                {
                    continue;
                }
                let Some((sa, _)) = resolve_skip_to_latch(miss2_bb, miss2_args) else {
                    continue;
                };
                let k2 = if a2 == v && is_inv(b2) {
                    b2
                } else if b2 == v && is_inv(a2) {
                    a2
                } else {
                    continue;
                };
                (vec![k1, k2], sa, Some(miss1_bb.0))
            } else {
                continue;
            };

        // Validate `latch`: single `v_next = v + 1` inst, `CmpBranch(v_next <u limit)` back to `h`.
        let lbb = &ir.blocks[latch as usize];
        if lbb.insts.len() != 1 {
            continue;
        }
        let Some(v_next) = lbb.insts[0].res else {
            continue;
        };
        if !matches!(lbb.insts[0].op, Op::I32BinImm(IntBinOp::Add, x, 1) if x == v) {
            continue;
        }
        let Term::CmpBranch {
            kind: CmpBranchKind::I32(l_cop),
            a: la,
            b: lb,
            then_bb: l_tb,
            then_args: l_ta,
            else_bb: l_eb,
            else_args: l_ea,
        } = lbb.term
        else {
            continue;
        };
        let (eff_cop, back_args_range, exit_bb, exit_args_range) = if l_tb.0 == h && l_eb.0 != h {
            (l_cop, l_ta, l_eb, l_ea)
        } else if l_eb.0 == h && l_tb.0 != h {
            (l_cop.invert_int(), l_ea, l_tb, l_ta)
        } else {
            continue;
        };
        if body_set.contains(&exit_bb.0) || exit_bb.0 == 0 || touched.contains(&exit_bb.0) {
            continue;
        }
        let limit = match eff_cop {
            CmpOp::LtU if la == v_next && is_inv(lb) => lb,
            CmpOp::GtU if lb == v_next && is_inv(la) => la,
            _ => continue,
        };
        if ir.val_tys[limit.0 as usize] != Ty::I32 {
            continue;
        }

        let l_params: Vec<Val> = lbb.params.clone();
        let skip_args: Vec<Val> = ir.pool_slice(skip_args_range).to_vec();
        let back_args: Vec<Val> = ir.pool_slice(back_args_range).to_vec();
        let exit_args: Vec<Val> = ir.pool_slice(exit_args_range).to_vec();
        if skip_args.len() != l_params.len()
            || back_args.len() != h_params.len()
            || back_args[iv_pos] != v_next
        {
            continue;
        }
        // Verify skip path is a pure identity on every loop-carried state param `j != iv_pos`.
        let mut skip_id_ok = true;
        for j in 0..h_params.len() {
            if j == iv_pos {
                continue;
            }
            let ba = back_args[j];
            if ba == h_params[j] {
                continue;
            }
            if let Some(lp) = l_params.iter().position(|&p| p == ba)
                && skip_args[lp] == h_params[j]
            {
                continue;
            }
            skip_id_ok = false;
            break;
        }
        if !skip_id_ok {
            continue;
        }
        // Verify every `exit_args` element can be materialized on a 0-hit entry without `v` or `v_next`.
        enum ExitMap {
            HParam(usize),
            Inv(Val),
        }
        let mut exit_map: Vec<ExitMap> = Vec::with_capacity(exit_args.len());
        let mut exit_ok = true;
        for &ev in &exit_args {
            if ev == v || ev == v_next {
                exit_ok = false;
                break;
            }
            let resolved = if let Some(lp) = l_params.iter().position(|&p| p == ev) {
                skip_args[lp]
            } else {
                ev
            };
            if resolved == v || resolved == v_next {
                exit_ok = false;
                break;
            }
            if let Some(j) = h_params.iter().position(|&p| p == resolved) {
                if j == iv_pos {
                    exit_ok = false;
                    break;
                }
                exit_map.push(ExitMap::HParam(j));
            } else if is_inv(resolved) {
                exit_map.push(ExitMap::Inv(resolved));
            } else {
                exit_ok = false;
                break;
            }
        }
        if !exit_ok {
            continue;
        }

        // Verify `v_next` and `l_params` are never used outside `latch`, and `v` is never used outside `body_set`.
        let mut uses_ok = true;
        for (bi, bb) in ir.blocks.iter().enumerate() {
            let bu = bi as u32;
            let in_body = body_set.contains(&bu);
            let is_latch = bu == latch;
            let mut check_u = |u: Val| {
                if !is_latch && (u == v_next || l_params.contains(&u)) {
                    uses_ok = false;
                }
                if !in_body && u == v {
                    uses_ok = false;
                }
            };
            for inst in &bb.insts {
                inst.op.for_each_use(&ir.val_pool, &mut check_u);
            }
            bb.term
                .for_each_use(&ir.val_pool, &ir.br_tables, &mut check_u);
            if !uses_ok {
                break;
            }
        }
        if !uses_ok {
            continue;
        }

        // Collect all outside entry edges to `h` and verify EVERY entry proves `init <u limit`
        // (prevents miscompiling `do { ... } while (++v <u limit)` loops where `init >=u limit`).
        let mut entry_edges: Vec<(u32, bool, Vec<Val>)> = Vec::new(); // (ep, is_then_or_jump, orig_args)
        let mut entries_ok = true;
        for &ep in &outside_preds {
            let term = ir.blocks[ep as usize].term;
            let edge_proves_lt = |init: Val, is_then: bool| -> bool {
                if let (Some(ci), Some(cl)) =
                    (const_i32[init.0 as usize], const_i32[limit.0 as usize])
                    && (ci as u32) < (cl as u32)
                {
                    return true;
                }
                match term {
                    Term::CmpBranch {
                        kind,
                        a: ea,
                        b: eb,
                        then_bb,
                        else_bb,
                        ..
                    } if then_bb != else_bb => match (kind, is_then) {
                        (CmpBranchKind::I32(CmpOp::LtU), true) => ea == init && eb == limit,
                        (CmpBranchKind::I32(CmpOp::GtU), true) => ea == limit && eb == init,
                        (CmpBranchKind::I32(CmpOp::GeU), false) => ea == init && eb == limit,
                        (CmpBranchKind::I32(CmpOp::LeU), false) => ea == limit && eb == init,
                        (CmpBranchKind::I32Imm(CmpOp::GtU, imm), true) => {
                            ea == limit && const_i32[init.0 as usize] == Some(imm)
                        }
                        (CmpBranchKind::I32Imm(CmpOp::LeU, imm), false) => {
                            ea == limit && const_i32[init.0 as usize] == Some(imm)
                        }
                        (CmpBranchKind::I32Imm(CmpOp::Ne, 0), true) => {
                            ea == limit && const_i32[init.0 as usize] == Some(0)
                        }
                        (CmpBranchKind::I32Imm(CmpOp::Eq, 0), false) => {
                            ea == limit && const_i32[init.0 as usize] == Some(0)
                        }
                        (CmpBranchKind::I32Imm(CmpOp::LtU, imm), true) => {
                            ea == init && const_i32[limit.0 as usize] == Some(imm)
                        }
                        (CmpBranchKind::I32Imm(CmpOp::GeU, imm), false) => {
                            ea == init && const_i32[limit.0 as usize] == Some(imm)
                        }
                        _ => false,
                    },
                    Term::BranchIf {
                        cond,
                        then_bb,
                        else_bb,
                        ..
                    } if then_bb != else_bb && is_then => {
                        cond == limit && const_i32[init.0 as usize] == Some(0)
                    }
                    _ => false,
                }
            };
            match term {
                Term::Jump { target, args } if target.0 == h => {
                    let av = ir.pool_slice(args).to_vec();
                    if av.len() != h_params.len() || !edge_proves_lt(av[iv_pos], true) {
                        entries_ok = false;
                        break;
                    }
                    entry_edges.push((ep, true, av));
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
                    if then_bb.0 == h {
                        let av = ir.pool_slice(then_args).to_vec();
                        if av.len() != h_params.len() || !edge_proves_lt(av[iv_pos], true) {
                            entries_ok = false;
                            break;
                        }
                        entry_edges.push((ep, true, av));
                    }
                    if else_bb.0 == h {
                        let av = ir.pool_slice(else_args).to_vec();
                        if av.len() != h_params.len() || !edge_proves_lt(av[iv_pos], false) {
                            entries_ok = false;
                            break;
                        }
                        entry_edges.push((ep, false, av));
                    }
                }
                _ => {
                    entries_ok = false;
                    break;
                }
            }
        }
        if !entries_ok || entry_edges.is_empty() {
            continue;
        }

        // Verify IR caps before mutating.
        let n_entries = entry_edges.len();
        let need_vals = 1 + n_entries * 8;
        let need_pool = (h_params.len() + 1) * (n_entries + 1) + exit_args.len() * n_entries;
        if ir.blocks.len() + n_entries > MAX_BLOCKS_PER_FN
            || ir.val_tys.len() + need_vals > MAX_IR_VALS_PER_FN
            || ir.val_pool.len() + need_pool > MAX_VAL_POOL_PER_FN
        {
            continue;
        }

        // Apply rewrite:
        // 1. Add `next_v: I32` block param to `h`.
        let next_v = ir.push_val(Ty::I32);
        def_block.push(h);
        const_i32.push(None);
        ir.blocks[h as usize].params.push(next_v);

        // 2. Build preheader block(s) computing `(first, second)` in `[init, limit)` using `limit` as sentinel.
        let mut new_back_args = back_args;
        new_back_args[iv_pos] = next_v;
        new_back_args.push(limit);
        let Ok(new_back_range) = ir.push_pool(&new_back_args) else {
            ir.blocks[h as usize].params.pop();
            continue;
        };

        let mut ph_blocks: Vec<(u32, bool, BlockId, Block)> = Vec::with_capacity(n_entries);
        let mut pool_ok = true;
        for (ep, is_then, orig_args) in entry_edges {
            let init = orig_args[iv_pos];
            let init_is_zero = const_i32[init.0 as usize] == Some(0);
            let mut ph_insts: Vec<Inst> = Vec::with_capacity(6);
            let (first, second) = if keys.len() == 1 {
                let k1 = keys[0];
                if init_is_zero {
                    (k1, limit)
                } else {
                    let f = ir.push_val(Ty::I32);
                    def_block.push(u32::MAX);
                    const_i32.push(None);
                    ph_insts.push(Inst {
                        res: Some(f),
                        op: Op::CmpSelect {
                            kind: CmpBranchKind::I32(CmpOp::GeU),
                            a: k1,
                            b: init,
                            tv: k1,
                            fv: limit,
                        },
                    });
                    (f, limit)
                }
            } else {
                let (k1, k2) = (keys[0], keys[1]);
                let lo = ir.push_val(Ty::I32);
                let hi = ir.push_val(Ty::I32);
                let second_cand = ir.push_val(Ty::I32);
                def_block.extend_from_slice(&[u32::MAX; 3]);
                const_i32.extend_from_slice(&[None; 3]);
                ph_insts.push(Inst {
                    res: Some(lo),
                    op: Op::CmpSelect {
                        kind: CmpBranchKind::I32(CmpOp::LtU),
                        a: k1,
                        b: k2,
                        tv: k1,
                        fv: k2,
                    },
                });
                ph_insts.push(Inst {
                    res: Some(hi),
                    op: Op::CmpSelect {
                        kind: CmpBranchKind::I32(CmpOp::LtU),
                        a: k1,
                        b: k2,
                        tv: k2,
                        fv: k1,
                    },
                });
                ph_insts.push(Inst {
                    res: Some(second_cand),
                    op: Op::CmpSelect {
                        kind: CmpBranchKind::I32(CmpOp::Ne),
                        a: hi,
                        b: lo,
                        tv: hi,
                        fv: limit,
                    },
                });
                if init_is_zero {
                    (lo, second_cand)
                } else {
                    let hi_or_lim = ir.push_val(Ty::I32);
                    let f = ir.push_val(Ty::I32);
                    let s = ir.push_val(Ty::I32);
                    def_block.extend_from_slice(&[u32::MAX; 3]);
                    const_i32.extend_from_slice(&[None; 3]);
                    ph_insts.push(Inst {
                        res: Some(hi_or_lim),
                        op: Op::CmpSelect {
                            kind: CmpBranchKind::I32(CmpOp::GeU),
                            a: hi,
                            b: init,
                            tv: hi,
                            fv: limit,
                        },
                    });
                    ph_insts.push(Inst {
                        res: Some(f),
                        op: Op::CmpSelect {
                            kind: CmpBranchKind::I32(CmpOp::GeU),
                            a: lo,
                            b: init,
                            tv: lo,
                            fv: hi_or_lim,
                        },
                    });
                    ph_insts.push(Inst {
                        res: Some(s),
                        op: Op::CmpSelect {
                            kind: CmpBranchKind::I32(CmpOp::GeU),
                            a: lo,
                            b: init,
                            tv: second_cand,
                            fv: limit,
                        },
                    });
                    (f, s)
                }
            };

            let mut ph_then = orig_args.clone();
            ph_then[iv_pos] = first;
            ph_then.push(second);
            let Ok(ph_then_range) = ir.push_pool(&ph_then) else {
                pool_ok = false;
                break;
            };
            let ph_else: Vec<Val> = exit_map
                .iter()
                .map(|m| match *m {
                    ExitMap::HParam(j) => orig_args[j],
                    ExitMap::Inv(iv) => iv,
                })
                .collect();
            let ph_else_range = if ph_else.is_empty() {
                ValRange::EMPTY
            } else {
                match ir.push_pool(&ph_else) {
                    Ok(r) => r,
                    Err(_) => {
                        pool_ok = false;
                        break;
                    }
                }
            };
            let ph_id = BlockId((ir.blocks.len() + ph_blocks.len()) as u32);
            ph_blocks.push((
                ep,
                is_then,
                ph_id,
                Block {
                    params: Vec::new(),
                    insts: ph_insts,
                    term: Term::CmpBranch {
                        kind: CmpBranchKind::I32(CmpOp::LtU),
                        a: first,
                        b: limit,
                        then_bb: BlockId(h),
                        then_args: ph_then_range,
                        else_bb: exit_bb,
                        else_args: ph_else_range,
                    },
                    is_loop_header: false,
                    preds: 1,
                },
            ));
        }
        if !pool_ok {
            ir.blocks[h as usize].params.pop();
            continue;
        }

        // Commit preheaders, retarget outside preds, jump `h -> match_bb`, and rewrite `latch`.
        for (ep, is_then, ph_id, block) in ph_blocks {
            ir.blocks.push(block);
            match &mut ir.blocks[ep as usize].term {
                Term::Jump { target, args } => {
                    *target = ph_id;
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
                    if is_then {
                        *then_bb = ph_id;
                        *then_args = ValRange::EMPTY;
                    } else {
                        *else_bb = ph_id;
                        *else_args = ValRange::EMPTY;
                    }
                }
                _ => unreachable!(),
            }
            touched.insert(ep);
        }
        ir.blocks[h as usize].term = Term::Jump {
            target: match_bb,
            args: match_args,
        };
        ir.blocks[latch as usize].insts.clear();
        ir.blocks[latch as usize].term = Term::CmpBranch {
            kind: CmpBranchKind::I32(CmpOp::LtU),
            a: next_v,
            b: limit,
            then_bb: BlockId(h),
            then_args: new_back_range,
            else_bb: exit_bb,
            else_args: exit_args_range,
        };
        for &b in &body_set {
            touched.insert(b);
        }
        if let Some(f2) = filter2_bb {
            touched.insert(f2);
        }
        touched.insert(exit_bb.0);
        changed = true;
    }

    changed
}

/// Peels the first (`i = 0`) and last (`i = limit - 1`) iterations of a rotated single-block
/// counted loop `for i in 0..limit` that contains boundary-clamping `CmpSelect` ops (`i == 0`
/// and/or `i + 1 >=u limit`), producing a clamp-free interior loop `for j in 0..(limit - 2)`
/// where `i - 1 == j`, `i == j + 1`, `i + 1 == j + 2` fold directly into checked load/store offsets.
pub(super) fn peel_boundary_clamped_loops(ir: &mut IrFunc, module: &X64Module) -> bool {
    if module.memory64 {
        return false;
    }
    let orig_blocks = ir.blocks.len();
    let mut changed = false;

    for bi in 1..orig_blocks {
        if ir.blocks.len() + 5 > MAX_BLOCKS_PER_FN
            || ir.val_tys.len() + 128 > MAX_IR_VALS_PER_FN
            || ir.val_pool.len() + 64 > MAX_VAL_POOL_PER_FN
        {
            break;
        }
        let bb = &ir.blocks[bi];
        if !bb.is_loop_header || bb.params.len() != 1 || bb.insts.is_empty() || bb.insts.len() > 32
        {
            continue;
        }
        let iv_param = bb.params[0];
        if ir.val_tys[iv_param.0 as usize] != Ty::I32 {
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
        if then_bb != bi_id || else_bb == bi_id || then_args.len != 1 || else_args.len != 0 {
            continue;
        }
        let next_i = ir.pool_slice(then_args)[0];
        // Require `next_i = iv_param + 1`.
        let next_i_ok = bb.insts.iter().any(|ins| {
            ins.res == Some(next_i)
                && matches!(ins.op, Op::I32BinImm(IntBinOp::Add, x, 1) if x == iv_param)
        });
        if !next_i_ok {
            continue;
        }
        // Require all instructions in `bi` to be single-result pure or checked loads/stores (no calls/traps).
        let insts_safe = bb.insts.iter().all(|ins| match ins.op {
            Op::Load { checked: true, .. }
            | Op::LoadScaled { .. }
            | Op::Store { checked: true, .. }
            | Op::StoreScaled { .. } => true,
            op => !op.has_side_effect(),
        });
        if !insts_safe {
            continue;
        }
        // Collect all defs inside `bi`.
        let mut bi_defs: Vec<Val> = Vec::with_capacity(bb.insts.len() + 1);
        bi_defs.push(iv_param);
        for ins in &bb.insts {
            if let Some(r) = ins.res {
                bi_defs.push(r);
            }
        }
        let is_bi_def = |v: Val| bi_defs.contains(&v);

        // Normalize continuation test to `next_i <u limit`.
        let limit_v = match kind {
            CmpBranchKind::I32(CmpOp::LtU) if a == next_i && !is_bi_def(b) => b,
            CmpBranchKind::I32(CmpOp::GtU) if b == next_i && !is_bi_def(a) => a,
            _ => continue,
        };

        // Check for at least one interior-foldable boundary `CmpSelect` (`i == 0` or `i + 1 >=u limit`).
        let mut const0_vals: Vec<Val> = Vec::new();
        for obb in &ir.blocks {
            for ins in &obb.insts {
                if let Some(r) = ins.res
                    && matches!(ins.op, Op::ConstI32(0))
                {
                    const0_vals.push(r);
                }
            }
        }
        let is_c0 = |v: Val| const0_vals.contains(&v);
        let classify_interior_select = |op: Op| -> Option<Val> {
            // Direct Wasm `select(a, b, iv)` (`iv != 0 ? a : b`) always selects `a` in the interior (`iv >= 1`).
            if let Op::Select { cond, a, .. } = op {
                if cond == iv_param {
                    return Some(a);
                }
                return None;
            }
            let Op::CmpSelect {
                kind: ck,
                a: ca,
                b: cb,
                tv,
                fv,
            } = op
            else {
                return None;
            };
            match ck {
                // `iv == 0` / `iv != 0` / `iv >u 0` / `iv <=u 0` (interior has `iv >= 1`).
                CmpBranchKind::I32Imm(CmpOp::Eq, 0) | CmpBranchKind::I32Imm(CmpOp::LeU, 0)
                    if ca == iv_param =>
                {
                    Some(fv)
                }
                CmpBranchKind::I32Imm(CmpOp::Ne, 0) | CmpBranchKind::I32Imm(CmpOp::GtU, 0)
                    if ca == iv_param =>
                {
                    Some(tv)
                }
                CmpBranchKind::I32(CmpOp::Eq) | CmpBranchKind::I32(CmpOp::LeU)
                    if ca == iv_param && is_c0(cb) =>
                {
                    Some(fv)
                }
                CmpBranchKind::I32(CmpOp::Eq) if cb == iv_param && is_c0(ca) => Some(fv),
                CmpBranchKind::I32(CmpOp::Ne) | CmpBranchKind::I32(CmpOp::GtU)
                    if ca == iv_param && is_c0(cb) =>
                {
                    Some(tv)
                }
                CmpBranchKind::I32(CmpOp::Ne) | CmpBranchKind::I32(CmpOp::LtU)
                    if cb == iv_param && is_c0(ca) =>
                {
                    Some(tv)
                }
                // `next_i >=u limit` / `next_i <u limit` / `next_i == limit` (interior has `next_i <u limit`).
                CmpBranchKind::I32(CmpOp::GeU) | CmpBranchKind::I32(CmpOp::Eq)
                    if ca == next_i && cb == limit_v =>
                {
                    Some(fv)
                }
                CmpBranchKind::I32(CmpOp::LtU) | CmpBranchKind::I32(CmpOp::Ne)
                    if ca == next_i && cb == limit_v =>
                {
                    Some(tv)
                }
                CmpBranchKind::I32(CmpOp::LeU) | CmpBranchKind::I32(CmpOp::Eq)
                    if ca == limit_v && cb == next_i =>
                {
                    Some(fv)
                }
                CmpBranchKind::I32(CmpOp::GtU) | CmpBranchKind::I32(CmpOp::Ne)
                    if ca == limit_v && cb == next_i =>
                {
                    Some(tv)
                }
                _ => None,
            }
        };
        if !bb
            .insts
            .iter()
            .any(|ins| classify_interior_select(ins.op).is_some())
        {
            continue;
        }

        // Verify no outside block uses any value defined in `bi` and no `BrTable` targets `bi`.
        let mut outside_preds = 0usize;
        let mut safe_cfg = true;
        for (ob, obb) in ir.blocks.iter().enumerate() {
            if ob == bi {
                continue;
            }
            for ins in &obb.insts {
                ins.op.for_each_use(&ir.val_pool, |v| {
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
                    if args.len != 1 {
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
                        if ta.len != 1 {
                            safe_cfg = false;
                        }
                        outside_preds += 1;
                    }
                    if eb == bi_id {
                        if ea.len != 1 {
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
                Term::CallCatch {
                    ok_bb, catch_bb, ..
                }
                | Term::CallIndirectCatch {
                    ok_bb, catch_bb, ..
                } if ok_bb == bi_id || catch_bb == bi_id => {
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

        let orig_insts: Vec<Inst> = ir.blocks[bi].insts.clone();
        let orig_nvals = ir.val_tys.len();

        // Helper to clone `orig_insts` substituting `iv_param -> iv_val` and optionally folding
        // boundary `CmpSelect`s + `(j, j+1, j+2, j+3)` load/store addressing for the interior loop.
        let clone_body = |iv_val: Val, interior_j: Option<Val>, ir_ref: &mut IrFunc| -> Vec<Inst> {
            let mut vmap: Vec<Val> = (0..orig_nvals as u32).map(Val).collect();
            vmap[iv_param.0 as usize] = iv_val;
            let mut j_disp: HashMap<Val, u64> = fx_map();
            if let Some(jv) = interior_j {
                j_disp.insert(jv, 0);
                j_disp.insert(iv_val, 1);
            }
            let mut out = Vec::with_capacity(orig_insts.len());
            for ins in &orig_insts {
                if interior_j.is_some()
                    && let Some(r) = ins.res
                    && let Some(chosen) = classify_interior_select(ins.op)
                {
                    vmap[r.0 as usize] = vmap[chosen.0 as usize];
                    continue;
                }
                let mut op = ins.op;
                // Exhaustively rewrite all operand uses through `vmap` (none of the ops allowed
                // by `insts_safe` reference `val_pool`, and `rewrite_op_uses` covers every `Op`).
                rewrite_op_uses(&mut op, &mut ir_ref.val_pool, &vmap);
                if let Some(jv) = interior_j {
                    match &mut op {
                        Op::Load { addr, offset, .. }
                        | Op::Store { addr, offset, .. }
                        | Op::V128LoadLane { addr, offset, .. } => {
                            if let Some(&d) = j_disp.get(addr)
                                && let Some(noff) = offset.checked_add(d)
                                && noff <= i32::MAX as u64
                            {
                                *addr = jv;
                                *offset = noff;
                            }
                        }
                        _ => {}
                    }
                }
                // Track `j + k` affine relationships for interior load/store offset folding!
                // Restrict to `0..=3`: in the interior loop `j <= limit - 3 <= u32::MAX - 3`,
                // so `j + 0..=3` provably never wraps `u32` (whereas `j + 4` wraps at `limit == u32::MAX`).
                if interior_j.is_some()
                    && let Some(r) = ins.res
                {
                    match op {
                        Op::I32BinImm(IntBinOp::Add, base, k) => {
                            if let Some(&d) = j_disp.get(&base) {
                                let sum = (d as i64) + i64::from(k);
                                if sum == 0 {
                                    vmap[r.0 as usize] = interior_j.unwrap();
                                    continue;
                                } else if (0..=3).contains(&sum) {
                                    let nr = ir_ref.push_val(ir_ref.val_tys[r.0 as usize]);
                                    vmap[r.0 as usize] = nr;
                                    j_disp.insert(nr, sum as u64);
                                    out.push(Inst { res: Some(nr), op });
                                    continue;
                                }
                            }
                        }
                        Op::I32BinImm(IntBinOp::Sub, base, k) => {
                            if let Some(&d) = j_disp.get(&base) {
                                let diff = (d as i64) - i64::from(k);
                                if diff == 0 {
                                    vmap[r.0 as usize] = interior_j.unwrap();
                                    continue;
                                } else if (0..=3).contains(&diff) {
                                    let nr = ir_ref.push_val(ir_ref.val_tys[r.0 as usize]);
                                    vmap[r.0 as usize] = nr;
                                    j_disp.insert(nr, diff as u64);
                                    out.push(Inst { res: Some(nr), op });
                                    continue;
                                }
                            }
                        }
                        _ => {}
                    }
                }
                let new_res = ins.res.map(|r| {
                    let nr = ir_ref.push_val(ir_ref.val_tys[r.0 as usize]);
                    vmap[r.0 as usize] = nr;
                    nr
                });
                out.push(Inst { res: new_res, op });
            }
            out
        };

        let pre_peel_id = BlockId(ir.blocks.len() as u32);
        let pre_peel2_id = BlockId(pre_peel_id.0 + 1);
        let peel_first_id = BlockId(pre_peel_id.0 + 2);
        let interior_id = BlockId(pre_peel_id.0 + 3);
        let peel_last_id = BlockId(pre_peel_id.0 + 4);

        let p_init = ir.push_val(Ty::I32);
        let Ok(p_init_r1) = ir.push_pool(&[p_init]) else {
            continue;
        };
        let Ok(p_init_r2) = ir.push_pool(&[p_init]) else {
            continue;
        };
        let c0 = ir.push_val(Ty::I32);
        let int_lim = ir.push_val(Ty::I32);
        let Ok(j0_range) = ir.push_pool(&[c0]) else {
            continue;
        };
        let mut first_insts = vec![
            Inst {
                res: Some(c0),
                op: Op::ConstI32(0),
            },
            Inst {
                res: Some(int_lim),
                op: Op::I32BinImm(IntBinOp::Sub, limit_v, 2),
            },
        ];
        first_insts.extend(clone_body(c0, None, ir));

        let j_param = ir.push_val(Ty::I32);
        let j_plus_1 = ir.push_val(Ty::I32);
        let Ok(j_back_range) = ir.push_pool(&[j_plus_1]) else {
            continue;
        };
        let mut interior_insts = vec![Inst {
            res: Some(j_plus_1),
            op: Op::I32BinImm(IntBinOp::Add, j_param, 1),
        }];
        interior_insts.extend(clone_body(j_plus_1, Some(j_param), ir));

        let last_i = ir.push_val(Ty::I32);
        let mut last_insts = vec![Inst {
            res: Some(last_i),
            op: Op::I32BinImm(IntBinOp::Sub, limit_v, 1),
        }];
        last_insts.extend(clone_body(last_i, None, ir));

        // Retarget all outside edges entering `bi` -> `pre_peel_id`.
        for (ob, obb) in ir.blocks.iter_mut().enumerate() {
            if ob == bi {
                continue;
            }
            match &mut obb.term {
                Term::Jump { target, .. } => {
                    if *target == bi_id {
                        *target = pre_peel_id;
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
                        *tb = pre_peel_id;
                    }
                    if *eb == bi_id {
                        *eb = pre_peel_id;
                    }
                }
                _ => {}
            }
        }

        ir.blocks.push(Block {
            params: vec![p_init],
            insts: Vec::new(),
            term: Term::CmpBranch {
                kind: CmpBranchKind::I32Imm(CmpOp::Eq, 0),
                a: p_init,
                b: p_init,
                then_bb: pre_peel2_id,
                then_args: ValRange::EMPTY,
                else_bb: bi_id,
                else_args: p_init_r1,
            },
            is_loop_header: false,
            preds: outside_preds as u32,
        });
        ir.blocks.push(Block {
            params: Vec::new(),
            insts: Vec::new(),
            term: Term::CmpBranch {
                kind: CmpBranchKind::I32Imm(CmpOp::GeU, 3),
                a: limit_v,
                b: limit_v,
                then_bb: peel_first_id,
                then_args: ValRange::EMPTY,
                else_bb: bi_id,
                else_args: p_init_r2,
            },
            is_loop_header: false,
            preds: 1,
        });
        ir.blocks.push(Block {
            params: Vec::new(),
            insts: first_insts,
            term: Term::Jump {
                target: interior_id,
                args: j0_range,
            },
            is_loop_header: false,
            preds: 1,
        });
        ir.blocks.push(Block {
            params: vec![j_param],
            insts: interior_insts,
            term: Term::CmpBranch {
                kind: CmpBranchKind::I32(CmpOp::LtU),
                a: j_plus_1,
                b: int_lim,
                then_bb: interior_id,
                then_args: j_back_range,
                else_bb: peel_last_id,
                else_args: ValRange::EMPTY,
            },
            is_loop_header: true,
            preds: 2,
        });
        ir.blocks.push(Block {
            params: Vec::new(),
            insts: last_insts,
            term: Term::Jump {
                target: else_bb,
                args: ValRange::EMPTY,
            },
            is_loop_header: false,
            preds: 1,
        });
        changed = true;
    }

    changed
}

/// Unrolls tight single-block bottom-tested counted loops (`body == [hdr]`, `<= 16` insts)
/// by 4× to cut loop-control overhead and expose cross-iteration ILP (and feed `slp_fuse_v128_wide`
/// on 1× `v128` loops).
///
/// - **Exact constant multiple (`T >= 8 && T % 4 == 0`)**: unrolls 4× in place with zero extra blocks
///   and zero epilogue (supports incrementing and decrementing `I32` loops with exact overflow proofs).
/// - **Dynamic loop-invariant `limit` (`LtU`/`LtS` with constant positive `step`)**: emits a
///   non-wrapping preheader check into a 4× unrolled main loop falling through to the original 1×
///   remainder loop for the trailing `0..=3` iterations.
pub(super) fn unroll_counted_loops_4x(ir: &mut IrFunc, dom: &CfgDom) -> Res<PassResult> {
    const MAX_BODY_INSTS_EXACT: usize = 16;
    const MAX_BODY_INSTS_DYN: usize = 12;
    const MAX_HDR_PARAMS: usize = 8;
    const MAX_FN_BLOCKS: usize = 1024;
    const MAX_FN_INSTS: usize = 8192;

    let orig_blocks = ir.blocks.len();
    if !(2..=MAX_FN_BLOCKS).contains(&orig_blocks) {
        return Ok(PassResult::default());
    }
    let mut total_insts = 0usize;
    let mut has_cand = false;
    for (bi, bb) in ir.blocks.iter().enumerate() {
        total_insts += bb.insts.len();
        if total_insts > MAX_FN_INSTS {
            return Ok(PassResult::default());
        }
        if bi > 0
            && bb.is_loop_header
            && !bb.params.is_empty()
            && bb.params.len() <= MAX_HDR_PARAMS
            && !bb.insts.is_empty()
            && bb.insts.len() <= MAX_BODY_INSTS_EXACT
            && matches!(bb.term, Term::CmpBranch { .. } | Term::BranchIf { .. })
        {
            let ps = dom.preds(bi as u32);
            if ps.len() == 2 && (ps[0] == bi as u32) != (ps[1] == bi as u32) {
                has_cand = true;
            }
        }
    }
    if !has_cand {
        return Ok(PassResult::default());
    }

    let n_orig_vals = ir.val_tys.len();
    let mut def_tables: Option<(Vec<u32>, Vec<Option<Op>>)> = None;

    let const_i32_of = |v: Val, di: &[Option<Op>]| -> Option<i32> {
        let vi = v.0 as usize;
        if vi < di.len()
            && let Some(Op::ConstI32(c)) = di[vi]
        {
            Some(c)
        } else {
            None
        }
    };

    let mut touched = vec![false; orig_blocks];
    let mut changed_cfg = false;
    let mut unrolled_any = false;

    for hdr in 1..orig_blocks as u32 {
        if touched[hdr as usize] {
            continue;
        }
        let bb_hdr = &ir.blocks[hdr as usize];
        if !bb_hdr.is_loop_header
            || bb_hdr.params.is_empty()
            || bb_hdr.params.len() > MAX_HDR_PARAMS
            || bb_hdr.insts.is_empty()
            || bb_hdr.insts.len() > MAX_BODY_INSTS_EXACT
        {
            continue;
        }
        let ps = dom.preds(hdr);
        if ps.len() != 2 || (ps[0] == hdr) == (ps[1] == hdr) {
            continue;
        }
        let pre = if ps[0] == hdr { ps[1] } else { ps[0] };
        if touched[pre as usize] || !dom.dominates(pre, hdr) {
            continue;
        }

        // Reject calls, side-effecting helpers, wide/vectorized ops, div/rem, or already-unrolled SIMD.
        let mut v128_stores = 0usize;
        let mut has_unchecked_mem = false;
        let mut body_ok = true;
        for ins in &bb_hdr.insts {
            match ins.op {
                Op::Call { .. }
                | Op::CallIndirect { .. }
                | Op::MemGrow(_)
                | Op::MemGrowIdx { .. }
                | Op::MemCopy { .. }
                | Op::MemCopyIdx { .. }
                | Op::MemCopyConst { .. }
                | Op::MemFill { .. }
                | Op::MemFillIdx { .. }
                | Op::MemFillConst { .. }
                | Op::MemInit { .. }
                | Op::TableGet { .. }
                | Op::TableSet { .. }
                | Op::TableGrow { .. }
                | Op::TableFill { .. }
                | Op::TableCopy { .. }
                | Op::TableInit { .. }
                | Op::ExnAlloc { .. }
                | Op::ExnSetActive(_)
                | Op::ExnGetActive
                | Op::ExnClearActive
                | Op::ExnGetTag(_)
                | Op::TagId(_)
                | Op::FuncRef(_)
                | Op::ExnGetPayload { .. }
                | Op::PgoFuncEnter(_)
                | Op::PgoRecordCi { .. }
                | Op::SlpWideChain { .. }
                | Op::Avx2ByteMask32 { .. }
                | Op::SimdOuterLoop { .. }
                | Op::F64x4BinMem { .. }
                | Op::F64AxpyLoop { .. }
                | Op::VecElemLoop { .. }
                | Op::VecReduceLoop { .. }
                | Op::MemByteBlur3Div { .. }
                | Op::GcNull
                | Op::ExternNull
                | Op::GcConstI31(_)
                | Op::ExternConstI31(_)
                | Op::RefEq(_, _)
                | Op::RefI31(_)
                | Op::I31GetS(_)
                | Op::I31GetU(_)
                | Op::AnyConvertExtern(_)
                | Op::ExternConvertAny(_)
                | Op::StructNew { .. }
                | Op::StructNewDefault(_)
                | Op::StructNewDesc { .. }
                | Op::StructNewDefaultDesc { .. }
                | Op::RefGetDesc { .. }
                | Op::StructGet { .. }
                | Op::StructSet { .. }
                | Op::ArrayNew { .. }
                | Op::ArrayNewDefault { .. }
                | Op::ArrayNewFixed { .. }
                | Op::ArrayNewData { .. }
                | Op::ArrayNewElem { .. }
                | Op::ArrayGet { .. }
                | Op::ArraySet { .. }
                | Op::ArrayLen(_)
                | Op::ArrayFill { .. }
                | Op::ArrayCopy { .. }
                | Op::ArrayInitData { .. }
                | Op::ArrayInitElem { .. }
                | Op::RefTest { .. }
                | Op::RefCast { .. }
                | Op::RefTestDescEq { .. }
                | Op::RefCastDescEq { .. }
                | Op::AtomicFence
                | Op::AtomicLoad { .. }
                | Op::AtomicStore { .. }
                | Op::AtomicRmw { .. }
                | Op::AtomicCmpxchg { .. }
                | Op::AtomicWait { .. }
                | Op::AtomicNotify { .. }
                | Op::ContNew { .. }
                | Op::ContBind { .. }
                | Op::ContSuspend { .. }
                | Op::ContSwitch { .. }
                | Op::ContResume { .. }
                | Op::ContReadResult { .. }
                | Op::I32Bin(
                    IntBinOp::DivS
                    | IntBinOp::DivU
                    | IntBinOp::DivUNz
                    | IntBinOp::RemS
                    | IntBinOp::RemU
                    | IntBinOp::RemUNz,
                    _,
                    _,
                )
                | Op::I64Bin(
                    IntBinOp::DivS
                    | IntBinOp::DivU
                    | IntBinOp::DivUNz
                    | IntBinOp::RemS
                    | IntBinOp::RemU
                    | IntBinOp::RemUNz,
                    _,
                    _,
                ) => {
                    body_ok = false;
                    break;
                }
                Op::Store {
                    kind: StoreKind::V128,
                    checked,
                    ..
                } => {
                    v128_stores += 1;
                    if !checked {
                        has_unchecked_mem = true;
                    }
                }
                Op::Load { checked: false, .. }
                | Op::Store { checked: false, .. }
                | Op::V128LoadLane { checked: false, .. }
                | Op::V128StoreLane { checked: false, .. }
                | Op::BoundsCheck { .. } => {
                    has_unchecked_mem = true;
                }
                _ => {}
            }
        }
        if !body_ok || v128_stores >= 2 {
            continue;
        }

        let (def_block, def_inst) = def_tables.get_or_insert_with(|| {
            let mut db: Vec<u32> = vec![u32::MAX; n_orig_vals];
            let mut di: Vec<Option<Op>> = vec![None; n_orig_vals];
            for &p in &ir.params {
                db[p.0 as usize] = 0;
            }
            for (bi, bb) in ir.blocks.iter().enumerate() {
                for &p in &bb.params {
                    db[p.0 as usize] = bi as u32;
                }
                for inst in &bb.insts {
                    if let Some(r) = inst.res {
                        db[r.0 as usize] = bi as u32;
                        di[r.0 as usize] = Some(inst.op);
                    }
                }
            }
            (db, di)
        });

        // Extract unique entry edge `(pre -> hdr)` and `entry_args`.
        let entry_args_opt: Option<ValRange> = match ir.blocks[pre as usize].term {
            Term::Jump { target, args } if target.0 == hdr => Some(args),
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
                    Some(then_args)
                } else if else_bb.0 == hdr {
                    Some(else_args)
                } else {
                    None
                }
            }
            _ => None,
        };
        let Some(entry_args) = entry_args_opt else {
            continue;
        };

        let (was_branch_if, kind, a, b, then_bb, then_args, else_bb, else_args) = match bb_hdr.term
        {
            Term::CmpBranch {
                kind,
                a,
                b,
                then_bb,
                then_args,
                else_bb,
                else_args,
            } => (false, kind, a, b, then_bb, then_args, else_bb, else_args),
            Term::BranchIf {
                cond,
                then_bb,
                then_args,
                else_bb,
                else_args,
            } if ir.val_tys[cond.0 as usize] == Ty::I32 => (
                true,
                CmpBranchKind::I32Imm(CmpOp::Ne, 0),
                cond,
                cond,
                then_bb,
                then_args,
                else_bb,
                else_args,
            ),
            _ => continue,
        };
        if (then_bb.0 == hdr) == (else_bb.0 == hdr) {
            continue;
        }
        let stay_on_then = then_bb.0 == hdr;
        let (be_args, exit_bb, exit_args) = if stay_on_then {
            (then_args, else_bb, else_args)
        } else {
            (else_args, then_bb, then_args)
        };
        if exit_bb.0 == 0 || exit_bb.0 == hdr {
            continue;
        }

        #[derive(Clone, Copy)]
        enum UnrollLim {
            Const(i32),
            Val(Val),
        }

        // Identify `(cand, lim, stay_cop, cand_is_a)` for `I32` / `I32Imm`.
        let be_sl = ir.pool_slice(be_args);
        let ent_sl = ir.pool_slice(entry_args);
        if be_sl.len() != bb_hdr.params.len() || ent_sl.len() != bb_hdr.params.len() {
            continue;
        }

        let is_inv = |v: Val| -> bool {
            let vi = v.0 as usize;
            vi < def_block.len()
                && ir.val_tys[vi] == Ty::I32
                && def_block[vi] != u32::MAX
                && def_block[vi] != hdr
                && dom.dominates(def_block[vi], pre)
        };

        #[derive(Clone, Copy)]
        enum UnrollStep {
            Const(u32, bool),
            VarInc(Val),
        }

        let mut matched: Option<(usize, Val, UnrollLim, CmpOp, bool, UnrollStep)> = None;
        let mut try_match = |cand: Val, lim: UnrollLim, stay_cop: CmpOp, cand_is_a: bool| {
            if matched.is_some() {
                return;
            }
            let Some(pos) = be_sl.iter().position(|&v| v == cand) else {
                return;
            };
            let idx = bb_hdr.params[pos];
            if ir.val_tys[idx.0 as usize] != Ty::I32 {
                return;
            }
            let eff_lim = match lim {
                UnrollLim::Const(c) => UnrollLim::Const(c),
                UnrollLim::Val(lv) => {
                    if let Some(c) = const_i32_of(lv, def_inst) {
                        UnrollLim::Const(c)
                    } else if is_inv(lv) {
                        UnrollLim::Val(lv)
                    } else {
                        return;
                    }
                }
            };
            let step_dir: Option<UnrollStep> = match def_inst[cand.0 as usize] {
                Some(Op::I32BinImm(IntBinOp::Add, x, s)) if x == idx => {
                    if (1..=65_536).contains(&s) {
                        Some(UnrollStep::Const(s as u32, true))
                    } else if (-65_536..=-1).contains(&s) {
                        Some(UnrollStep::Const(-s as u32, false))
                    } else {
                        None
                    }
                }
                Some(Op::I32BinImm(IntBinOp::Sub, x, s))
                    if x == idx && (1..=65_536).contains(&s) =>
                {
                    Some(UnrollStep::Const(s as u32, false))
                }
                Some(Op::I32Bin(IntBinOp::Add, x, y)) if x == idx => {
                    if let Some(s) = const_i32_of(y, def_inst) {
                        if (1..=65_536).contains(&s) {
                            Some(UnrollStep::Const(s as u32, true))
                        } else if (-65_536..=-1).contains(&s) {
                            Some(UnrollStep::Const(-s as u32, false))
                        } else {
                            None
                        }
                    } else if is_inv(y) {
                        Some(UnrollStep::VarInc(y))
                    } else {
                        None
                    }
                }
                Some(Op::I32Bin(IntBinOp::Add, x, y)) if y == idx => {
                    if let Some(s) = const_i32_of(x, def_inst) {
                        if (1..=65_536).contains(&s) {
                            Some(UnrollStep::Const(s as u32, true))
                        } else if (-65_536..=-1).contains(&s) {
                            Some(UnrollStep::Const(-s as u32, false))
                        } else {
                            None
                        }
                    } else if is_inv(x) {
                        Some(UnrollStep::VarInc(x))
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some(st_kind) = step_dir {
                matched = Some((pos, cand, eff_lim, stay_cop, cand_is_a, st_kind));
            }
        };

        match kind {
            CmpBranchKind::I32Imm(cop, imm) => {
                let sc = if stay_on_then { cop } else { cop.invert_int() };
                try_match(a, UnrollLim::Const(imm), sc, true);
            }
            CmpBranchKind::I32(cop) => {
                let sc = if stay_on_then { cop } else { cop.invert_int() };
                try_match(a, UnrollLim::Val(b), sc, true);
                try_match(b, UnrollLim::Val(a), sc.swap(), false);
            }
            _ => {}
        }
        let Some((idx_pos, cand, lim, stay_cop, cand_is_a, step_kind)) = matched else {
            continue;
        };

        let init_idx = ent_sl[idx_pos];
        if ir.val_tys[init_idx.0 as usize] != Ty::I32 {
            continue;
        }

        // Compute exact constant trip count when `init_idx`, `lim`, and `step` are constant.
        let exact_trips: Option<u64> =
            if let (Some(ic), UnrollLim::Const(lc), UnrollStep::Const(step, dir_inc)) =
                (const_i32_of(init_idx, def_inst), lim, step_kind)
            {
                let st64 = u64::from(step);
                let iu = u64::from(ic as u32);
                let lu = u64::from(lc as u32);
                let is = i64::from(ic);
                let ls = i64::from(lc);
                if dir_inc {
                    match stay_cop {
                        CmpOp::LtU if iu < lu => {
                            let t = (lu - iu - 1) / st64 + 1;
                            (iu + t * st64 <= u64::from(u32::MAX)).then_some(t)
                        }
                        CmpOp::LeU if iu <= lu => {
                            let t = (lu - iu) / st64 + 1;
                            (iu + t * st64 <= u64::from(u32::MAX)).then_some(t)
                        }
                        CmpOp::Ne if iu < lu && (lu - iu) % st64 == 0 => {
                            let t = (lu - iu) / st64;
                            (iu + t * st64 <= u64::from(u32::MAX)).then_some(t)
                        }
                        CmpOp::LtS if is < ls => {
                            let t = ((ls - is) as u64 - 1) / st64 + 1;
                            (is + (t as i64) * (st64 as i64) <= i64::from(i32::MAX)).then_some(t)
                        }
                        CmpOp::LeS if is <= ls => {
                            let t = ((ls - is) as u64) / st64 + 1;
                            (is + (t as i64) * (st64 as i64) <= i64::from(i32::MAX)).then_some(t)
                        }
                        _ => None,
                    }
                } else {
                    match stay_cop {
                        CmpOp::GtU if iu > lu => {
                            let t = (iu - lu - 1) / st64 + 1;
                            (iu >= t * st64).then_some(t)
                        }
                        CmpOp::GeU if iu >= lu => {
                            let t = (iu - lu) / st64 + 1;
                            (iu >= t * st64).then_some(t)
                        }
                        CmpOp::Ne if iu > lu && (iu - lu) % st64 == 0 => Some((iu - lu) / st64),
                        CmpOp::GtS if is > ls => {
                            let t = ((is - ls) as u64 - 1) / st64 + 1;
                            (is - (t as i64) * (st64 as i64) >= i64::from(i32::MIN)).then_some(t)
                        }
                        _ => None,
                    }
                }
            } else {
                None
            };

        // ---- Sub-case 1: Exact constant multiple `T >= 8 && T % 4 == 0` (in-place, 0 new blocks!) ----
        if let Some(t) = exact_trips
            && t >= 8
            && t % 4 == 0
        {
            let orig_insts = ir.blocks[hdr as usize].insts.clone();
            let orig_params = ir.blocks[hdr as usize].params.clone();
            let orig_be_vec: Vec<Val> = ir.pool_slice(be_args).to_vec();
            let orig_ex_vec: Vec<Val> = ir.pool_slice(exit_args).to_vec();
            let n_defs_per_iter = orig_insts.iter().filter(|i| i.res.is_some()).count();
            if ir.val_tys.len() + 3 * n_defs_per_iter > MAX_IR_VALS_PER_FN
                || ir.val_pool.len() + orig_be_vec.len() + orig_ex_vec.len() > MAX_VAL_POOL_PER_FN
            {
                continue;
            }

            // Check if any value defined in `hdr` is used directly outside `hdr`.
            let mut outside_use_blocks: Vec<usize> = Vec::new();
            let mut outside_dom_ok = true;
            for b_idx in 0..ir.blocks.len() {
                if b_idx == hdr as usize {
                    continue;
                }
                let mut uses_hdr = false;
                for ins in &ir.blocks[b_idx].insts {
                    ins.op.for_each_use(&ir.val_pool, |v| {
                        let vi = v.0 as usize;
                        if vi < def_block.len() && def_block[vi] == hdr {
                            uses_hdr = true;
                        }
                    });
                }
                ir.blocks[b_idx]
                    .term
                    .for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                        let vi = v.0 as usize;
                        if vi < def_block.len() && def_block[vi] == hdr {
                            uses_hdr = true;
                        }
                    });
                if uses_hdr {
                    if b_idx >= orig_blocks || !dom.dominates(hdr, b_idx as u32) {
                        outside_dom_ok = false;
                        break;
                    }
                    outside_use_blocks.push(b_idx);
                }
            }
            if !outside_dom_ok {
                continue;
            }

            // Clone 3 more sequential copies inside `hdr`, chaining `prev_be -> cur_params`.
            let mut prev_be = orig_be_vec.clone();
            let mut last_map: HashMap<Val, Val> = fx_map_cap(orig_params.len() + n_defs_per_iter);
            for _copy in 1..4 {
                last_map.clear();
                for (pi, &hp) in orig_params.iter().enumerate() {
                    last_map.insert(hp, prev_be[pi]);
                }
                for mut ins in orig_insts.clone() {
                    remap_op_uses_map(&mut ins.op, &last_map);
                    if let Some(old_r) = ins.res {
                        let nr = ir.push_val(ir.val_tys[old_r.0 as usize]);
                        def_block.push(hdr);
                        def_inst.push(Some(ins.op));
                        last_map.insert(old_r, nr);
                        ins.res = Some(nr);
                    }
                    ir.blocks[hdr as usize].insts.push(ins);
                }
                prev_be = orig_be_vec
                    .iter()
                    .map(|v| last_map.get(v).copied().unwrap_or(*v))
                    .collect();
            }

            let new_be_range = ir.push_pool(&prev_be)?;
            let new_ex_vec: Vec<Val> = orig_ex_vec
                .iter()
                .map(|v| last_map.get(v).copied().unwrap_or(*v))
                .collect();
            let new_ex_range = ir.push_pool(&new_ex_vec)?;
            let new_cand = last_map.get(&cand).copied().unwrap_or(cand);
            let (new_a, new_b) = match kind {
                CmpBranchKind::I32Imm(..) => (new_cand, new_cand),
                CmpBranchKind::I32(_) => {
                    if cand_is_a {
                        (new_cand, b)
                    } else {
                        (a, new_cand)
                    }
                }
                _ => unreachable!(),
            };
            ir.blocks[hdr as usize].term = if was_branch_if {
                Term::BranchIf {
                    cond: new_cand,
                    then_bb,
                    then_args: if stay_on_then {
                        new_be_range
                    } else {
                        new_ex_range
                    },
                    else_bb,
                    else_args: if stay_on_then {
                        new_ex_range
                    } else {
                        new_be_range
                    },
                }
            } else {
                Term::CmpBranch {
                    kind,
                    a: new_a,
                    b: new_b,
                    then_bb,
                    then_args: if stay_on_then {
                        new_be_range
                    } else {
                        new_ex_range
                    },
                    else_bb,
                    else_args: if stay_on_then {
                        new_ex_range
                    } else {
                        new_be_range
                    },
                }
            };

            if !outside_use_blocks.is_empty() {
                // Single-step parallel substitution from `last_map` (NOT transitive `resolve_subst`!):
                // cyclic swap (`a -> b, b -> a`) and shift-register (`d -> a, a -> x2`) loop-carried
                // parameters must be remapped exactly once to their Copy-3 values.
                let mut pool = std::mem::take(&mut ir.val_pool);
                let remap_once = |v: &mut Val| {
                    if let Some(&nv) = last_map.get(v) {
                        *v = nv;
                    }
                };
                for b_idx in outside_use_blocks {
                    for ins in &mut ir.blocks[b_idx].insts {
                        rewrite_op_uses_with(&mut ins.op, &mut pool, remap_once);
                    }
                    rewrite_term_uses_with(
                        &mut ir.blocks[b_idx].term,
                        &mut pool,
                        &ir.br_tables,
                        remap_once,
                    );
                }
                ir.val_pool = pool;
            }
            touched[hdr as usize] = true;
            unrolled_any = true;
            continue;
        }

        // ---- Sub-case 2: Dynamic loop-invariant limit/stride (`LtU`/`LtS` inc OR countdown `i -= 1 != 0`, fast loop) ----
        let is_dec_nz = matches!(step_kind, UnrollStep::Const(1, false))
            && stay_cop == CmpOp::Ne
            && matches!(lim, UnrollLim::Const(0));
        let sub2_ok = match step_kind {
            UnrollStep::Const(step, dir_inc) => {
                !has_unchecked_mem
                    && (is_dec_nz || (dir_inc && matches!(stay_cop, CmpOp::LtU | CmpOp::LtS)))
                    && step <= 16_384
                    && ir.blocks[hdr as usize].insts.len() <= MAX_BODY_INSTS_DYN
            }
            UnrollStep::VarInc(_) => {
                !has_unchecked_mem
                    && stay_cop == CmpOp::LtU
                    && ir.blocks[hdr as usize].insts.len() <= MAX_BODY_INSTS_DYN
            }
        };
        if !sub2_ok {
            continue;
        }
        // Skip small constant trip counts `< 8`.
        if exact_trips.is_some_and(|t| t < 8) {
            continue;
        }
        let is_signed = stay_cop == CmpOp::LtS;
        // Require no direct outside uses of `hdr` defs (all post-loop values flow via `exit_args`).
        let mut has_direct_outside_use = false;
        for b_idx in 0..ir.blocks.len() {
            if b_idx == hdr as usize {
                continue;
            }
            for ins in &ir.blocks[b_idx].insts {
                ins.op.for_each_use(&ir.val_pool, |v| {
                    let vi = v.0 as usize;
                    if vi < def_block.len() && def_block[vi] == hdr {
                        has_direct_outside_use = true;
                    }
                });
            }
            ir.blocks[b_idx]
                .term
                .for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                    let vi = v.0 as usize;
                    if vi < def_block.len() && def_block[vi] == hdr {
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

        let orig_insts = ir.blocks[hdr as usize].insts.clone();
        let orig_params = ir.blocks[hdr as usize].params.clone();
        let orig_ent_vec: Vec<Val> = ir.pool_slice(entry_args).to_vec();
        let orig_be_vec: Vec<Val> = ir.pool_slice(be_args).to_vec();
        let orig_ex_vec: Vec<Val> = ir.pool_slice(exit_args).to_vec();
        let n_defs_per_iter = orig_insts.iter().filter(|i| i.res.is_some()).count();
        let est_blocks = 6;
        let est_vals = orig_params.len() + 4 * n_defs_per_iter + 12;
        let est_pool = orig_ent_vec.len() * 6 + orig_be_vec.len() * 2 + orig_ex_vec.len();
        if ir.blocks.len() + est_blocks > MAX_BLOCKS_PER_FN
            || ir.val_tys.len() + est_vals > MAX_IR_VALS_PER_FN
            || ir.val_pool.len() + est_pool > MAX_VAL_POOL_PER_FN
        {
            continue;
        }

        let const_bounds: Option<(u32, u32, u32)> = match step_kind {
            UnrollStep::Const(step, _) => {
                let step4 = step * 4;
                let step3 = step * 3;
                let cap: u32 = if is_signed {
                    (i32::MAX as u32) - (step4 - 1)
                } else {
                    u32::MAX - (step4 - 1)
                };
                if !is_dec_nz && let UnrollLim::Const(lc) = lim {
                    let lu = lc as u32;
                    if is_signed {
                        if lc < step4 as i32 || lc > cap as i32 {
                            continue;
                        }
                    } else if lu < step4 || lu > cap {
                        continue;
                    }
                }
                Some((step4, step3, cap))
            }
            UnrollStep::VarInc(_) => {
                if let UnrollLim::Const(lc) = lim
                    && (lc as u32) < 4
                {
                    continue;
                }
                None
            }
        };

        // Build `hdr4` (4× unrolled body) and `rem_check_bb` (1× remainder check).
        let hdr4_id = BlockId(ir.blocks.len() as u32);
        let rem_bb_id = BlockId(hdr4_id.0 + 1);
        let dispatch_bb = BlockId(hdr4_id.0 + 2);

        let mut hdr4_params = Vec::with_capacity(orig_params.len());
        for &hp in &orig_params {
            let np = ir.push_val(ir.val_tys[hp.0 as usize]);
            def_block.push(hdr4_id.0);
            def_inst.push(None);
            hdr4_params.push(np);
        }
        let mut hdr4_insts = Vec::with_capacity(orig_insts.len() * 4);
        let mut prev_be = hdr4_params.clone();
        let mut last_map: HashMap<Val, Val> = fx_map_cap(orig_params.len() + n_defs_per_iter);
        for _copy in 0..4 {
            last_map.clear();
            for (pi, &hp) in orig_params.iter().enumerate() {
                last_map.insert(hp, prev_be[pi]);
            }
            for mut ins in orig_insts.clone() {
                remap_op_uses_map(&mut ins.op, &last_map);
                if let Some(old_r) = ins.res {
                    let nr = ir.push_val(ir.val_tys[old_r.0 as usize]);
                    def_block.push(hdr4_id.0);
                    def_inst.push(Some(ins.op));
                    last_map.insert(old_r, nr);
                    ins.res = Some(nr);
                }
                hdr4_insts.push(ins);
            }
            prev_be = orig_be_vec
                .iter()
                .map(|v| last_map.get(v).copied().unwrap_or(*v))
                .collect();
        }
        let cand4 = last_map.get(&cand).copied().unwrap_or(cand);
        let hdr4_be_args = ir.push_pool(&prev_be)?;
        let rem_be_args = ir.push_pool(&prev_be)?;
        let rem_ex_vec: Vec<Val> = orig_ex_vec
            .iter()
            .map(|v| last_map.get(v).copied().unwrap_or(*v))
            .collect();
        let rem_ex_args = ir.push_pool(&rem_ex_vec)?;

        // Pre-allocate dynamic `lim_m3` value (for `UnrollLim::Val` or `UnrollStep::VarInc`) so `hdr4` can use it.
        let need_dyn_lim_m3 =
            matches!(step_kind, UnrollStep::VarInc(_)) || matches!(lim, UnrollLim::Val(_));
        let lim_m3_val: Option<Val> = if need_dyn_lim_m3 {
            let v = ir.push_val(Ty::I32);
            def_block.push(u32::MAX);
            def_inst.push(None);
            Some(v)
        } else {
            None
        };
        let (hdr4_cmp_kind, hdr4_cmp_b) = if is_dec_nz {
            (CmpBranchKind::I32Imm(CmpOp::GeU, 4), cand4)
        } else if let Some(lm3_v) = lim_m3_val {
            (CmpBranchKind::I32(stay_cop), lm3_v)
        } else if let (UnrollLim::Const(lc), Some((_, step3, _))) = (lim, const_bounds) {
            let lm3 = (lc as u32).wrapping_sub(step3) as i32;
            (CmpBranchKind::I32Imm(stay_cop, lm3), cand4)
        } else {
            unreachable!()
        };
        let (rem_cmp_kind, rem_cmp_b) = if is_dec_nz {
            (CmpBranchKind::I32Imm(CmpOp::Ne, 0), cand4)
        } else {
            match lim {
                UnrollLim::Const(lc) => (CmpBranchKind::I32Imm(stay_cop, lc), cand4),
                UnrollLim::Val(lv) => (CmpBranchKind::I32(stay_cop), lv),
            }
        };

        changed_cfg = true;
        ir.blocks.push(Block {
            params: hdr4_params,
            insts: hdr4_insts,
            term: Term::CmpBranch {
                kind: hdr4_cmp_kind,
                a: cand4,
                b: hdr4_cmp_b,
                then_bb: hdr4_id,
                then_args: hdr4_be_args,
                else_bb: rem_bb_id,
                else_args: ValRange::EMPTY,
            },
            is_loop_header: true,
            preds: 2,
        });
        ir.blocks.push(Block {
            params: Vec::new(),
            insts: Vec::new(),
            term: Term::CmpBranch {
                kind: rem_cmp_kind,
                a: cand4,
                b: rem_cmp_b,
                then_bb: BlockId(hdr),
                then_args: rem_be_args,
                else_bb: exit_bb,
                else_args: rem_ex_args,
            },
            is_loop_header: false,
            preds: 1,
        });

        // Retarget `pre`'s unique `hdr` edge to `dispatch_bb`.
        match &mut ir.blocks[pre as usize].term {
            Term::Jump { target, args } if target.0 == hdr => {
                *target = dispatch_bb;
                *args = ValRange::EMPTY;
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
                if tb.0 == hdr {
                    *tb = dispatch_bb;
                    *ta = ValRange::EMPTY;
                } else {
                    *eb = dispatch_bb;
                    *ea = ValRange::EMPTY;
                }
            }
            _ => unreachable!(),
        }

        // Emit guard chain starting at `dispatch_bb`: on failure -> `hdr(orig_ent)`, on pass -> `hdr4(orig_ent)`.
        let mut cur_bb = dispatch_bb;
        let mut cur_insts: Vec<Inst> = Vec::new();
        let mut slow_cnt = 0u32;
        let mut push_g = |ir: &mut IrFunc,
                          cur_bb: &mut BlockId,
                          cur_insts: &mut Vec<Inst>,
                          kind: CmpBranchKind,
                          ga: Val,
                          gb: Val,
                          is_final: bool|
         -> Res<()> {
            let slow_args = if slow_cnt == 0 {
                entry_args
            } else {
                ir.push_pool(&orig_ent_vec)?
            };
            slow_cnt += 1;
            let (ntb, nta) = if is_final {
                (hdr4_id, ir.push_pool(&orig_ent_vec)?)
            } else {
                (BlockId(cur_bb.0 + 1), ValRange::EMPTY)
            };
            ir.blocks.push(Block {
                params: Vec::new(),
                insts: std::mem::take(cur_insts),
                term: Term::CmpBranch {
                    kind,
                    a: ga,
                    b: gb,
                    then_bb: ntb,
                    then_args: nta,
                    else_bb: BlockId(hdr),
                    else_args: slow_args,
                },
                is_loop_header: false,
                preds: 1,
            });
            if !is_final {
                *cur_bb = ntb;
            }
            Ok(())
        };

        if is_dec_nz {
            push_g(
                ir,
                &mut cur_bb,
                &mut cur_insts,
                CmpBranchKind::I32Imm(CmpOp::GeU, 4),
                init_idx,
                init_idx,
                true,
            )?;
        } else if let UnrollStep::VarInc(step_v) = step_kind {
            // Wrap-safe guard chain for variable stride `S = step_v`, `L = lim` (`LtU`):
            //   1. `S >=u 1`
            //   2. `S <=u (L >>u 2)`           => `4*S <= L` (so `3*S` & `L - 3*S` never wrap)
            //   3. `L <=u 0u32.wrapping_sub(S)` => `L + S <= 2^32` (so `x < L - 3*S` implies `x + 4*S <= L + S - 1 <= u32::MAX`)
            //   4. `init_idx <u L - 3*S`
            let mut emit_i32 =
                |ir: &mut IrFunc, bb: BlockId, insts: &mut Vec<Inst>, op: Op| -> Val {
                    let v = ir.push_val(Ty::I32);
                    def_block.push(bb.0);
                    def_inst.push(Some(op));
                    insts.push(Inst { res: Some(v), op });
                    v
                };
            push_g(
                ir,
                &mut cur_bb,
                &mut cur_insts,
                CmpBranchKind::I32Imm(CmpOp::GeU, 1),
                step_v,
                step_v,
                false,
            )?;
            let lm3_v = lim_m3_val.unwrap();
            match lim {
                UnrollLim::Val(lv) => {
                    let lv_div4 = emit_i32(
                        ir,
                        cur_bb,
                        &mut cur_insts,
                        Op::I32BinImm(IntBinOp::ShrU, lv, 2),
                    );
                    push_g(
                        ir,
                        &mut cur_bb,
                        &mut cur_insts,
                        CmpBranchKind::I32(CmpOp::LeU),
                        step_v,
                        lv_div4,
                        false,
                    )?;
                    let zero_v = emit_i32(ir, cur_bb, &mut cur_insts, Op::ConstI32(0));
                    let neg_s = emit_i32(
                        ir,
                        cur_bb,
                        &mut cur_insts,
                        Op::I32Bin(IntBinOp::Sub, zero_v, step_v),
                    );
                    push_g(
                        ir,
                        &mut cur_bb,
                        &mut cur_insts,
                        CmpBranchKind::I32(CmpOp::LeU),
                        lv,
                        neg_s,
                        false,
                    )?;
                    let s3_v = emit_i32(
                        ir,
                        cur_bb,
                        &mut cur_insts,
                        Op::I32BinImm(IntBinOp::Mul, step_v, 3),
                    );
                    let sub_op = Op::I32Bin(IntBinOp::Sub, lv, s3_v);
                    def_block[lm3_v.0 as usize] = cur_bb.0;
                    def_inst[lm3_v.0 as usize] = Some(sub_op);
                    cur_insts.push(Inst {
                        res: Some(lm3_v),
                        op: sub_op,
                    });
                    push_g(
                        ir,
                        &mut cur_bb,
                        &mut cur_insts,
                        CmpBranchKind::I32(CmpOp::LtU),
                        init_idx,
                        lm3_v,
                        true,
                    )?;
                }
                UnrollLim::Const(lc) => {
                    let lu = lc as u32;
                    let max_s = (lu >> 2).min(0u32.wrapping_sub(lu));
                    push_g(
                        ir,
                        &mut cur_bb,
                        &mut cur_insts,
                        CmpBranchKind::I32Imm(CmpOp::LeU, max_s as i32),
                        step_v,
                        step_v,
                        false,
                    )?;
                    let s3_v = emit_i32(
                        ir,
                        cur_bb,
                        &mut cur_insts,
                        Op::I32BinImm(IntBinOp::Mul, step_v, 3),
                    );
                    let lc_v = emit_i32(ir, cur_bb, &mut cur_insts, Op::ConstI32(lc));
                    let sub_op = Op::I32Bin(IntBinOp::Sub, lc_v, s3_v);
                    def_block[lm3_v.0 as usize] = cur_bb.0;
                    def_inst[lm3_v.0 as usize] = Some(sub_op);
                    cur_insts.push(Inst {
                        res: Some(lm3_v),
                        op: sub_op,
                    });
                    push_g(
                        ir,
                        &mut cur_bb,
                        &mut cur_insts,
                        CmpBranchKind::I32(CmpOp::LtU),
                        init_idx,
                        lm3_v,
                        true,
                    )?;
                }
            }
        } else {
            let (step4, step3, cap) = const_bounds.unwrap();
            if is_signed && !const_i32_of(init_idx, def_inst).is_some_and(|c| c >= 0) {
                push_g(
                    ir,
                    &mut cur_bb,
                    &mut cur_insts,
                    CmpBranchKind::I32Imm(CmpOp::GeS, 0),
                    init_idx,
                    init_idx,
                    false,
                )?;
            }
            if let UnrollLim::Val(lv) = lim {
                let ge_op = if is_signed { CmpOp::GeS } else { CmpOp::GeU };
                let le_op = if is_signed { CmpOp::LeS } else { CmpOp::LeU };
                push_g(
                    ir,
                    &mut cur_bb,
                    &mut cur_insts,
                    CmpBranchKind::I32Imm(ge_op, step4 as i32),
                    lv,
                    lv,
                    false,
                )?;
                push_g(
                    ir,
                    &mut cur_bb,
                    &mut cur_insts,
                    CmpBranchKind::I32Imm(le_op, cap as i32),
                    lv,
                    lv,
                    false,
                )?;
                let lm3_v = lim_m3_val.unwrap();
                let sub_op = Op::I32BinImm(IntBinOp::Sub, lv, step3 as i32);
                def_block[lm3_v.0 as usize] = cur_bb.0;
                def_inst[lm3_v.0 as usize] = Some(sub_op);
                cur_insts.push(Inst {
                    res: Some(lm3_v),
                    op: sub_op,
                });
                push_g(
                    ir,
                    &mut cur_bb,
                    &mut cur_insts,
                    CmpBranchKind::I32(stay_cop),
                    init_idx,
                    lm3_v,
                    true,
                )?;
            } else if let UnrollLim::Const(lc) = lim {
                let lm3 = (lc as u32).wrapping_sub(step3) as i32;
                push_g(
                    ir,
                    &mut cur_bb,
                    &mut cur_insts,
                    CmpBranchKind::I32Imm(stay_cop, lm3),
                    init_idx,
                    init_idx,
                    true,
                )?;
            }
        }

        touched[hdr as usize] = true;
        touched[pre as usize] = true;
        unrolled_any = true;
    }

    Ok(PassResult {
        changed_ir: unrolled_any,
        changed_cfg,
    })
}
