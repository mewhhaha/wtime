//! Independent SSA IR and register-allocation verifiers for `--backend x64`.
//!
//! - `verify_ir`: independently recomputes CFG predecessors from terminators, computes
//!   exact dominators over reachable blocks, and verifies SSA single-definition, dominance
//!   of every use, block-parameter arity/type matching, and opcode/terminator type soundness.
//! - `verify_alloc`: independently recomputes cross-block liveness across the linear block
//!   order and verifies register class & allocatable-set membership, callee-save tracking,
//!   physical register & spill-range disjointness across all simultaneously live values,
//!   clobber safety across calls/helpers/div/shifts, distinct edge destinations, and frame sizing.

use std::collections::HashSet;

use wtime_types::ValType;

use super::ir::{
    CmpBranchKind, FloatBinOp, GcFieldLoadKind, GcHeapTarget, IntBinOp, IrFunc, Op, Term, Ty, Val,
    ValRange, ValRefKind, VecElemKind, VecReduceKind,
};
use super::module::{GcCompositeInfo, MAX_FRAME_BYTES, X64Module};
use super::regalloc::{
    AllocConfig, AllocResult, HelperKind, Loc, MASK_GP_CALLER, MASK_RAX_RDX, MASK_RCX,
    MASK_XMM_CALLER, RematConst, XMM_CALLEE_SAVED, helper_clobbers, layout_args, layout_rets,
};

fn check_val_range(ir: &IrFunc, r: ValRange, ctx: &str) -> Result<(), String> {
    let start = r.start as usize;
    let len = r.len as usize;
    let end = start
        .checked_add(len)
        .ok_or_else(|| format!("verify_ir fn {}: {ctx} ValRange overflow", ir.func_index))?;
    if end > ir.val_pool.len() {
        return Err(format!(
            "verify_ir fn {}: {ctx} ValRange {}..{} exceeds val_pool len {}",
            ir.func_index,
            start,
            end,
            ir.val_pool.len()
        ));
    }
    Ok(())
}

fn val_ty(ir: &IrFunc, v: Val, ctx: &str) -> Result<Ty, String> {
    ir.val_tys.get(v.0 as usize).copied().ok_or_else(|| {
        format!(
            "verify_ir fn {}: {ctx} val v{} out of range ({})",
            ir.func_index,
            v.0,
            ir.val_tys.len()
        )
    })
}

fn check_edge(
    ir: &IrFunc,
    from_bb: usize,
    target_bb: u32,
    args: ValRange,
    ctx: &str,
) -> Result<(), String> {
    check_val_range(ir, args, ctx)?;
    let target = ir.blocks.get(target_bb as usize).ok_or_else(|| {
        format!(
            "verify_ir fn {} bb{from_bb}: {ctx} target bb{target_bb} out of range ({})",
            ir.func_index,
            ir.blocks.len()
        )
    })?;
    let arg_vals = ir.pool_slice(args);
    if arg_vals.len() != target.params.len() {
        return Err(format!(
            "verify_ir fn {} bb{from_bb}: {ctx} edge to bb{target_bb} arity mismatch ({} args vs {} params)",
            ir.func_index,
            arg_vals.len(),
            target.params.len()
        ));
    }
    for (idx, (&a, &p)) in arg_vals.iter().zip(&target.params).enumerate() {
        let at = val_ty(ir, a, ctx)?;
        let pt = val_ty(ir, p, ctx)?;
        if at != pt {
            return Err(format!(
                "verify_ir fn {} bb{from_bb}: {ctx} edge to bb{target_bb} arg {idx} type mismatch ({at:?} vs {pt:?})",
                ir.func_index
            ));
        }
        if ir.uses_gc {
            let ark = ir.val_ref_kind(a);
            let prk = ir.val_ref_kind(p);
            if ark != ValRefKind::None && prk != ValRefKind::None && ark != prk {
                return Err(format!(
                    "verify_ir fn {} bb{from_bb}: {ctx} edge to bb{target_bb} arg {idx} ref-kind mismatch ({ark:?} vs {prk:?})",
                    ir.func_index
                ));
            }
        }
    }
    Ok(())
}

/// Verifies SSA structure, CFG edge arities/types, dominator validity, and opcode type soundness.
/// Independently recomputes predecessors from terminators instead of trusting `bb.preds`.
pub fn verify_ir(ir: &IrFunc, module: &X64Module) -> Result<(), String> {
    if ir.uses_gc && ir.val_ref_kinds.len() != ir.val_tys.len() {
        return Err(format!(
            "verify_ir fn {}: val_ref_kinds.len() ({}) != val_tys.len() ({})",
            ir.func_index,
            ir.val_ref_kinds.len(),
            ir.val_tys.len()
        ));
    }
    if ir.blocks.is_empty() {
        return Err(format!(
            "verify_ir fn {}: function has zero basic blocks",
            ir.func_index
        ));
    }
    if ir.blocks[0].params != ir.params {
        return Err(format!(
            "verify_ir fn {}: bb0.params does not match ir.params",
            ir.func_index
        ));
    }
    let n_blocks = ir.blocks.len();
    let n_vals = ir.val_tys.len();

    // 1. Independently build successor lists and check every terminator's edge arity/types.
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); n_blocks];
    for (bi, bb) in ir.blocks.iter().enumerate() {
        match bb.term {
            Term::Jump { target, args } => {
                check_edge(ir, bi, target.0, args, "Jump")?;
                succs[bi].push(target.0 as usize);
            }
            Term::BranchIf {
                cond,
                then_bb,
                then_args,
                else_bb,
                else_args,
            } => {
                if val_ty(ir, cond, "BranchIf.cond")? != Ty::I32 {
                    return Err(format!(
                        "verify_ir fn {} bb{bi}: BranchIf cond must be I32",
                        ir.func_index
                    ));
                }
                check_edge(ir, bi, then_bb.0, then_args, "BranchIf.then")?;
                check_edge(ir, bi, else_bb.0, else_args, "BranchIf.else")?;
                succs[bi].push(then_bb.0 as usize);
                if else_bb != then_bb {
                    succs[bi].push(else_bb.0 as usize);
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
                let at = val_ty(ir, a, "CmpBranch.a")?;
                match kind {
                    CmpBranchKind::I32(_) => {
                        let bt = val_ty(ir, b, "CmpBranch.b")?;
                        if at != Ty::I32 || bt != Ty::I32 {
                            return Err(format!(
                                "verify_ir fn {} bb{bi}: CmpBranch::I32 type mismatch",
                                ir.func_index
                            ));
                        }
                    }
                    CmpBranchKind::I32Imm(_, _) => {
                        if at != Ty::I32 {
                            return Err(format!(
                                "verify_ir fn {} bb{bi}: CmpBranch::I32Imm type mismatch",
                                ir.func_index
                            ));
                        }
                    }
                    CmpBranchKind::I64(_) => {
                        let bt = val_ty(ir, b, "CmpBranch.b")?;
                        if at != Ty::I64 || bt != Ty::I64 {
                            return Err(format!(
                                "verify_ir fn {} bb{bi}: CmpBranch::I64 type mismatch",
                                ir.func_index
                            ));
                        }
                    }
                    CmpBranchKind::I64Imm(_, _) => {
                        if at != Ty::I64 {
                            return Err(format!(
                                "verify_ir fn {} bb{bi}: CmpBranch::I64Imm type mismatch",
                                ir.func_index
                            ));
                        }
                    }
                    CmpBranchKind::F32(_) => {
                        let bt = val_ty(ir, b, "CmpBranch.b")?;
                        if at != Ty::F32 || bt != Ty::F32 {
                            return Err(format!(
                                "verify_ir fn {} bb{bi}: CmpBranch::F32 type mismatch",
                                ir.func_index
                            ));
                        }
                    }
                    CmpBranchKind::F64(_) => {
                        let bt = val_ty(ir, b, "CmpBranch.b")?;
                        if at != Ty::F64 || bt != Ty::F64 {
                            return Err(format!(
                                "verify_ir fn {} bb{bi}: CmpBranch::F64 type mismatch",
                                ir.func_index
                            ));
                        }
                    }
                }
                check_edge(ir, bi, then_bb.0, then_args, "CmpBranch.then")?;
                check_edge(ir, bi, else_bb.0, else_args, "CmpBranch.else")?;
                succs[bi].push(then_bb.0 as usize);
                if else_bb != then_bb {
                    succs[bi].push(else_bb.0 as usize);
                }
            }
            Term::BrTable { idx, table_idx } => {
                if val_ty(ir, idx, "BrTable.idx")? != Ty::I32 {
                    return Err(format!(
                        "verify_ir fn {} bb{bi}: BrTable idx must be I32",
                        ir.func_index
                    ));
                }
                let bt = ir.br_tables.get(table_idx as usize).ok_or_else(|| {
                    format!(
                        "verify_ir fn {} bb{bi}: br_table index {table_idx} out of range",
                        ir.func_index
                    )
                })?;
                let mut uniq_set: HashSet<(u32, u32, u32)> =
                    HashSet::with_capacity(bt.unique_edges.len());
                for &(tbb, targs) in &bt.unique_edges {
                    check_edge(ir, bi, tbb.0, targs, "BrTable.unique")?;
                    if !uniq_set.insert((tbb.0, targs.start, targs.len)) {
                        return Err(format!(
                            "verify_ir fn {} bb{bi}: duplicate entry in BrTable::unique_edges",
                            ir.func_index
                        ));
                    }
                    if !succs[bi].contains(&(tbb.0 as usize)) {
                        succs[bi].push(tbb.0 as usize);
                    }
                }
                for &(tbb, targs) in bt.targets.iter().chain(std::iter::once(&bt.default)) {
                    if !uniq_set.contains(&(tbb.0, targs.start, targs.len)) {
                        return Err(format!(
                            "verify_ir fn {} bb{bi}: BrTable edge (bb{}, {}+{}) missing from unique_edges",
                            ir.func_index, tbb.0, targs.start, targs.len
                        ));
                    }
                }
            }
            Term::Return { vals } => {
                check_val_range(ir, vals, "Return")?;
                let rvals = ir.pool_slice(vals);
                if rvals.len() != ir.result_tys.len() {
                    return Err(format!(
                        "verify_ir fn {} bb{bi}: Return arity mismatch ({} vs {})",
                        ir.func_index,
                        rvals.len(),
                        ir.result_tys.len()
                    ));
                }
                for (idx, (&rv, &expected)) in rvals.iter().zip(&ir.result_tys).enumerate() {
                    let actual = val_ty(ir, rv, "Return")?;
                    if actual != expected {
                        return Err(format!(
                            "verify_ir fn {} bb{bi}: Return val {idx} type mismatch ({actual:?} vs {expected:?})",
                            ir.func_index
                        ));
                    }
                }
            }
            Term::ReturnCall { func, args } => {
                check_val_range(ir, args, "ReturnCall.args")?;
                let fty = module.func_type(func as usize).ok_or_else(|| {
                    format!(
                        "verify_ir fn {} bb{bi}: ReturnCall func {func} out of range",
                        ir.func_index
                    )
                })?;
                let avals = ir.pool_slice(args);
                if avals.len() != fty.params.len() {
                    return Err(format!(
                        "verify_ir fn {} bb{bi}: ReturnCall arg arity mismatch ({} vs {})",
                        ir.func_index,
                        avals.len(),
                        fty.params.len()
                    ));
                }
                for (idx, (&av, &pt)) in avals.iter().zip(&fty.params).enumerate() {
                    let actual = val_ty(ir, av, "ReturnCall.arg")?;
                    let expected = Ty::from_val(pt);
                    if actual != expected {
                        return Err(format!(
                            "verify_ir fn {} bb{bi}: ReturnCall arg {idx} type mismatch ({actual:?} vs {expected:?})",
                            ir.func_index
                        ));
                    }
                }
                if fty.results.len() != ir.result_tys.len()
                    || fty
                        .results
                        .iter()
                        .zip(&ir.result_tys)
                        .any(|(&rt, &et)| Ty::from_val(rt) != et)
                {
                    return Err(format!(
                        "verify_ir fn {} bb{bi}: ReturnCall result types do not match caller",
                        ir.func_index
                    ));
                }
            }
            Term::ReturnCallIndirect { ci_id, idx, args } => {
                check_val_range(ir, args, "ReturnCallIndirect.args")?;
                let ci = module.ci_sigs.get(ci_id as usize).ok_or_else(|| {
                    format!(
                        "verify_ir fn {} bb{bi}: ReturnCallIndirect ci_id {ci_id} out of range",
                        ir.func_index
                    )
                })?;
                let expected_idx_ty = if ci.is_call_ref || ci.table_is64 {
                    Ty::I64
                } else {
                    Ty::I32
                };
                if val_ty(ir, idx, "ReturnCallIndirect.idx")? != expected_idx_ty {
                    return Err(format!(
                        "verify_ir fn {} bb{bi}: ReturnCallIndirect idx must be {expected_idx_ty:?}",
                        ir.func_index
                    ));
                }
                let fty = module
                    .module_types
                    .get(ci.type_idx as usize)
                    .ok_or_else(|| {
                        format!(
                            "verify_ir fn {} bb{bi}: ReturnCallIndirect type_idx out of range",
                            ir.func_index
                        )
                    })?;
                let avals = ir.pool_slice(args);
                if avals.len() != fty.params.len() {
                    return Err(format!(
                        "verify_ir fn {} bb{bi}: ReturnCallIndirect arg arity mismatch ({} vs {})",
                        ir.func_index,
                        avals.len(),
                        fty.params.len()
                    ));
                }
                for (i, (&av, &pt)) in avals.iter().zip(&fty.params).enumerate() {
                    let actual = val_ty(ir, av, "ReturnCallIndirect.arg")?;
                    let expected = Ty::from_val(pt);
                    if actual != expected {
                        return Err(format!(
                            "verify_ir fn {} bb{bi}: ReturnCallIndirect arg {i} type mismatch ({actual:?} vs {expected:?})",
                            ir.func_index
                        ));
                    }
                }
                if fty.results.len() != ir.result_tys.len()
                    || fty
                        .results
                        .iter()
                        .zip(&ir.result_tys)
                        .any(|(&rt, &et)| Ty::from_val(rt) != et)
                {
                    return Err(format!(
                        "verify_ir fn {} bb{bi}: ReturnCallIndirect result types do not match caller",
                        ir.func_index
                    ));
                }
            }
            Term::CallCatch {
                func,
                args,
                ok_bb,
                catch_bb,
                catch_args,
            } => {
                check_val_range(ir, args, "CallCatch.args")?;
                let fty = module.func_type(func as usize).ok_or_else(|| {
                    format!(
                        "verify_ir fn {} bb{bi}: CallCatch func {func} out of range",
                        ir.func_index
                    )
                })?;
                let avals = ir.pool_slice(args);
                if avals.len() != fty.params.len() {
                    return Err(format!(
                        "verify_ir fn {} bb{bi}: CallCatch arg arity mismatch ({} vs {})",
                        ir.func_index,
                        avals.len(),
                        fty.params.len()
                    ));
                }
                for (i, (&av, &pt)) in avals.iter().zip(&fty.params).enumerate() {
                    let actual = val_ty(ir, av, "CallCatch.arg")?;
                    let expected = Ty::from_val(pt);
                    if actual != expected {
                        return Err(format!(
                            "verify_ir fn {} bb{bi}: CallCatch arg {i} type mismatch ({actual:?} vs {expected:?})",
                            ir.func_index
                        ));
                    }
                }
                let ok_target = ir.blocks.get(ok_bb.0 as usize).ok_or_else(|| {
                    format!(
                        "verify_ir fn {} bb{bi}: CallCatch ok_bb bb{} out of range",
                        ir.func_index, ok_bb.0
                    )
                })?;
                if ok_target.params.len() != fty.results.len() {
                    return Err(format!(
                        "verify_ir fn {} bb{bi}: CallCatch ok_bb param arity mismatch ({} vs {})",
                        ir.func_index,
                        ok_target.params.len(),
                        fty.results.len()
                    ));
                }
                for (&pv, &rt) in ok_target.params.iter().zip(&fty.results) {
                    if val_ty(ir, pv, "CallCatch.ok_param")? != Ty::from_val(rt) {
                        return Err(format!(
                            "verify_ir fn {} bb{bi}: CallCatch ok_bb param type mismatch",
                            ir.func_index
                        ));
                    }
                }
                check_edge(ir, bi, catch_bb.0, catch_args, "CallCatch.catch")?;
                succs[bi].push(ok_bb.0 as usize);
                if catch_bb != ok_bb {
                    succs[bi].push(catch_bb.0 as usize);
                }
            }
            Term::CallIndirectCatch {
                ci_id,
                idx,
                args,
                ok_bb,
                catch_bb,
                catch_args,
            } => {
                check_val_range(ir, args, "CallIndirectCatch.args")?;
                let ci = module.ci_sigs.get(ci_id as usize).ok_or_else(|| {
                    format!(
                        "verify_ir fn {} bb{bi}: CallIndirectCatch ci_id {ci_id} out of range",
                        ir.func_index
                    )
                })?;
                let expected_idx_ty = if ci.is_call_ref || ci.table_is64 {
                    Ty::I64
                } else {
                    Ty::I32
                };
                if val_ty(ir, idx, "CallIndirectCatch.idx")? != expected_idx_ty {
                    return Err(format!(
                        "verify_ir fn {} bb{bi}: CallIndirectCatch idx must be {expected_idx_ty:?}",
                        ir.func_index
                    ));
                }
                let fty = module
                    .module_types
                    .get(ci.type_idx as usize)
                    .ok_or_else(|| {
                        format!(
                            "verify_ir fn {} bb{bi}: CallIndirectCatch type_idx out of range",
                            ir.func_index
                        )
                    })?;
                let avals = ir.pool_slice(args);
                if avals.len() != fty.params.len() {
                    return Err(format!(
                        "verify_ir fn {} bb{bi}: CallIndirectCatch arg arity mismatch ({} vs {})",
                        ir.func_index,
                        avals.len(),
                        fty.params.len()
                    ));
                }
                for (i, (&av, &pt)) in avals.iter().zip(&fty.params).enumerate() {
                    let actual = val_ty(ir, av, "CallIndirectCatch.arg")?;
                    let expected = Ty::from_val(pt);
                    if actual != expected {
                        return Err(format!(
                            "verify_ir fn {} bb{bi}: CallIndirectCatch arg {i} type mismatch ({actual:?} vs {expected:?})",
                            ir.func_index
                        ));
                    }
                }
                let ok_target = ir.blocks.get(ok_bb.0 as usize).ok_or_else(|| {
                    format!(
                        "verify_ir fn {} bb{bi}: CallIndirectCatch ok_bb bb{} out of range",
                        ir.func_index, ok_bb.0
                    )
                })?;
                if ok_target.params.len() != fty.results.len() {
                    return Err(format!(
                        "verify_ir fn {} bb{bi}: CallIndirectCatch ok_bb param arity mismatch ({} vs {})",
                        ir.func_index,
                        ok_target.params.len(),
                        fty.results.len()
                    ));
                }
                for (&pv, &rt) in ok_target.params.iter().zip(&fty.results) {
                    if val_ty(ir, pv, "CallIndirectCatch.ok_param")? != Ty::from_val(rt) {
                        return Err(format!(
                            "verify_ir fn {} bb{bi}: CallIndirectCatch ok_bb param type mismatch",
                            ir.func_index
                        ));
                    }
                }
                check_edge(ir, bi, catch_bb.0, catch_args, "CallIndirectCatch.catch")?;
                succs[bi].push(ok_bb.0 as usize);
                if catch_bb != ok_bb {
                    succs[bi].push(catch_bb.0 as usize);
                }
            }
            Term::ThrowActive | Term::Unreachable => {}
        }
    }

    // 2. Compute reachable blocks in RPO and independently build predecessor lists.
    let mut visited = vec![false; n_blocks];
    let mut postorder = Vec::with_capacity(n_blocks);
    let mut dfs: Vec<(usize, usize)> = vec![(0, 0)];
    visited[0] = true;
    while let Some((b, si)) = dfs.last_mut() {
        let cur = *b;
        if *si < succs[cur].len() {
            let nxt = succs[cur][*si];
            *si += 1;
            if !visited[nxt] {
                visited[nxt] = true;
                dfs.push((nxt, 0));
            }
        } else {
            postorder.push(cur);
            dfs.pop();
        }
    }
    postorder.reverse();
    let rpo = postorder;
    let n_rpo = rpo.len();
    let mut rpo_idx = vec![usize::MAX; n_blocks];
    for (oi, &b) in rpo.iter().enumerate() {
        rpo_idx[b] = oi;
    }
    let mut rpo_preds: Vec<Vec<usize>> = vec![Vec::new(); n_rpo];
    for (oi, &b) in rpo.iter().enumerate() {
        for &s in &succs[b] {
            let soi = rpo_idx[s];
            debug_assert!(soi != usize::MAX);
            rpo_preds[soi].push(oi);
        }
    }

    // 3. Cooper-Harvey-Kennedy exact immediate dominators over reachable RPO indices.
    let mut idom = vec![usize::MAX; n_rpo];
    idom[0] = 0;
    let intersect = |idom: &[usize], mut b1: usize, mut b2: usize| -> usize {
        while b1 != b2 {
            while b1 > b2 {
                b1 = idom[b1];
            }
            while b2 > b1 {
                b2 = idom[b2];
            }
        }
        b1
    };
    let mut changed = true;
    while changed {
        changed = false;
        for b in 1..n_rpo {
            let mut new_idom = usize::MAX;
            for &p in &rpo_preds[b] {
                if idom[p] != usize::MAX {
                    new_idom = if new_idom == usize::MAX {
                        p
                    } else {
                        intersect(&idom, p, new_idom)
                    };
                }
            }
            if new_idom != usize::MAX && idom[b] != new_idom {
                idom[b] = new_idom;
                changed = true;
            }
        }
    }
    // Build Euler tour (tin/tout) on the immediate-dominator tree for O(1) dominance queries.
    let mut dom_children: Vec<Vec<usize>> = vec![Vec::new(); n_rpo];
    for (b, &p) in idom.iter().enumerate().skip(1) {
        if p < n_rpo {
            dom_children[p].push(b);
        }
    }
    let mut tin = vec![0u32; n_rpo];
    let mut tout = vec![0u32; n_rpo];
    let mut timer = 0u32;
    let mut dom_dfs: Vec<(usize, usize)> = vec![(0, 0)];
    tin[0] = 0;
    timer += 1;
    while let Some((u, ci)) = dom_dfs.last_mut() {
        let cur = *u;
        if *ci < dom_children[cur].len() {
            let child = dom_children[cur][*ci];
            *ci += 1;
            tin[child] = timer;
            timer += 1;
            dom_dfs.push((child, 0));
        } else {
            tout[cur] = timer;
            dom_dfs.pop();
        }
    }
    let dominates = |a: usize, b: usize| -> bool { tin[a] <= tin[b] && tout[b] <= tout[a] };

    // 4. Verify single static definition across reachable blocks and record `(rpo_block, slot)`
    // (`slot == 0` for block params, `inst_idx + 1` for instruction defs).
    let mut def_loc: Vec<Option<(usize, usize)>> = vec![None; n_vals];
    for (oi, &bi) in rpo.iter().enumerate() {
        let bb = &ir.blocks[bi];
        for &p in &bb.params {
            let _ = val_ty(ir, p, "block param")?;
            if def_loc[p.0 as usize].replace((oi, 0)).is_some() {
                return Err(format!(
                    "verify_ir fn {}: value v{} defined more than once",
                    ir.func_index, p.0
                ));
            }
        }
        for (ii, inst) in bb.insts.iter().enumerate() {
            let slot = ii + 1;
            if let Some(res) = inst.res {
                let _ = val_ty(ir, res, "inst.res")?;
                if def_loc[res.0 as usize].replace((oi, slot)).is_some() {
                    return Err(format!(
                        "verify_ir fn {}: value v{} defined more than once",
                        ir.func_index, res.0
                    ));
                }
            }
            match inst.op {
                Op::Call { rets, .. } | Op::CallIndirect { rets, .. } => {
                    check_val_range(ir, rets, "call.rets")?;
                    for &rv in ir.pool_slice(rets) {
                        let _ = val_ty(ir, rv, "call.ret")?;
                        if def_loc[rv.0 as usize].replace((oi, slot)).is_some() {
                            return Err(format!(
                                "verify_ir fn {}: value v{} defined more than once",
                                ir.func_index, rv.0
                            ));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let check_dom_use = |v: Val, use_oi: usize, use_slot: usize, ctx: &str| -> Result<(), String> {
        let Some((def_oi, def_slot)) = def_loc.get(v.0 as usize).copied().flatten() else {
            return Err(format!(
                "verify_ir fn {} bb{}: {ctx} uses undefined value v{}",
                ir.func_index, rpo[use_oi], v.0
            ));
        };
        if def_oi == use_oi {
            if def_slot >= use_slot {
                return Err(format!(
                    "verify_ir fn {} bb{}: {ctx} uses v{} before its definition (def slot {def_slot} >= use slot {use_slot})",
                    ir.func_index, rpo[use_oi], v.0
                ));
            }
        } else if !dominates(def_oi, use_oi) {
            return Err(format!(
                "verify_ir fn {} bb{}: {ctx} uses v{} defined in non-dominating bb{}",
                ir.func_index, rpo[use_oi], v.0, rpo[def_oi]
            ));
        }
        Ok(())
    };

    // 5. Verify dominance and typing of every instruction and terminator in reachable blocks.
    for (oi, &bi) in rpo.iter().enumerate() {
        let bb = &ir.blocks[bi];
        for (ii, inst) in bb.insts.iter().enumerate() {
            let slot = ii + 1;
            let mut dom_err: Option<String> = None;
            inst.op.for_each_use(&ir.val_pool, |v| {
                if dom_err.is_none()
                    && let Err(e) = check_dom_use(v, oi, slot, "inst")
                {
                    dom_err = Some(e);
                }
            });
            if let Some(e) = dom_err {
                return Err(e);
            }
            verify_inst_types(ir, module, bi, inst.res, inst.op)?;
        }
        let term_slot = bb.insts.len() + 1;
        let mut dom_err: Option<String> = None;
        bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
            if dom_err.is_none()
                && let Err(e) = check_dom_use(v, oi, term_slot, "term")
            {
                dom_err = Some(e);
            }
        });
        if let Some(e) = dom_err {
            return Err(e);
        }
    }

    Ok(())
}

fn expect_res(
    ir: &IrFunc,
    bi: usize,
    res: Option<Val>,
    expected: Ty,
    name: &str,
) -> Result<(), String> {
    let r = res.ok_or_else(|| {
        format!(
            "verify_ir fn {} bb{bi}: {name} missing result",
            ir.func_index
        )
    })?;
    let actual = val_ty(ir, r, name)?;
    if actual != expected {
        return Err(format!(
            "verify_ir fn {} bb{bi}: {name} result type {actual:?} != expected {expected:?}",
            ir.func_index
        ));
    }
    Ok(())
}

fn expect_no_res(ir: &IrFunc, bi: usize, res: Option<Val>, name: &str) -> Result<(), String> {
    if res.is_some() {
        return Err(format!(
            "verify_ir fn {} bb{bi}: {name} must not have inst.res",
            ir.func_index
        ));
    }
    Ok(())
}

fn expect_ty(ir: &IrFunc, bi: usize, v: Val, expected: Ty, name: &str) -> Result<(), String> {
    let actual = val_ty(ir, v, name)?;
    if actual != expected {
        return Err(format!(
            "verify_ir fn {} bb{bi}: {name} operand type {actual:?} != expected {expected:?}",
            ir.func_index
        ));
    }
    Ok(())
}

fn verify_inst_types(
    ir: &IrFunc,
    module: &X64Module,
    bi: usize,
    res: Option<Val>,
    op: Op,
) -> Result<(), String> {
    let addr_ty = if ir.memory64 { Ty::I64 } else { Ty::I32 };
    match op {
        Op::ConstI32(_) => expect_res(ir, bi, res, Ty::I32, "ConstI32")?,
        Op::MemSize => expect_res(ir, bi, res, addr_ty, "MemSize")?,
        Op::MemSizeIdx(mem) => {
            if mem == 0 || (mem as usize) >= module.num_memories() {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: bad MemSizeIdx {mem}",
                    ir.func_index
                ));
            }
            let mty = if module.mem_is_64(mem) {
                Ty::I64
            } else {
                Ty::I32
            };
            expect_res(ir, bi, res, mty, "MemSizeIdx")?;
        }
        Op::MemByteLen(mem) => {
            if mem == 0 || (mem as usize) >= module.num_memories() {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: bad MemByteLen {mem}",
                    ir.func_index
                ));
            }
            expect_res(ir, bi, res, Ty::I64, "MemByteLen")?;
        }
        Op::ConstI64(_) => expect_res(ir, bi, res, Ty::I64, "ConstI64")?,
        Op::ConstF32(_) => expect_res(ir, bi, res, Ty::F32, "ConstF32")?,
        Op::ConstF64(_) => expect_res(ir, bi, res, Ty::F64, "ConstF64")?,
        Op::ConstV128(idx) => {
            if (idx as usize) >= ir.v128_consts.len() {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: ConstV128 idx {idx} out of range",
                    ir.func_index
                ));
            }
            expect_res(ir, bi, res, Ty::V128, "ConstV128")?;
        }
        Op::Copy(a) => {
            let at = val_ty(ir, a, "Copy")?;
            expect_res(ir, bi, res, at, "Copy")?;
        }
        Op::I32Eqz(a)
        | Op::I32Clz(a)
        | Op::I32Ctz(a)
        | Op::I32Popcnt(a)
        | Op::I32Extend8S(a)
        | Op::I32Extend16S(a) => {
            expect_ty(ir, bi, a, Ty::I32, "i32 unop")?;
            expect_res(ir, bi, res, Ty::I32, "i32 unop")?;
        }
        Op::I64Eqz(a) | Op::I32WrapI64(a) => {
            expect_ty(ir, bi, a, Ty::I64, "i64->i32")?;
            expect_res(ir, bi, res, Ty::I32, "i64->i32")?;
        }
        Op::I64Clz(a)
        | Op::I64Ctz(a)
        | Op::I64Popcnt(a)
        | Op::I64Extend8S(a)
        | Op::I64Extend16S(a)
        | Op::I64Extend32S(a) => {
            expect_ty(ir, bi, a, Ty::I64, "i64 unop")?;
            expect_res(ir, bi, res, Ty::I64, "i64 unop")?;
        }
        Op::I64ExtendI32S(a) | Op::I64ExtendI32U(a) => {
            expect_ty(ir, bi, a, Ty::I32, "i32->i64")?;
            expect_res(ir, bi, res, Ty::I64, "i32->i64")?;
        }
        Op::I32Bin(_, a, b) | Op::I32Cmp(_, a, b) => {
            expect_ty(ir, bi, a, Ty::I32, "i32 bin")?;
            expect_ty(ir, bi, b, Ty::I32, "i32 bin")?;
            expect_res(ir, bi, res, Ty::I32, "i32 bin")?;
        }
        Op::I32BinImm(_, a, _) | Op::I32CmpImm(_, a, _) => {
            expect_ty(ir, bi, a, Ty::I32, "i32 bin imm")?;
            expect_res(ir, bi, res, Ty::I32, "i32 bin imm")?;
        }
        Op::I64Bin(_, a, b) => {
            expect_ty(ir, bi, a, Ty::I64, "i64 bin")?;
            expect_ty(ir, bi, b, Ty::I64, "i64 bin")?;
            expect_res(ir, bi, res, Ty::I64, "i64 bin")?;
        }
        Op::I64BinImm(_, a, _) => {
            expect_ty(ir, bi, a, Ty::I64, "i64 bin imm")?;
            expect_res(ir, bi, res, Ty::I64, "i64 bin imm")?;
        }
        Op::AddScaled {
            is64,
            base,
            idx,
            shift,
            disp: _,
        } => {
            if shift > 3 {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: invalid AddScaled shift {shift}",
                    ir.func_index
                ));
            }
            if is64 {
                expect_ty(ir, bi, base, Ty::I64, "AddScaled.base")?;
                expect_ty(ir, bi, idx, Ty::I64, "AddScaled.idx")?;
                expect_res(ir, bi, res, Ty::I64, "AddScaled")?;
            } else {
                let bt = val_ty(ir, base, "AddScaled.base")?;
                let it = val_ty(ir, idx, "AddScaled.idx")?;
                if !matches!(bt, Ty::I32 | Ty::I64) || !matches!(it, Ty::I32 | Ty::I64) {
                    return Err(format!(
                        "verify_ir fn {} bb{bi}: 32-bit AddScaled operands must be GP ({bt:?}, {it:?})",
                        ir.func_index
                    ));
                }
                expect_res(ir, bi, res, Ty::I32, "AddScaled")?;
            }
        }
        Op::I64Cmp(_, a, b) => {
            expect_ty(ir, bi, a, Ty::I64, "i64 cmp")?;
            expect_ty(ir, bi, b, Ty::I64, "i64 cmp")?;
            expect_res(ir, bi, res, Ty::I32, "i64 cmp")?;
        }
        Op::I64CmpImm(_, a, _) => {
            expect_ty(ir, bi, a, Ty::I64, "i64 cmp imm")?;
            expect_res(ir, bi, res, Ty::I32, "i64 cmp imm")?;
        }
        Op::F32Cmp(_, a, b) => {
            expect_ty(ir, bi, a, Ty::F32, "f32 cmp")?;
            expect_ty(ir, bi, b, Ty::F32, "f32 cmp")?;
            expect_res(ir, bi, res, Ty::I32, "f32 cmp")?;
        }
        Op::F64Cmp(_, a, b) => {
            expect_ty(ir, bi, a, Ty::F64, "f64 cmp")?;
            expect_ty(ir, bi, b, Ty::F64, "f64 cmp")?;
            expect_res(ir, bi, res, Ty::I32, "f64 cmp")?;
        }
        Op::F32Un(_, a) => {
            expect_ty(ir, bi, a, Ty::F32, "f32 un")?;
            expect_res(ir, bi, res, Ty::F32, "f32 un")?;
        }
        Op::F64Un(_, a) => {
            expect_ty(ir, bi, a, Ty::F64, "f64 un")?;
            expect_res(ir, bi, res, Ty::F64, "f64 un")?;
        }
        Op::F32Bin(_, a, b) => {
            expect_ty(ir, bi, a, Ty::F32, "f32 bin")?;
            expect_ty(ir, bi, b, Ty::F32, "f32 bin")?;
            expect_res(ir, bi, res, Ty::F32, "f32 bin")?;
        }
        Op::F64Bin(_, a, b) => {
            expect_ty(ir, bi, a, Ty::F64, "f64 bin")?;
            expect_ty(ir, bi, b, Ty::F64, "f64 bin")?;
            expect_res(ir, bi, res, Ty::F64, "f64 bin")?;
        }
        Op::F32DemoteF64(a) => {
            expect_ty(ir, bi, a, Ty::F64, "F32DemoteF64")?;
            expect_res(ir, bi, res, Ty::F32, "F32DemoteF64")?;
        }
        Op::F64PromoteF32(a) => {
            expect_ty(ir, bi, a, Ty::F32, "F64PromoteF32")?;
            expect_res(ir, bi, res, Ty::F64, "F64PromoteF32")?;
        }
        Op::F32ConvertI32S(a) | Op::F32ConvertI32U(a) | Op::F32ReinterpretI32(a) => {
            expect_ty(ir, bi, a, Ty::I32, "i32->f32")?;
            expect_res(ir, bi, res, Ty::F32, "i32->f32")?;
        }
        Op::F32ConvertI64S(a) | Op::F32ConvertI64U(a) => {
            expect_ty(ir, bi, a, Ty::I64, "i64->f32")?;
            expect_res(ir, bi, res, Ty::F32, "i64->f32")?;
        }
        Op::F64ConvertI32S(a) | Op::F64ConvertI32U(a) => {
            expect_ty(ir, bi, a, Ty::I32, "i32->f64")?;
            expect_res(ir, bi, res, Ty::F64, "i32->f64")?;
        }
        Op::F64ConvertI64S(a) | Op::F64ConvertI64U(a) | Op::F64ReinterpretI64(a) => {
            expect_ty(ir, bi, a, Ty::I64, "i64->f64")?;
            expect_res(ir, bi, res, Ty::F64, "i64->f64")?;
        }
        Op::I32ReinterpretF32(a) => {
            expect_ty(ir, bi, a, Ty::F32, "I32ReinterpretF32")?;
            expect_res(ir, bi, res, Ty::I32, "I32ReinterpretF32")?;
        }
        Op::I64ReinterpretF64(a) => {
            expect_ty(ir, bi, a, Ty::F64, "I64ReinterpretF64")?;
            expect_res(ir, bi, res, Ty::I64, "I64ReinterpretF64")?;
        }
        Op::Trunc(top, a) => {
            let src_ty = match top {
                super::ir::TruncOp::I32F32S
                | super::ir::TruncOp::I32F32U
                | super::ir::TruncOp::I64F32S
                | super::ir::TruncOp::I64F32U
                | super::ir::TruncOp::I32F32SatS
                | super::ir::TruncOp::I32F32SatU
                | super::ir::TruncOp::I64F32SatS
                | super::ir::TruncOp::I64F32SatU => Ty::F32,
                _ => Ty::F64,
            };
            expect_ty(ir, bi, a, src_ty, "Trunc")?;
            expect_res(ir, bi, res, top.result_ty(), "Trunc")?;
        }
        Op::Select { cond, a, b } => {
            expect_ty(ir, bi, cond, Ty::I32, "Select.cond")?;
            let at = val_ty(ir, a, "Select.a")?;
            expect_ty(ir, bi, b, at, "Select.b")?;
            expect_res(ir, bi, res, at, "Select")?;
        }
        Op::CmpSelect { kind, a, b, tv, fv } => {
            match kind {
                CmpBranchKind::I32(_) => {
                    expect_ty(ir, bi, a, Ty::I32, "CmpSelect.a")?;
                    expect_ty(ir, bi, b, Ty::I32, "CmpSelect.b")?;
                }
                CmpBranchKind::I32Imm(_, _) => expect_ty(ir, bi, a, Ty::I32, "CmpSelect.a")?,
                CmpBranchKind::I64(_) => {
                    expect_ty(ir, bi, a, Ty::I64, "CmpSelect.a")?;
                    expect_ty(ir, bi, b, Ty::I64, "CmpSelect.b")?;
                }
                CmpBranchKind::I64Imm(_, _) => expect_ty(ir, bi, a, Ty::I64, "CmpSelect.a")?,
                CmpBranchKind::F32(_) => {
                    expect_ty(ir, bi, a, Ty::F32, "CmpSelect.a")?;
                    expect_ty(ir, bi, b, Ty::F32, "CmpSelect.b")?;
                }
                CmpBranchKind::F64(_) => {
                    expect_ty(ir, bi, a, Ty::F64, "CmpSelect.a")?;
                    expect_ty(ir, bi, b, Ty::F64, "CmpSelect.b")?;
                }
            }
            let at = val_ty(ir, tv, "CmpSelect.tv")?;
            expect_ty(ir, bi, fv, at, "CmpSelect.fv")?;
            expect_res(ir, bi, res, at, "CmpSelect")?;
        }
        Op::GlobalGet(g) => {
            let (vt, _) = *module.globals.get(g as usize).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: GlobalGet {g} out of range",
                    ir.func_index
                )
            })?;
            expect_res(ir, bi, res, Ty::from_val(vt), "GlobalGet")?;
        }
        Op::GlobalSet(g, v) => {
            let (vt, mutable) = *module.globals.get(g as usize).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: GlobalSet {g} out of range",
                    ir.func_index
                )
            })?;
            if !mutable {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: GlobalSet on immutable global {g}",
                    ir.func_index
                ));
            }
            expect_ty(ir, bi, v, Ty::from_val(vt), "GlobalSet")?;
            expect_no_res(ir, bi, res, "GlobalSet")?;
        }
        Op::TableGet { table, idx } => {
            if !module.mut_extern_tables.contains_key(&table)
                && !module.dyn_tables.contains_key(&table)
            {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: TableGet unknown table {table}",
                    ir.func_index
                ));
            }
            let ity = if module.table_is_64(table) {
                Ty::I64
            } else {
                Ty::I32
            };
            expect_ty(ir, bi, idx, ity, "TableGet.idx")?;
            expect_res(ir, bi, res, Ty::I64, "TableGet")?;
        }
        Op::TableSet { table, idx, val } => {
            if !module.mut_extern_tables.contains_key(&table)
                && !module.dyn_tables.contains_key(&table)
            {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: TableSet unknown table {table}",
                    ir.func_index
                ));
            }
            let ity = if module.table_is_64(table) {
                Ty::I64
            } else {
                Ty::I32
            };
            expect_ty(ir, bi, idx, ity, "TableSet.idx")?;
            expect_ty(ir, bi, val, Ty::I64, "TableSet.val")?;
            expect_no_res(ir, bi, res, "TableSet")?;
        }
        Op::BoundsCheck { addr, .. } => {
            expect_ty(ir, bi, addr, addr_ty, "BoundsCheck.addr")?;
            expect_no_res(ir, bi, res, "BoundsCheck")?;
        }
        Op::Load { kind, addr, .. } => {
            expect_ty(ir, bi, addr, addr_ty, "Load.addr")?;
            expect_res(ir, bi, res, kind.ty(), "Load")?;
        }
        Op::LoadScaled {
            kind,
            addr,
            scale,
            offset,
        } => {
            if module.memory64 || !matches!(scale, 2 | 4 | 8) || offset > i32::MAX as u64 {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: invalid LoadScaled (memory64={}, scale={scale}, offset={offset})",
                    ir.func_index, module.memory64
                ));
            }
            expect_ty(ir, bi, addr, Ty::I32, "LoadScaled.addr")?;
            expect_res(ir, bi, res, kind.ty(), "LoadScaled")?;
        }
        Op::Store {
            kind, addr, val, ..
        } => {
            expect_ty(ir, bi, addr, addr_ty, "Store.addr")?;
            let vty = match kind {
                super::ir::StoreKind::I8 | super::ir::StoreKind::I16 => {
                    // May store either I32 or I64 wrapped in IR.
                    let actual = val_ty(ir, val, "Store.val")?;
                    if !matches!(actual, Ty::I32 | Ty::I64) {
                        return Err(format!(
                            "verify_ir fn {} bb{bi}: narrow Store val must be GP",
                            ir.func_index
                        ));
                    }
                    actual
                }
                super::ir::StoreKind::I32 => {
                    let actual = val_ty(ir, val, "Store.val")?;
                    if !matches!(actual, Ty::I32 | Ty::I64) {
                        return Err(format!(
                            "verify_ir fn {} bb{bi}: i32 Store val must be GP",
                            ir.func_index
                        ));
                    }
                    actual
                }
                super::ir::StoreKind::I64 => Ty::I64,
                super::ir::StoreKind::F32 => Ty::F32,
                super::ir::StoreKind::F64 => Ty::F64,
                super::ir::StoreKind::V128 => Ty::V128,
            };
            expect_ty(ir, bi, val, vty, "Store.val")?;
            expect_no_res(ir, bi, res, "Store")?;
        }
        Op::StoreScaled {
            kind,
            addr,
            val,
            scale,
            offset,
        } => {
            if module.memory64 || !matches!(scale, 2 | 4 | 8) || offset > i32::MAX as u64 {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: invalid StoreScaled (memory64={}, scale={scale}, offset={offset})",
                    ir.func_index, module.memory64
                ));
            }
            expect_ty(ir, bi, addr, Ty::I32, "StoreScaled.addr")?;
            let vty = match kind {
                super::ir::StoreKind::I8
                | super::ir::StoreKind::I16
                | super::ir::StoreKind::I32 => {
                    let actual = val_ty(ir, val, "StoreScaled.val")?;
                    if !matches!(actual, Ty::I32 | Ty::I64) {
                        return Err(format!(
                            "verify_ir fn {} bb{bi}: narrow StoreScaled val must be GP",
                            ir.func_index
                        ));
                    }
                    actual
                }
                super::ir::StoreKind::I64 => Ty::I64,
                super::ir::StoreKind::F32 => Ty::F32,
                super::ir::StoreKind::F64 => Ty::F64,
                super::ir::StoreKind::V128 => Ty::V128,
            };
            expect_ty(ir, bi, val, vty, "StoreScaled.val")?;
            expect_no_res(ir, bi, res, "StoreScaled")?;
        }
        Op::V128LoadLane {
            width,
            addr,
            vec,
            lane,
            ..
        } => {
            if !matches!(width, 1 | 2 | 4 | 8) || lane >= 16 / width {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: bad V128LoadLane width={width} lane={lane}",
                    ir.func_index
                ));
            }
            expect_ty(ir, bi, addr, addr_ty, "V128LoadLane.addr")?;
            expect_ty(ir, bi, vec, Ty::V128, "V128LoadLane.vec")?;
            expect_res(ir, bi, res, Ty::V128, "V128LoadLane")?;
        }
        Op::V128StoreLane {
            width,
            addr,
            vec,
            lane,
            ..
        } => {
            if !matches!(width, 1 | 2 | 4 | 8) || lane >= 16 / width {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: bad V128StoreLane width={width} lane={lane}",
                    ir.func_index
                ));
            }
            expect_ty(ir, bi, addr, addr_ty, "V128StoreLane.addr")?;
            expect_ty(ir, bi, vec, Ty::V128, "V128StoreLane.vec")?;
            expect_no_res(ir, bi, res, "V128StoreLane")?;
        }
        Op::MemGrow(delta) => {
            expect_ty(ir, bi, delta, addr_ty, "MemGrow")?;
            expect_res(ir, bi, res, addr_ty, "MemGrow")?;
        }
        Op::MemCopy { dst, src, len } => {
            expect_ty(ir, bi, dst, addr_ty, "MemCopy.dst")?;
            expect_ty(ir, bi, src, addr_ty, "MemCopy.src")?;
            expect_ty(ir, bi, len, addr_ty, "MemCopy.len")?;
            expect_no_res(ir, bi, res, "MemCopy")?;
        }
        Op::MemFill { dst, val, len } => {
            expect_ty(ir, bi, dst, addr_ty, "MemFill.dst")?;
            expect_ty(ir, bi, val, Ty::I32, "MemFill.val")?;
            expect_ty(ir, bi, len, addr_ty, "MemFill.len")?;
            expect_no_res(ir, bi, res, "MemFill")?;
        }
        Op::LoadMem {
            mem, kind, addr, ..
        } => {
            if mem == 0 || (mem as usize) >= module.num_memories() {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: bad LoadMem {mem}",
                    ir.func_index
                ));
            }
            let mty = if module.mem_is_64(mem) {
                Ty::I64
            } else {
                Ty::I32
            };
            expect_ty(ir, bi, addr, mty, "LoadMem.addr")?;
            expect_res(ir, bi, res, kind.ty(), "LoadMem")?;
        }
        Op::StoreMem {
            mem,
            kind,
            addr,
            val,
            ..
        } => {
            if mem == 0 || (mem as usize) >= module.num_memories() {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: bad StoreMem {mem}",
                    ir.func_index
                ));
            }
            let mty = if module.mem_is_64(mem) {
                Ty::I64
            } else {
                Ty::I32
            };
            expect_ty(ir, bi, addr, mty, "StoreMem.addr")?;
            let vty = match kind {
                super::ir::StoreKind::I8
                | super::ir::StoreKind::I16
                | super::ir::StoreKind::I32 => {
                    let actual = val_ty(ir, val, "StoreMem.val")?;
                    if !matches!(actual, Ty::I32 | Ty::I64) {
                        return Err(format!(
                            "verify_ir fn {} bb{bi}: narrow StoreMem val must be GP",
                            ir.func_index
                        ));
                    }
                    actual
                }
                super::ir::StoreKind::I64 => Ty::I64,
                super::ir::StoreKind::F32 => Ty::F32,
                super::ir::StoreKind::F64 => Ty::F64,
                super::ir::StoreKind::V128 => Ty::V128,
            };
            expect_ty(ir, bi, val, vty, "StoreMem.val")?;
            expect_no_res(ir, bi, res, "StoreMem")?;
        }
        Op::V128LoadLaneMem {
            mem,
            width,
            addr,
            vec,
            lane,
            ..
        } => {
            if mem == 0
                || (mem as usize) >= module.num_memories()
                || !matches!(width, 1 | 2 | 4 | 8)
                || lane >= 16 / width
            {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: bad V128LoadLaneMem",
                    ir.func_index
                ));
            }
            let mty = if module.mem_is_64(mem) {
                Ty::I64
            } else {
                Ty::I32
            };
            expect_ty(ir, bi, addr, mty, "V128LoadLaneMem.addr")?;
            expect_ty(ir, bi, vec, Ty::V128, "V128LoadLaneMem.vec")?;
            expect_res(ir, bi, res, Ty::V128, "V128LoadLaneMem")?;
        }
        Op::V128StoreLaneMem {
            mem,
            width,
            addr,
            vec,
            lane,
            ..
        } => {
            if mem == 0
                || (mem as usize) >= module.num_memories()
                || !matches!(width, 1 | 2 | 4 | 8)
                || lane >= 16 / width
            {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: bad V128StoreLaneMem",
                    ir.func_index
                ));
            }
            let mty = if module.mem_is_64(mem) {
                Ty::I64
            } else {
                Ty::I32
            };
            expect_ty(ir, bi, addr, mty, "V128StoreLaneMem.addr")?;
            expect_ty(ir, bi, vec, Ty::V128, "V128StoreLaneMem.vec")?;
            expect_no_res(ir, bi, res, "V128StoreLaneMem")?;
        }
        Op::MemGrowIdx { mem, delta } => {
            if mem == 0 || (mem as usize) >= module.num_memories() {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: bad MemGrowIdx {mem}",
                    ir.func_index
                ));
            }
            let mty = if module.mem_is_64(mem) {
                Ty::I64
            } else {
                Ty::I32
            };
            expect_ty(ir, bi, delta, mty, "MemGrowIdx")?;
            expect_res(ir, bi, res, mty, "MemGrowIdx")?;
        }
        Op::MemCopyIdx {
            dst_mem,
            src_mem,
            dst,
            src,
            len,
        } => {
            if (dst_mem as usize) >= module.num_memories()
                || (src_mem as usize) >= module.num_memories()
            {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: bad MemCopyIdx",
                    ir.func_index
                ));
            }
            let dty = if module.mem_is_64(dst_mem) {
                Ty::I64
            } else {
                Ty::I32
            };
            let sty = if module.mem_is_64(src_mem) {
                Ty::I64
            } else {
                Ty::I32
            };
            let lty = if module.mem_is_64(dst_mem) && module.mem_is_64(src_mem) {
                Ty::I64
            } else {
                Ty::I32
            };
            expect_ty(ir, bi, dst, dty, "MemCopyIdx.dst")?;
            expect_ty(ir, bi, src, sty, "MemCopyIdx.src")?;
            expect_ty(ir, bi, len, lty, "MemCopyIdx.len")?;
            expect_no_res(ir, bi, res, "MemCopyIdx")?;
        }
        Op::MemFillIdx { mem, dst, val, len } => {
            if mem == 0 || (mem as usize) >= module.num_memories() {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: bad MemFillIdx {mem}",
                    ir.func_index
                ));
            }
            let mty = if module.mem_is_64(mem) {
                Ty::I64
            } else {
                Ty::I32
            };
            expect_ty(ir, bi, dst, mty, "MemFillIdx.dst")?;
            expect_ty(ir, bi, val, Ty::I32, "MemFillIdx.val")?;
            expect_ty(ir, bi, len, mty, "MemFillIdx.len")?;
            expect_no_res(ir, bi, res, "MemFillIdx")?;
        }
        Op::MemInit {
            data,
            mem,
            dst,
            src,
            len,
        } => {
            if (data as usize) >= module.data_seg_count || (mem as usize) >= module.num_memories() {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: bad MemInit ({data}, {mem})",
                    ir.func_index
                ));
            }
            let dty = if module.mem_is_64(mem) {
                Ty::I64
            } else {
                Ty::I32
            };
            expect_ty(ir, bi, dst, dty, "MemInit.dst")?;
            expect_ty(ir, bi, src, Ty::I32, "MemInit.src")?;
            expect_ty(ir, bi, len, Ty::I32, "MemInit.len")?;
            expect_no_res(ir, bi, res, "MemInit")?;
        }
        Op::DataDrop(data) => {
            if (data as usize) >= module.data_seg_count {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: bad DataDrop {data}",
                    ir.func_index
                ));
            }
            expect_no_res(ir, bi, res, "DataDrop")?;
        }
        Op::TableInit {
            elem,
            table,
            dst,
            src,
            len,
        } => {
            if (elem as usize) >= module.elem_segs.len() || !module.dyn_tables.contains_key(&table)
            {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: bad TableInit ({elem}, {table})",
                    ir.func_index
                ));
            }
            let dty = if module.table_is_64(table) {
                Ty::I64
            } else {
                Ty::I32
            };
            expect_ty(ir, bi, dst, dty, "TableInit.dst")?;
            expect_ty(ir, bi, src, Ty::I32, "TableInit.src")?;
            expect_ty(ir, bi, len, Ty::I32, "TableInit.len")?;
            expect_no_res(ir, bi, res, "TableInit")?;
        }
        Op::ElemDrop(elem) => {
            if (elem as usize) >= module.elem_segs.len() {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: bad ElemDrop {elem}",
                    ir.func_index
                ));
            }
            expect_no_res(ir, bi, res, "ElemDrop")?;
        }
        Op::TableCopy {
            dst_table,
            src_table,
            dst,
            src,
            len,
        } => {
            if !module.dyn_tables.contains_key(&dst_table)
                || !module.dyn_tables.contains_key(&src_table)
            {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: bad TableCopy ({dst_table}, {src_table})",
                    ir.func_index
                ));
            }
            let dty = if module.table_is_64(dst_table) {
                Ty::I64
            } else {
                Ty::I32
            };
            let sty = if module.table_is_64(src_table) {
                Ty::I64
            } else {
                Ty::I32
            };
            let lty = if module.table_is_64(dst_table) && module.table_is_64(src_table) {
                Ty::I64
            } else {
                Ty::I32
            };
            expect_ty(ir, bi, dst, dty, "TableCopy.dst")?;
            expect_ty(ir, bi, src, sty, "TableCopy.src")?;
            expect_ty(ir, bi, len, lty, "TableCopy.len")?;
            expect_no_res(ir, bi, res, "TableCopy")?;
        }
        Op::TableGrow { table, init, delta } => {
            if !module.dyn_tables.contains_key(&table) {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: bad TableGrow {table}",
                    ir.func_index
                ));
            }
            let ity = if module.table_is_64(table) {
                Ty::I64
            } else {
                Ty::I32
            };
            expect_ty(ir, bi, init, Ty::I64, "TableGrow.init")?;
            expect_ty(ir, bi, delta, ity, "TableGrow.delta")?;
            expect_res(ir, bi, res, ity, "TableGrow")?;
        }
        Op::TableSize(table) => {
            if (table as usize) >= module.table_lens.len() {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: bad TableSize {table}",
                    ir.func_index
                ));
            }
            let ity = if module.table_is_64(table) {
                Ty::I64
            } else {
                Ty::I32
            };
            expect_res(ir, bi, res, ity, "TableSize")?;
        }
        Op::TableFill {
            table,
            dst,
            val,
            len,
        } => {
            if !module.dyn_tables.contains_key(&table) {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: bad TableFill {table}",
                    ir.func_index
                ));
            }
            let ity = if module.table_is_64(table) {
                Ty::I64
            } else {
                Ty::I32
            };
            expect_ty(ir, bi, dst, ity, "TableFill.dst")?;
            expect_ty(ir, bi, val, Ty::I64, "TableFill.val")?;
            expect_ty(ir, bi, len, ity, "TableFill.len")?;
            expect_no_res(ir, bi, res, "TableFill")?;
        }
        Op::MemCopyConst { dst, src, len, .. } => {
            if len > 128 {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: MemCopyConst len {len} > 128",
                    ir.func_index
                ));
            }
            expect_ty(ir, bi, dst, addr_ty, "MemCopyConst.dst")?;
            expect_ty(ir, bi, src, addr_ty, "MemCopyConst.src")?;
            expect_no_res(ir, bi, res, "MemCopyConst")?;
        }
        Op::MemFillConst { dst, val, len, .. } => {
            if len > 128 {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: MemFillConst len {len} > 128",
                    ir.func_index
                ));
            }
            expect_ty(ir, bi, dst, addr_ty, "MemFillConst.dst")?;
            expect_ty(ir, bi, val, Ty::I32, "MemFillConst.val")?;
            expect_no_res(ir, bi, res, "MemFillConst")?;
        }
        Op::MemByteSum { base, count, .. } => {
            expect_ty(ir, bi, base, Ty::I32, "MemByteSum.base")?;
            expect_ty(ir, bi, count, Ty::I32, "MemByteSum.count")?;
            expect_res(ir, bi, res, Ty::I32, "MemByteSum")?;
        }
        Op::MemByteBlur3Div {
            base,
            count,
            divisor,
            ..
        } => {
            if divisor < 3 {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: MemByteBlur3Div divisor {divisor} < 3",
                    ir.func_index
                ));
            }
            expect_ty(ir, bi, base, Ty::I32, "MemByteBlur3Div.base")?;
            expect_ty(ir, bi, count, Ty::I32, "MemByteBlur3Div.count")?;
            expect_no_res(ir, bi, res, "MemByteBlur3Div")?;
        }
        Op::F64AxpyLoop {
            dst,
            src,
            count,
            scale,
            ..
        } => {
            expect_ty(ir, bi, dst, Ty::I32, "F64AxpyLoop.dst")?;
            expect_ty(ir, bi, src, Ty::I32, "F64AxpyLoop.src")?;
            expect_ty(ir, bi, count, Ty::I32, "F64AxpyLoop.count")?;
            expect_ty(ir, bi, scale, Ty::F64, "F64AxpyLoop.scale")?;
            expect_no_res(ir, bi, res, "F64AxpyLoop")?;
        }
        Op::VecElemLoop {
            kind,
            dst,
            src_a,
            src_b,
            count,
            rhs_is_scalar,
        } => {
            let _: VecElemKind = kind;
            expect_ty(ir, bi, dst, Ty::I32, "VecElemLoop.dst")?;
            expect_ty(ir, bi, src_a, Ty::I32, "VecElemLoop.src_a")?;
            let b_ty = if rhs_is_scalar {
                kind.elem_ty()
            } else {
                Ty::I32
            };
            expect_ty(ir, bi, src_b, b_ty, "VecElemLoop.src_b")?;
            expect_ty(ir, bi, count, Ty::I32, "VecElemLoop.count")?;
            expect_no_res(ir, bi, res, "VecElemLoop")?;
        }
        Op::VecReduceLoop {
            kind,
            src_a,
            src_b,
            count,
        } => {
            let _: VecReduceKind = kind;
            expect_ty(ir, bi, src_a, Ty::I32, "VecReduceLoop.src_a")?;
            expect_ty(ir, bi, src_b, Ty::I32, "VecReduceLoop.src_b")?;
            expect_ty(ir, bi, count, Ty::I32, "VecReduceLoop.count")?;
            expect_res(ir, bi, res, kind.result_ty(), "VecReduceLoop")?;
        }
        Op::F64x4BinMem {
            op,
            dst,
            lhs,
            rhs,
            rhs_is_splat,
            ..
        } => {
            if !matches!(
                op,
                FloatBinOp::Add | FloatBinOp::Sub | FloatBinOp::Mul | FloatBinOp::Div
            ) {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: unsupported F64x4BinMem op {op:?}",
                    ir.func_index
                ));
            }
            expect_ty(ir, bi, dst, addr_ty, "F64x4BinMem.dst")?;
            expect_ty(ir, bi, lhs, addr_ty, "F64x4BinMem.lhs")?;
            if rhs_is_splat {
                expect_ty(ir, bi, rhs, Ty::F64, "F64x4BinMem.rhs_splat")?;
            } else {
                expect_ty(ir, bi, rhs, addr_ty, "F64x4BinMem.rhs")?;
            }
            expect_no_res(ir, bi, res, "F64x4BinMem")?;
        }
        Op::Avx2ByteMask32 {
            combine,
            mem_a,
            addr_a,
            off_a,
            vec_a,
            mem_b,
            addr_b,
            off_b,
            vec_b,
            ..
        } => {
            let mem_ty = |m: u32| -> Result<Ty, String> {
                if m == 0 {
                    Ok(addr_ty)
                } else {
                    let Some(em) = module.extra_memories.get((m - 1) as usize) else {
                        return Err(format!(
                            "verify_ir fn {} bb{bi}: Avx2ByteMask32 extra memory {m} out of range",
                            ir.func_index
                        ));
                    };
                    Ok(if em.memory64 { Ty::I64 } else { Ty::I32 })
                }
            };
            if u64::from(off_a) > u64::from(u32::MAX) - 32 {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: Avx2ByteMask32 off_a {off_a} out of range",
                    ir.func_index
                ));
            }
            let aty_a = mem_ty(mem_a)?;
            expect_ty(ir, bi, addr_a, aty_a, "Avx2ByteMask32.addr_a")?;
            expect_ty(ir, bi, vec_a, Ty::V128, "Avx2ByteMask32.vec_a")?;
            if combine != super::ir::ByteMaskCombine::None {
                if u64::from(off_b) > u64::from(u32::MAX) - 32 {
                    return Err(format!(
                        "verify_ir fn {} bb{bi}: Avx2ByteMask32 off_b {off_b} out of range",
                        ir.func_index
                    ));
                }
                let aty_b = mem_ty(mem_b)?;
                expect_ty(ir, bi, addr_b, aty_b, "Avx2ByteMask32.addr_b")?;
                expect_ty(ir, bi, vec_b, Ty::V128, "Avx2ByteMask32.vec_b")?;
            }
            expect_res(ir, bi, res, Ty::I32, "Avx2ByteMask32")?;
        }
        Op::SlpWideChain { desc_idx, args } => {
            let Some(desc) = ir.wide_chains.get(desc_idx as usize) else {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: SlpWideChain desc_idx {desc_idx} out of range",
                    ir.func_index
                ));
            };
            if !matches!(desc.chunks, 2 | 4) || desc.result_slot > 1 || desc.steps.is_empty() {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: invalid SlpWideChain descriptor",
                    ir.func_index
                ));
            }
            let expected_args = 1usize + (desc.n_loads as usize) + (desc.n_bcasts as usize);
            let sl = ir.pool_slice(args);
            if sl.len() != expected_args || desc.load_offs.len() != desc.n_loads as usize {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: SlpWideChain arg count mismatch",
                    ir.func_index
                ));
            }
            expect_ty(ir, bi, sl[0], addr_ty, "SlpWideChain.dst")?;
            for &la in &sl[1..1 + desc.n_loads as usize] {
                expect_ty(ir, bi, la, addr_ty, "SlpWideChain.load")?;
            }
            for &bv in &sl[1 + desc.n_loads as usize..] {
                expect_ty(ir, bi, bv, Ty::V128, "SlpWideChain.bcast")?;
            }
            let width = u64::from(desc.chunks) * 16;
            if u64::from(desc.dst_off) + width > i32::MAX as u64 {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: SlpWideChain dst_off overflow",
                    ir.func_index
                ));
            }
            for &lo in &desc.load_offs {
                if u64::from(lo) + width > i32::MAX as u64 {
                    return Err(format!(
                        "verify_ir fn {} bb{bi}: SlpWideChain load_off overflow",
                        ir.func_index
                    ));
                }
            }
            for &step in &desc.steps {
                match step {
                    super::ir::WideStep::Load {
                        dst_slot,
                        load_idx,
                        offset,
                    } => {
                        if dst_slot > 1
                            || load_idx >= desc.n_loads
                            || u64::from(offset) + width > i32::MAX as u64
                        {
                            return Err(format!(
                                "verify_ir fn {} bb{bi}: invalid SlpWideChain Load step",
                                ir.func_index
                            ));
                        }
                    }
                    super::ir::WideStep::Broadcast {
                        dst_slot,
                        bcast_idx,
                    } => {
                        if dst_slot > 1 || bcast_idx >= desc.n_bcasts {
                            return Err(format!(
                                "verify_ir fn {} bb{bi}: invalid SlpWideChain Broadcast step",
                                ir.func_index
                            ));
                        }
                    }
                    super::ir::WideStep::Bin {
                        op,
                        dst_slot,
                        lhs_slot,
                        rhs_slot,
                    } => {
                        if dst_slot > 1
                            || lhs_slot > 1
                            || rhs_slot > 1
                            || op.is_fma()
                            || (op.is_canon_nan()
                                && (dst_slot != lhs_slot
                                    || rhs_slot == dst_slot
                                    || !desc.uses_canon_nan))
                        {
                            return Err(format!(
                                "verify_ir fn {} bb{bi}: invalid SlpWideChain Bin step",
                                ir.func_index
                            ));
                        }
                    }
                    super::ir::WideStep::BinMem {
                        op,
                        dst_slot,
                        lhs_slot,
                        load_idx,
                        offset,
                    } => {
                        if dst_slot > 1
                            || lhs_slot > 1
                            || load_idx >= desc.n_loads
                            || !op.supports_mem_rhs()
                            || u64::from(offset) + width > i32::MAX as u64
                        {
                            return Err(format!(
                                "verify_ir fn {} bb{bi}: invalid SlpWideChain BinMem step",
                                ir.func_index
                            ));
                        }
                    }
                    super::ir::WideStep::TerMem {
                        op,
                        acc_slot,
                        a_slot,
                        load_idx,
                        offset,
                    } => {
                        if acc_slot > 1
                            || a_slot > 1
                            || acc_slot == a_slot
                            || load_idx >= desc.n_loads
                            || !op.is_fma()
                            || u64::from(offset) + width > i32::MAX as u64
                        {
                            return Err(format!(
                                "verify_ir fn {} bb{bi}: invalid SlpWideChain TerMem step",
                                ir.func_index
                            ));
                        }
                    }
                }
            }
            expect_no_res(ir, bi, res, "SlpWideChain")?;
        }
        Op::SimdOuterLoop { desc_idx, args } => {
            let Some(desc) = ir.outer_simd_loops.get(desc_idx as usize) else {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: SimdOuterLoop desc_idx {desc_idx} out of range",
                    ir.func_index
                ));
            };
            if desc.n_vregs > super::ir::MAX_OUTER_SIMD_VREGS
                || desc.n_f32_args > desc.n_vregs
                || desc.inner_trips == 0
                || desc.inner_steps.is_empty()
            {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: invalid SimdOuterLoop descriptor",
                    ir.func_index
                ));
            }
            let sl = ir.pool_slice(args);
            if sl.len() != 2 + desc.n_f32_args as usize {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: SimdOuterLoop arg count mismatch",
                    ir.func_index
                ));
            }
            expect_ty(ir, bi, sl[0], Ty::I32, "SimdOuterLoop.start_px")?;
            expect_ty(ir, bi, sl[1], Ty::I32, "SimdOuterLoop.end_px")?;
            for &fv in &sl[2..] {
                expect_ty(ir, bi, fv, Ty::F32, "SimdOuterLoop.f32_arg")?;
            }
            let chk_vreg = |v: u8, what: &str| -> Result<(), String> {
                if v >= desc.n_vregs {
                    return Err(format!(
                        "verify_ir fn {} bb{bi}: SimdOuterLoop {what} vreg {v} >= {}",
                        ir.func_index, desc.n_vregs
                    ));
                }
                Ok(())
            };
            let chk_steps = |steps: &[super::ir::OuterSimdStep],
                             allow_break: bool|
             -> Result<(), String> {
                for &st in steps {
                    match st {
                        super::ir::OuterSimdStep::BcastConst { dst, const_idx } => {
                            chk_vreg(dst, "BcastConst.dst")?;
                            if usize::from(const_idx) >= desc.const_f32s.len() {
                                return Err(format!(
                                    "verify_ir fn {} bb{bi}: SimdOuterLoop const_idx out of range",
                                    ir.func_index
                                ));
                            }
                        }
                        super::ir::OuterSimdStep::CvtPxToF32 { dst, .. } => {
                            chk_vreg(dst, "CvtPxToF32.dst")?;
                        }
                        super::ir::OuterSimdStep::Move { dst, src } => {
                            chk_vreg(dst, "Move.dst")?;
                            chk_vreg(src, "Move.src")?;
                        }
                        super::ir::OuterSimdStep::F32Bin { op, dst, lhs, rhs } => {
                            if !matches!(
                                op,
                                FloatBinOp::Add
                                    | FloatBinOp::Sub
                                    | FloatBinOp::Mul
                                    | FloatBinOp::Div
                            ) {
                                return Err(format!(
                                    "verify_ir fn {} bb{bi}: unsupported SimdOuterLoop F32Bin {op:?}",
                                    ir.func_index
                                ));
                            }
                            chk_vreg(dst, "F32Bin.dst")?;
                            chk_vreg(lhs, "F32Bin.lhs")?;
                            chk_vreg(rhs, "F32Bin.rhs")?;
                        }
                        super::ir::OuterSimdStep::F32Un { op, dst, src } => {
                            if !matches!(
                                op,
                                super::ir::FloatUnOp::Neg
                                    | super::ir::FloatUnOp::Abs
                                    | super::ir::FloatUnOp::Sqrt
                            ) {
                                return Err(format!(
                                    "verify_ir fn {} bb{bi}: unsupported SimdOuterLoop F32Un {op:?}",
                                    ir.func_index
                                ));
                            }
                            chk_vreg(dst, "F32Un.dst")?;
                            chk_vreg(src, "F32Un.src")?;
                        }
                        super::ir::OuterSimdStep::BreakIf { lhs, rhs, .. } => {
                            if !allow_break {
                                return Err(format!(
                                    "verify_ir fn {} bb{bi}: SimdOuterLoop BreakIf outside inner_steps",
                                    ir.func_index
                                ));
                            }
                            chk_vreg(lhs, "BreakIf.lhs")?;
                            chk_vreg(rhs, "BreakIf.rhs")?;
                        }
                    }
                }
                Ok(())
            };
            chk_steps(&desc.init_steps, false)?;
            chk_steps(&desc.pre_steps, false)?;
            chk_steps(&desc.inner_steps, true)?;
            for &(d, s) in &desc.backedge_copies {
                chk_vreg(d, "backedge.dst")?;
                chk_vreg(s, "backedge.src")?;
            }
            expect_res(ir, bi, res, Ty::I32, "SimdOuterLoop")?;
        }
        Op::V128Splat { kind, val } => {
            expect_ty(ir, bi, val, kind.scalar_ty(), "V128Splat")?;
            expect_res(ir, bi, res, Ty::V128, "V128Splat")?;
        }
        Op::V128ExtractLane { kind, v, lane } => {
            if lane >= kind.num_lanes() {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: bad V128ExtractLane lane {lane} for {kind:?}",
                    ir.func_index
                ));
            }
            expect_ty(ir, bi, v, Ty::V128, "V128ExtractLane")?;
            expect_res(ir, bi, res, kind.scalar_ty(), "V128ExtractLane")?;
        }
        Op::V128ReplaceLane { kind, v, x, lane } => {
            if lane >= kind.num_lanes() {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: bad V128ReplaceLane lane {lane} for {kind:?}",
                    ir.func_index
                ));
            }
            expect_ty(ir, bi, v, Ty::V128, "V128ReplaceLane.v")?;
            expect_ty(ir, bi, x, kind.scalar_ty(), "V128ReplaceLane.x")?;
            expect_res(ir, bi, res, Ty::V128, "V128ReplaceLane")?;
        }
        Op::V128Shuffle { a, b, lanes_idx } => {
            if (lanes_idx as usize) >= ir.v128_consts.len() {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: V128Shuffle lanes_idx {lanes_idx} out of range",
                    ir.func_index
                ));
            }
            expect_ty(ir, bi, a, Ty::V128, "V128Shuffle.a")?;
            expect_ty(ir, bi, b, Ty::V128, "V128Shuffle.b")?;
            expect_res(ir, bi, res, Ty::V128, "V128Shuffle")?;
        }
        Op::V128Un { a, .. } => {
            expect_ty(ir, bi, a, Ty::V128, "V128Un.a")?;
            expect_res(ir, bi, res, Ty::V128, "V128Un")?;
        }
        Op::V128Bin { a, b, .. } => {
            expect_ty(ir, bi, a, Ty::V128, "V128Bin.a")?;
            expect_ty(ir, bi, b, Ty::V128, "V128Bin.b")?;
            expect_res(ir, bi, res, Ty::V128, "V128Bin")?;
        }
        Op::V128Ternary { a, b, c, .. } => {
            expect_ty(ir, bi, a, Ty::V128, "V128Ternary.a")?;
            expect_ty(ir, bi, b, Ty::V128, "V128Ternary.b")?;
            expect_ty(ir, bi, c, Ty::V128, "V128Ternary.c")?;
            expect_res(ir, bi, res, Ty::V128, "V128Ternary")?;
        }
        Op::V128ToI32 { a, .. } => {
            expect_ty(ir, bi, a, Ty::V128, "V128ToI32.a")?;
            expect_res(ir, bi, res, Ty::I32, "V128ToI32")?;
        }
        Op::V128Shift { v, shift, .. } => {
            expect_ty(ir, bi, v, Ty::V128, "V128Shift.v")?;
            expect_ty(ir, bi, shift, Ty::I32, "V128Shift.shift")?;
            expect_res(ir, bi, res, Ty::V128, "V128Shift")?;
        }
        Op::Call { func, args, rets } => {
            expect_no_res(ir, bi, res, "Call")?;
            check_val_range(ir, args, "Call.args")?;
            check_val_range(ir, rets, "Call.rets")?;
            let fty = module.func_type(func as usize).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: Call func {func} out of range",
                    ir.func_index
                )
            })?;
            verify_call_sig(ir, bi, &fty.params, &fty.results, args, rets, "Call")?;
        }
        Op::CallIndirect {
            ci_id,
            idx,
            args,
            rets,
        } => {
            expect_no_res(ir, bi, res, "CallIndirect")?;
            check_val_range(ir, args, "CallIndirect.args")?;
            check_val_range(ir, rets, "CallIndirect.rets")?;
            let ci = module.ci_sigs.get(ci_id as usize).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: CallIndirect ci_id {ci_id} out of range",
                    ir.func_index
                )
            })?;
            let expected_idx_ty = if ci.is_call_ref || ci.table_is64 {
                Ty::I64
            } else {
                Ty::I32
            };
            expect_ty(ir, bi, idx, expected_idx_ty, "CallIndirect.idx")?;
            let fty = module
                .module_types
                .get(ci.type_idx as usize)
                .ok_or_else(|| {
                    format!(
                        "verify_ir fn {} bb{bi}: CallIndirect type_idx {} out of range",
                        ir.func_index, ci.type_idx
                    )
                })?;
            verify_call_sig(
                ir,
                bi,
                &fty.params,
                &fty.results,
                args,
                rets,
                "CallIndirect",
            )?;
        }
        Op::ExnAlloc { tag, args } => {
            expect_res(ir, bi, res, Ty::I64, "ExnAlloc")?;
            check_val_range(ir, args, "ExnAlloc.args")?;
            let &fti = module.tags.get(tag as usize).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: ExnAlloc tag {tag} out of range",
                    ir.func_index
                )
            })?;
            let fty = &module.module_types[fti as usize];
            let av = ir.pool_slice(args);
            if av.len() != fty.params.len() {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: ExnAlloc arg count {} != {}",
                    ir.func_index,
                    av.len(),
                    fty.params.len()
                ));
            }
            for (&v, &pt) in av.iter().zip(&fty.params) {
                expect_ty(ir, bi, v, Ty::from_val(pt), "ExnAlloc.arg")?;
            }
        }
        Op::ExnSetActive(h) => {
            expect_no_res(ir, bi, res, "ExnSetActive")?;
            expect_ty(ir, bi, h, Ty::I64, "ExnSetActive")?;
        }
        Op::ExnGetActive => expect_res(ir, bi, res, Ty::I64, "ExnGetActive")?,
        Op::ExnClearActive => expect_no_res(ir, bi, res, "ExnClearActive")?,
        Op::ExnGetTag(h) => {
            expect_res(ir, bi, res, Ty::I32, "ExnGetTag")?;
            expect_ty(ir, bi, h, Ty::I64, "ExnGetTag")?;
        }
        Op::TagId(tag) => {
            expect_res(ir, bi, res, Ty::I32, "TagId")?;
            if (tag as usize) >= module.tags.len() {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: TagId {tag} out of range",
                    ir.func_index
                ));
            }
        }
        Op::FuncRef(func) => {
            expect_res(ir, bi, res, Ty::I64, "FuncRef")?;
            if (func as usize) >= module.func_type_idx.len() {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: FuncRef {func} out of range",
                    ir.func_index
                ));
            }
        }
        Op::ExnGetPayload {
            handle,
            tag,
            field,
            ty,
        } => {
            expect_res(ir, bi, res, ty, "ExnGetPayload")?;
            expect_ty(ir, bi, handle, Ty::I64, "ExnGetPayload.handle")?;
            let &fti = module.tags.get(tag as usize).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: ExnGetPayload tag {tag} out of range",
                    ir.func_index
                )
            })?;
            let &pt = module.module_types[fti as usize]
                .params
                .get(field as usize)
                .ok_or_else(|| {
                    format!(
                        "verify_ir fn {} bb{bi}: ExnGetPayload field {field} out of range",
                        ir.func_index
                    )
                })?;
            if Ty::from_val(pt) != ty {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: ExnGetPayload type mismatch",
                    ir.func_index
                ));
            }
        }
        Op::PgoFuncEnter(_) => expect_no_res(ir, bi, res, "PgoFuncEnter")?,
        Op::PgoRecordCi { ci_id, idx, .. } => {
            expect_no_res(ir, bi, res, "PgoRecordCi")?;
            let ci = module.ci_sigs.get(ci_id as usize).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: PgoRecordCi ci_id {ci_id} out of range",
                    ir.func_index
                )
            })?;
            let idx_ty = if ci.is_call_ref || ci.table_is64 {
                Ty::I64
            } else {
                Ty::I32
            };
            expect_ty(ir, bi, idx, idx_ty, "PgoRecordCi.idx")?;
        }
        Op::CiCheckTarget {
            ci_id,
            idx,
            expected_func,
        } => {
            expect_res(ir, bi, res, Ty::I32, "CiCheckTarget")?;
            let ci = module.ci_sigs.get(ci_id as usize).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: CiCheckTarget ci_id {ci_id} out of range",
                    ir.func_index
                )
            })?;
            let idx_ty = if ci.is_call_ref || ci.table_is64 {
                Ty::I64
            } else {
                Ty::I32
            };
            expect_ty(ir, bi, idx, idx_ty, "CiCheckTarget.idx")?;
            if (expected_func as usize) >= module.func_canon_sig.len() {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: CiCheckTarget func {expected_func} out of range",
                    ir.func_index
                ));
            }
        }
        Op::GcNull | Op::GcConstI31(_) => expect_res(ir, bi, res, Ty::I64, "GcNull/GcConstI31")?,
        Op::ExternNull | Op::ExternConstI31(_) => {
            expect_res(ir, bi, res, Ty::I64, "ExternNull/ExternConstI31")?
        }
        Op::RefEq(a, b) => {
            expect_res(ir, bi, res, Ty::I32, "RefEq")?;
            expect_ty(ir, bi, a, Ty::I64, "RefEq.a")?;
            expect_ty(ir, bi, b, Ty::I64, "RefEq.b")?;
        }
        Op::RefI31(x) => {
            expect_res(ir, bi, res, Ty::I64, "RefI31")?;
            expect_ty(ir, bi, x, Ty::I32, "RefI31")?;
        }
        Op::I31GetS(r) | Op::I31GetU(r) => {
            expect_res(ir, bi, res, Ty::I32, "I31Get")?;
            expect_ty(ir, bi, r, Ty::I64, "I31Get")?;
        }
        Op::AnyConvertExtern(v) | Op::ExternConvertAny(v) => {
            expect_res(ir, bi, res, Ty::I64, "ConvertExternAny")?;
            expect_ty(ir, bi, v, Ty::I64, "ConvertExternAny")?;
        }
        Op::StructNew { ty, fields } => {
            expect_res(ir, bi, res, Ty::I64, "StructNew")?;
            check_val_range(ir, fields, "StructNew.fields")?;
            let cid = *module.type_canon.get(ty as usize).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: StructNew type {ty} out of range",
                    ir.func_index
                )
            })? as usize;
            let GcCompositeInfo::Struct {
                fields: ref fdefs, ..
            } = module.gc_canon_types[cid].composite
            else {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: StructNew type {ty} is not a struct",
                    ir.func_index
                ));
            };
            let vals = ir.pool_slice(fields);
            if vals.len() != fdefs.len() {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: StructNew field count {} != {}",
                    ir.func_index,
                    vals.len(),
                    fdefs.len()
                ));
            }
            for (&v, fd) in vals.iter().zip(fdefs) {
                expect_ty(
                    ir,
                    bi,
                    v,
                    X64Module::storage_to_ty(fd.storage),
                    "StructNew.field",
                )?;
            }
        }
        Op::StructNewDefault(ty) => {
            expect_res(ir, bi, res, Ty::I64, "StructNewDefault")?;
            let cid = *module.type_canon.get(ty as usize).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: StructNewDefault type {ty} out of range",
                    ir.func_index
                )
            })? as usize;
            if !matches!(
                module.gc_canon_types[cid].composite,
                GcCompositeInfo::Struct { .. }
            ) {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: StructNewDefault type {ty} is not a struct",
                    ir.func_index
                ));
            }
        }
        Op::StructNewDesc { ty, desc, fields } => {
            expect_res(ir, bi, res, Ty::I64, "StructNewDesc")?;
            expect_ty(ir, bi, desc, Ty::I64, "StructNewDesc.desc")?;
            check_val_range(ir, fields, "StructNewDesc.fields")?;
            let cid = *module.type_canon.get(ty as usize).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: StructNewDesc type {ty} out of range",
                    ir.func_index
                )
            })? as usize;
            let GcCompositeInfo::Struct {
                fields: ref fdefs,
                has_descriptor: true,
                ..
            } = module.gc_canon_types[cid].composite
            else {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: StructNewDesc type {ty} is not a described struct",
                    ir.func_index
                ));
            };
            let vals = ir.pool_slice(fields);
            if vals.len() != fdefs.len() {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: StructNewDesc field count {} != {}",
                    ir.func_index,
                    vals.len(),
                    fdefs.len()
                ));
            }
            for (&v, fd) in vals.iter().zip(fdefs) {
                expect_ty(
                    ir,
                    bi,
                    v,
                    X64Module::storage_to_ty(fd.storage),
                    "StructNewDesc.field",
                )?;
            }
        }
        Op::StructNewDefaultDesc { ty, desc } => {
            expect_res(ir, bi, res, Ty::I64, "StructNewDefaultDesc")?;
            expect_ty(ir, bi, desc, Ty::I64, "StructNewDefaultDesc.desc")?;
            let cid = *module.type_canon.get(ty as usize).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: StructNewDefaultDesc type {ty} out of range",
                    ir.func_index
                )
            })? as usize;
            if !matches!(
                module.gc_canon_types[cid].composite,
                GcCompositeInfo::Struct {
                    has_descriptor: true,
                    ..
                }
            ) {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: StructNewDefaultDesc type {ty} is not a described struct",
                    ir.func_index
                ));
            }
        }
        Op::RefGetDesc { ty, obj } => {
            expect_res(ir, bi, res, Ty::I64, "RefGetDesc")?;
            expect_ty(ir, bi, obj, Ty::I64, "RefGetDesc.obj")?;
            let cid = *module.type_canon.get(ty as usize).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: RefGetDesc type {ty} out of range",
                    ir.func_index
                )
            })? as usize;
            if !matches!(
                module.gc_canon_types[cid].composite,
                GcCompositeInfo::Struct {
                    has_descriptor: true,
                    ..
                }
            ) {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: RefGetDesc type {ty} is not a described struct",
                    ir.func_index
                ));
            }
        }
        Op::StructGet {
            ty,
            field,
            kind,
            obj,
        } => {
            expect_res(ir, bi, res, kind.ty(), "StructGet")?;
            expect_ty(ir, bi, obj, Ty::I64, "StructGet.obj")?;
            let cid = *module.type_canon.get(ty as usize).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: StructGet type {ty} out of range",
                    ir.func_index
                )
            })? as usize;
            let GcCompositeInfo::Struct {
                fields: ref fdefs, ..
            } = module.gc_canon_types[cid].composite
            else {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: StructGet type {ty} is not a struct",
                    ir.func_index
                ));
            };
            let fd = fdefs.get(field as usize).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: StructGet field {field} out of range",
                    ir.func_index
                )
            })?;
            let expected_ty = match kind {
                GcFieldLoadKind::Val(_) => X64Module::storage_to_ty(fd.storage),
                GcFieldLoadKind::I8S
                | GcFieldLoadKind::I8U
                | GcFieldLoadKind::I16S
                | GcFieldLoadKind::I16U => Ty::I32,
            };
            if kind.ty() != expected_ty {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: StructGet load kind mismatch",
                    ir.func_index
                ));
            }
        }
        Op::StructSet {
            ty,
            field,
            obj,
            val,
        } => {
            expect_no_res(ir, bi, res, "StructSet")?;
            expect_ty(ir, bi, obj, Ty::I64, "StructSet.obj")?;
            let cid = *module.type_canon.get(ty as usize).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: StructSet type {ty} out of range",
                    ir.func_index
                )
            })? as usize;
            let GcCompositeInfo::Struct {
                fields: ref fdefs, ..
            } = module.gc_canon_types[cid].composite
            else {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: StructSet type {ty} is not a struct",
                    ir.func_index
                ));
            };
            let fd = fdefs.get(field as usize).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: StructSet field {field} out of range",
                    ir.func_index
                )
            })?;
            expect_ty(
                ir,
                bi,
                val,
                X64Module::storage_to_ty(fd.storage),
                "StructSet.val",
            )?;
        }
        Op::ArrayNew { ty, init, len } => {
            expect_res(ir, bi, res, Ty::I64, "ArrayNew")?;
            expect_ty(ir, bi, len, Ty::I32, "ArrayNew.len")?;
            let cid = *module.type_canon.get(ty as usize).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: ArrayNew type {ty} out of range",
                    ir.func_index
                )
            })? as usize;
            let GcCompositeInfo::Array { elem, .. } = module.gc_canon_types[cid].composite else {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: ArrayNew type {ty} is not an array",
                    ir.func_index
                ));
            };
            expect_ty(
                ir,
                bi,
                init,
                X64Module::storage_to_ty(elem),
                "ArrayNew.init",
            )?;
        }
        Op::ArrayNewDefault { ty, len } => {
            expect_res(ir, bi, res, Ty::I64, "ArrayNewDefault")?;
            expect_ty(ir, bi, len, Ty::I32, "ArrayNewDefault.len")?;
            let cid = *module.type_canon.get(ty as usize).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: ArrayNewDefault type {ty} out of range",
                    ir.func_index
                )
            })? as usize;
            if !matches!(
                module.gc_canon_types[cid].composite,
                GcCompositeInfo::Array { .. }
            ) {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: ArrayNewDefault type {ty} is not an array",
                    ir.func_index
                ));
            }
        }
        Op::ArrayNewFixed { ty, elems } => {
            expect_res(ir, bi, res, Ty::I64, "ArrayNewFixed")?;
            check_val_range(ir, elems, "ArrayNewFixed.elems")?;
            let cid = *module.type_canon.get(ty as usize).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: ArrayNewFixed type {ty} out of range",
                    ir.func_index
                )
            })? as usize;
            let GcCompositeInfo::Array { elem, .. } = module.gc_canon_types[cid].composite else {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: ArrayNewFixed type {ty} is not an array",
                    ir.func_index
                ));
            };
            let ety = X64Module::storage_to_ty(elem);
            for &v in ir.pool_slice(elems) {
                expect_ty(ir, bi, v, ety, "ArrayNewFixed.elem")?;
            }
        }
        Op::ArrayNewData { ty, data, src, len } => {
            expect_res(ir, bi, res, Ty::I64, "ArrayNewData")?;
            expect_ty(ir, bi, src, Ty::I32, "ArrayNewData.src")?;
            expect_ty(ir, bi, len, Ty::I32, "ArrayNewData.len")?;
            if (ty as usize) >= module.type_canon.len() || (data as usize) >= module.data_seg_count
            {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: ArrayNewData index out of range",
                    ir.func_index
                ));
            }
        }
        Op::ArrayNewElem { ty, elem, src, len } => {
            expect_res(ir, bi, res, Ty::I64, "ArrayNewElem")?;
            expect_ty(ir, bi, src, Ty::I32, "ArrayNewElem.src")?;
            expect_ty(ir, bi, len, Ty::I32, "ArrayNewElem.len")?;
            if (ty as usize) >= module.type_canon.len() || (elem as usize) >= module.elem_segs.len()
            {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: ArrayNewElem index out of range",
                    ir.func_index
                ));
            }
        }
        Op::ArrayGet {
            ty,
            kind,
            arr,
            idx,
            checked: _,
        } => {
            expect_res(ir, bi, res, kind.ty(), "ArrayGet")?;
            expect_ty(ir, bi, arr, Ty::I64, "ArrayGet.arr")?;
            expect_ty(ir, bi, idx, Ty::I32, "ArrayGet.idx")?;
            if (ty as usize) >= module.type_canon.len() {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: ArrayGet type {ty} out of range",
                    ir.func_index
                ));
            }
        }
        Op::ArraySet {
            ty,
            arr,
            idx,
            val,
            checked: _,
        } => {
            expect_no_res(ir, bi, res, "ArraySet")?;
            expect_ty(ir, bi, arr, Ty::I64, "ArraySet.arr")?;
            expect_ty(ir, bi, idx, Ty::I32, "ArraySet.idx")?;
            let cid = *module.type_canon.get(ty as usize).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: ArraySet type {ty} out of range",
                    ir.func_index
                )
            })? as usize;
            let GcCompositeInfo::Array { elem, .. } = module.gc_canon_types[cid].composite else {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: ArraySet type {ty} is not an array",
                    ir.func_index
                ));
            };
            expect_ty(ir, bi, val, X64Module::storage_to_ty(elem), "ArraySet.val")?;
        }
        Op::ArrayLen(arr) => {
            expect_res(ir, bi, res, Ty::I32, "ArrayLen")?;
            expect_ty(ir, bi, arr, Ty::I64, "ArrayLen.arr")?;
        }
        Op::ArrayFill {
            ty,
            arr,
            dst,
            val,
            len,
        } => {
            expect_no_res(ir, bi, res, "ArrayFill")?;
            expect_ty(ir, bi, arr, Ty::I64, "ArrayFill.arr")?;
            expect_ty(ir, bi, dst, Ty::I32, "ArrayFill.dst")?;
            expect_ty(ir, bi, len, Ty::I32, "ArrayFill.len")?;
            let cid = *module.type_canon.get(ty as usize).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: ArrayFill type {ty} out of range",
                    ir.func_index
                )
            })? as usize;
            let GcCompositeInfo::Array { elem, .. } = module.gc_canon_types[cid].composite else {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: ArrayFill type {ty} is not an array",
                    ir.func_index
                ));
            };
            expect_ty(ir, bi, val, X64Module::storage_to_ty(elem), "ArrayFill.val")?;
        }
        Op::ArrayCopy {
            dst_ty,
            src_ty,
            dst,
            dst_off,
            src,
            src_off,
            len,
        } => {
            expect_no_res(ir, bi, res, "ArrayCopy")?;
            expect_ty(ir, bi, dst, Ty::I64, "ArrayCopy.dst")?;
            expect_ty(ir, bi, dst_off, Ty::I32, "ArrayCopy.dst_off")?;
            expect_ty(ir, bi, src, Ty::I64, "ArrayCopy.src")?;
            expect_ty(ir, bi, src_off, Ty::I32, "ArrayCopy.src_off")?;
            expect_ty(ir, bi, len, Ty::I32, "ArrayCopy.len")?;
            if (dst_ty as usize) >= module.type_canon.len()
                || (src_ty as usize) >= module.type_canon.len()
            {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: ArrayCopy type out of range",
                    ir.func_index
                ));
            }
        }
        Op::ArrayInitData {
            ty,
            data,
            arr,
            dst,
            src,
            len,
        } => {
            expect_no_res(ir, bi, res, "ArrayInitData")?;
            expect_ty(ir, bi, arr, Ty::I64, "ArrayInitData.arr")?;
            expect_ty(ir, bi, dst, Ty::I32, "ArrayInitData.dst")?;
            expect_ty(ir, bi, src, Ty::I32, "ArrayInitData.src")?;
            expect_ty(ir, bi, len, Ty::I32, "ArrayInitData.len")?;
            if (ty as usize) >= module.type_canon.len() || (data as usize) >= module.data_seg_count
            {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: ArrayInitData index out of range",
                    ir.func_index
                ));
            }
        }
        Op::ArrayInitElem {
            ty,
            elem,
            arr,
            dst,
            src,
            len,
        } => {
            expect_no_res(ir, bi, res, "ArrayInitElem")?;
            expect_ty(ir, bi, arr, Ty::I64, "ArrayInitElem.arr")?;
            expect_ty(ir, bi, dst, Ty::I32, "ArrayInitElem.dst")?;
            expect_ty(ir, bi, src, Ty::I32, "ArrayInitElem.src")?;
            expect_ty(ir, bi, len, Ty::I32, "ArrayInitElem.len")?;
            if (ty as usize) >= module.type_canon.len() || (elem as usize) >= module.elem_segs.len()
            {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: ArrayInitElem index out of range",
                    ir.func_index
                ));
            }
        }
        Op::RefTest { val, heap, .. } => {
            expect_res(ir, bi, res, Ty::I32, "RefTest")?;
            expect_ty(ir, bi, val, Ty::I64, "RefTest.val")?;
            if let GcHeapTarget::Concrete { canon_id, .. }
            | GcHeapTarget::ConcreteCont { canon_id, .. } = heap
                && (canon_id as usize) >= module.gc_canon_types.len()
            {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: RefTest canon_id {canon_id} out of range",
                    ir.func_index
                ));
            }
        }
        Op::RefCast { val, heap, .. } => {
            expect_res(ir, bi, res, Ty::I64, "RefCast")?;
            expect_ty(ir, bi, val, Ty::I64, "RefCast.val")?;
            if let GcHeapTarget::Concrete { canon_id, .. }
            | GcHeapTarget::ConcreteCont { canon_id, .. } = heap
                && (canon_id as usize) >= module.gc_canon_types.len()
            {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: RefCast canon_id {canon_id} out of range",
                    ir.func_index
                ));
            }
        }
        Op::RefTestDescEq {
            val, desc, heap, ..
        } => {
            expect_res(ir, bi, res, Ty::I32, "RefTestDescEq")?;
            expect_ty(ir, bi, val, Ty::I64, "RefTestDescEq.val")?;
            expect_ty(ir, bi, desc, Ty::I64, "RefTestDescEq.desc")?;
            if let GcHeapTarget::Concrete { canon_id, .. }
            | GcHeapTarget::ConcreteCont { canon_id, .. } = heap
                && (canon_id as usize) >= module.gc_canon_types.len()
            {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: RefTestDescEq canon_id {canon_id} out of range",
                    ir.func_index
                ));
            }
        }
        Op::RefCastDescEq {
            val, desc, heap, ..
        } => {
            expect_res(ir, bi, res, Ty::I64, "RefCastDescEq")?;
            expect_ty(ir, bi, val, Ty::I64, "RefCastDescEq.val")?;
            expect_ty(ir, bi, desc, Ty::I64, "RefCastDescEq.desc")?;
            if let GcHeapTarget::Concrete { canon_id, .. }
            | GcHeapTarget::ConcreteCont { canon_id, .. } = heap
                && (canon_id as usize) >= module.gc_canon_types.len()
            {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: RefCastDescEq canon_id {canon_id} out of range",
                    ir.func_index
                ));
            }
        }
        Op::AtomicFence => {
            expect_no_res(ir, bi, res, "AtomicFence")?;
        }
        Op::AtomicLoad {
            mem, res_ty, addr, ..
        } => {
            expect_res(ir, bi, res, res_ty, "AtomicLoad")?;
            let addr_ty = if module.mem_is_64(mem) {
                Ty::I64
            } else {
                Ty::I32
            };
            expect_ty(ir, bi, addr, addr_ty, "AtomicLoad.addr")?;
        }
        Op::AtomicStore {
            mem,
            width,
            addr,
            val,
            ..
        } => {
            expect_no_res(ir, bi, res, "AtomicStore")?;
            let addr_ty = if module.mem_is_64(mem) {
                Ty::I64
            } else {
                Ty::I32
            };
            expect_ty(ir, bi, addr, addr_ty, "AtomicStore.addr")?;
            let vty = ir.val_tys[val.0 as usize];
            if !matches!(vty, Ty::I32 | Ty::I64)
                || (width == super::ir::AtomicWidth::B8 && vty != Ty::I64)
            {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: invalid AtomicStore val type {vty:?}",
                    ir.func_index
                ));
            }
        }
        Op::AtomicRmw {
            mem,
            res_ty,
            addr,
            val,
            ..
        } => {
            expect_res(ir, bi, res, res_ty, "AtomicRmw")?;
            let addr_ty = if module.mem_is_64(mem) {
                Ty::I64
            } else {
                Ty::I32
            };
            expect_ty(ir, bi, addr, addr_ty, "AtomicRmw.addr")?;
            expect_ty(ir, bi, val, res_ty, "AtomicRmw.val")?;
        }
        Op::AtomicCmpxchg {
            mem,
            res_ty,
            addr,
            expected,
            replacement,
            ..
        } => {
            expect_res(ir, bi, res, res_ty, "AtomicCmpxchg")?;
            let addr_ty = if module.mem_is_64(mem) {
                Ty::I64
            } else {
                Ty::I32
            };
            expect_ty(ir, bi, addr, addr_ty, "AtomicCmpxchg.addr")?;
            expect_ty(ir, bi, expected, res_ty, "AtomicCmpxchg.expected")?;
            expect_ty(ir, bi, replacement, res_ty, "AtomicCmpxchg.replacement")?;
        }
        Op::AtomicWait {
            mem,
            is_64,
            addr,
            expected,
            timeout,
            ..
        } => {
            expect_res(ir, bi, res, Ty::I32, "AtomicWait")?;
            let addr_ty = if module.mem_is_64(mem) {
                Ty::I64
            } else {
                Ty::I32
            };
            expect_ty(ir, bi, addr, addr_ty, "AtomicWait.addr")?;
            expect_ty(
                ir,
                bi,
                expected,
                if is_64 { Ty::I64 } else { Ty::I32 },
                "AtomicWait.expected",
            )?;
            expect_ty(ir, bi, timeout, Ty::I64, "AtomicWait.timeout")?;
        }
        Op::AtomicNotify {
            mem, addr, count, ..
        } => {
            expect_res(ir, bi, res, Ty::I32, "AtomicNotify")?;
            let addr_ty = if module.mem_is_64(mem) {
                Ty::I64
            } else {
                Ty::I32
            };
            expect_ty(ir, bi, addr, addr_ty, "AtomicNotify.addr")?;
            expect_ty(ir, bi, count, Ty::I32, "AtomicNotify.count")?;
        }
        Op::ContNew { cont_ty, func_ref } => {
            expect_res(ir, bi, res, Ty::I64, "ContNew")?;
            expect_ty(ir, bi, func_ref, Ty::I64, "ContNew.func_ref")?;
            if module.cont_func_type(cont_ty).is_none() {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: ContNew type {cont_ty} is not a cont type",
                    ir.func_index
                ));
            }
        }
        Op::ContBind {
            src_ty,
            dst_ty,
            cont,
            args,
        } => {
            expect_res(ir, bi, res, Ty::I64, "ContBind")?;
            expect_ty(ir, bi, cont, Ty::I64, "ContBind.cont")?;
            let ft_a = module.cont_func_type(src_ty).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: ContBind src_ty {src_ty} is not a cont type",
                    ir.func_index
                )
            })?;
            let ft_b = module.cont_func_type(dst_ty).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: ContBind dst_ty {dst_ty} is not a cont type",
                    ir.func_index
                )
            })?;
            let prefix = ft_a
                .params
                .len()
                .checked_sub(ft_b.params.len())
                .ok_or_else(|| {
                    format!(
                        "verify_ir fn {} bb{bi}: ContBind arity mismatch",
                        ir.func_index
                    )
                })?;
            let av = ir.pool_slice(args);
            if av.len() != prefix {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: ContBind arg count {} != {prefix}",
                    ir.func_index,
                    av.len()
                ));
            }
            for (&v, &vt) in av.iter().zip(&ft_a.params[..prefix]) {
                expect_ty(ir, bi, v, Ty::from_val(vt), "ContBind.arg")?;
            }
        }
        Op::ContSuspend {
            tag,
            args,
            has_catch,
            ..
        } => {
            if has_catch {
                expect_res(ir, bi, res, Ty::I32, "ContSuspend")?;
            } else {
                expect_no_res(ir, bi, res, "ContSuspend")?;
            }
            let &fti = module.tags.get(tag as usize).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: ContSuspend tag {tag} out of range",
                    ir.func_index
                )
            })?;
            let fty = &module.module_types[fti as usize];
            let av = ir.pool_slice(args);
            if av.len() != fty.params.len() {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: ContSuspend arg count {} != {}",
                    ir.func_index,
                    av.len(),
                    fty.params.len()
                ));
            }
            for (&v, &vt) in av.iter().zip(&fty.params) {
                expect_ty(ir, bi, v, Ty::from_val(vt), "ContSuspend.arg")?;
            }
        }
        Op::ContSwitch {
            cont_ty,
            tag,
            cont,
            args,
            has_catch,
            ..
        } => {
            if has_catch {
                expect_res(ir, bi, res, Ty::I32, "ContSwitch")?;
            } else {
                expect_no_res(ir, bi, res, "ContSwitch")?;
            }
            expect_ty(ir, bi, cont, Ty::I64, "ContSwitch.cont")?;
            if (tag as usize) >= module.tags.len() {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: ContSwitch tag {tag} out of range",
                    ir.func_index
                ));
            }
            let ft = module.cont_func_type(cont_ty).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: ContSwitch type {cont_ty} is not a cont type",
                    ir.func_index
                )
            })?;
            let n_args = ft.params.len().checked_sub(1).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: ContSwitch target lacks peer parameter",
                    ir.func_index
                )
            })?;
            let av = ir.pool_slice(args);
            if av.len() != n_args {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: ContSwitch arg count {} != {n_args}",
                    ir.func_index,
                    av.len()
                ));
            }
            for (&v, &vt) in av.iter().zip(&ft.params[..n_args]) {
                expect_ty(ir, bi, v, Ty::from_val(vt), "ContSwitch.arg")?;
            }
        }
        Op::ContResume {
            kind,
            cont_ty,
            cont,
            args,
            handlers_start,
            handlers_len,
            ..
        } => {
            expect_res(ir, bi, res, Ty::I32, "ContResume")?;
            expect_ty(ir, bi, cont, Ty::I64, "ContResume.cont")?;
            let ft = module.cont_func_type(cont_ty).ok_or_else(|| {
                format!(
                    "verify_ir fn {} bb{bi}: ContResume type {cont_ty} is not a cont type",
                    ir.func_index
                )
            })?;
            let end = (handlers_start as usize)
                .checked_add(handlers_len as usize)
                .ok_or("verify_ir: ContResume handler slice overflow")?;
            if end > ir.cont_handlers.len() {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: ContResume handlers {handlers_start}..{end} out of range ({})",
                    ir.func_index,
                    ir.cont_handlers.len()
                ));
            }
            for &(htag, _) in &ir.cont_handlers[handlers_start as usize..end] {
                if (htag as usize) >= module.tags.len() {
                    return Err(format!(
                        "verify_ir fn {} bb{bi}: ContResume handler tag {htag} out of range",
                        ir.func_index
                    ));
                }
            }
            let av = ir.pool_slice(args);
            match kind {
                super::ir::ContResumeKind::Resume => {
                    if av.len() != ft.params.len() {
                        return Err(format!(
                            "verify_ir fn {} bb{bi}: ContResume arg count {} != {}",
                            ir.func_index,
                            av.len(),
                            ft.params.len()
                        ));
                    }
                    for (&v, &vt) in av.iter().zip(&ft.params) {
                        expect_ty(ir, bi, v, Ty::from_val(vt), "ContResume.arg")?;
                    }
                }
                super::ir::ContResumeKind::ResumeThrow { exn_tag } => {
                    let &tfti = module.tags.get(exn_tag as usize).ok_or_else(|| {
                        format!(
                            "verify_ir fn {} bb{bi}: ContResume ResumeThrow tag {exn_tag} out of range",
                            ir.func_index
                        )
                    })?;
                    let tfty = &module.module_types[tfti as usize];
                    if av.len() != tfty.params.len() {
                        return Err(format!(
                            "verify_ir fn {} bb{bi}: ContResume ResumeThrow arg count {} != {}",
                            ir.func_index,
                            av.len(),
                            tfty.params.len()
                        ));
                    }
                    for (&v, &vt) in av.iter().zip(&tfty.params) {
                        expect_ty(ir, bi, v, Ty::from_val(vt), "ContResume.throw_arg")?;
                    }
                }
                super::ir::ContResumeKind::ResumeThrowRef => {
                    if av.len() != 1 {
                        return Err(format!(
                            "verify_ir fn {} bb{bi}: ContResume ResumeThrowRef arg count {} != 1",
                            ir.func_index,
                            av.len()
                        ));
                    }
                    expect_ty(ir, bi, av[0], Ty::I64, "ContResume.exn_ref")?;
                }
            }
        }
        Op::ContReadResult { word_off, ty, .. } => {
            expect_res(ir, bi, res, ty, "ContReadResult")?;
            if word_off == 0 {
                return Err(format!(
                    "verify_ir fn {} bb{bi}: ContReadResult word_off 0 is reserved for ret_rsp",
                    ir.func_index
                ));
            }
        }
        Op::Trap(_) => expect_no_res(ir, bi, res, "Trap")?,
    }
    Ok(())
}

fn verify_call_sig(
    ir: &IrFunc,
    bi: usize,
    params: &[ValType],
    results: &[ValType],
    args: ValRange,
    rets: ValRange,
    ctx: &str,
) -> Result<(), String> {
    let av = ir.pool_slice(args);
    if av.len() != params.len() {
        return Err(format!(
            "verify_ir fn {} bb{bi}: {ctx} arg count {} != {}",
            ir.func_index,
            av.len(),
            params.len()
        ));
    }
    for (&v, &pt) in av.iter().zip(params) {
        expect_ty(ir, bi, v, Ty::from_val(pt), ctx)?;
    }
    let rv = ir.pool_slice(rets);
    if rv.len() != results.len() {
        return Err(format!(
            "verify_ir fn {} bb{bi}: {ctx} ret count {} != {}",
            ir.func_index,
            rv.len(),
            results.len()
        ));
    }
    for (&v, &rt) in rv.iter().zip(results) {
        expect_ty(ir, bi, v, Ty::from_val(rt), ctx)?;
    }
    Ok(())
}

fn spill_width(ty: Ty) -> i32 {
    if ty == Ty::V128 { 16 } else { 8 }
}

/// Verifies register/spill/remat validity, callee-save tracking, frame alignment & sizing,
/// physical register & spill-slot disjointness across all live sets, clobber safety across
/// calls/helpers/div/shifts, and distinct edge-copy destinations.
#[allow(dead_code)]
pub fn verify_alloc(ir: &IrFunc, alloc: &AllocResult) -> Result<(), String> {
    verify_alloc_with_config(ir, alloc, AllocConfig::default())
}

pub fn verify_alloc_with_config(
    ir: &IrFunc,
    alloc: &AllocResult,
    cfg: AllocConfig,
) -> Result<(), String> {
    let n_vals = ir.val_tys.len();
    let n_blocks = ir.blocks.len();
    if alloc.locs.len() != n_vals {
        return Err(format!(
            "verify_alloc fn {}: locs.len() ({}) != val_tys.len() ({n_vals})",
            ir.func_index,
            alloc.locs.len()
        ));
    }
    if alloc.block_order.is_empty() || alloc.block_order[0] != 0 {
        return Err(format!(
            "verify_alloc fn {}: block_order must start with bb0",
            ir.func_index
        ));
    }
    if alloc.frame_size < 0 || alloc.frame_size > MAX_FRAME_BYTES {
        return Err(format!(
            "verify_alloc fn {}: invalid frame_size {}",
            ir.func_index, alloc.frame_size
        ));
    }
    let mut seen_blocks = HashSet::with_capacity(alloc.block_order.len());
    for &b in &alloc.block_order {
        if (b as usize) >= n_blocks || !seen_blocks.insert(b) {
            return Err(format!(
                "verify_alloc fn {}: invalid/duplicate block bb{b} in block_order",
                ir.func_index
            ));
        }
    }
    let mut used_callee_set = HashSet::new();
    for &g in &alloc.used_callee_gp {
        if !cfg.is_callee_saved_gp(g) || !used_callee_set.insert(g) {
            return Err(format!(
                "verify_alloc fn {}: invalid used_callee_gp {g:?}",
                ir.func_index
            ));
        }
    }
    let cached_host_ro_regs: &[_] = if alloc.cached_host_ro.is_some() {
        &[super::regalloc::HOST_RO_BASE, super::regalloc::HOST_RO_LEN]
    } else {
        &[]
    };
    if cached_host_ro_regs
        .iter()
        .any(|g| !used_callee_set.contains(g))
    {
        return Err(format!(
            "verify_alloc fn {}: missing host memory cache register saves",
            ir.func_index
        ));
    }
    let mut used_callee_xmm_set = HashSet::new();
    for &x in &alloc.used_callee_xmm {
        if !XMM_CALLEE_SAVED.contains(&x) || !used_callee_xmm_set.insert(x) {
            return Err(format!(
                "verify_alloc fn {}: invalid used_callee_xmm {x:?}",
                ir.func_index
            ));
        }
    }

    let spill_base = (alloc.ret_buf_off + alloc.ret_buf_bytes + 15) & !15;
    let saved_xmm_bytes = (alloc.used_callee_xmm.len() as i32) * 16;
    if !alloc.used_callee_xmm.is_empty()
        && (alloc.saved_xmm_base < spill_base
            || (alloc.saved_xmm_base & 15) != 0
            || alloc.saved_xmm_base + saved_xmm_bytes
                > alloc.saved_ret_ptr_off.unwrap_or(alloc.frame_size))
    {
        return Err(format!(
            "verify_alloc fn {}: invalid saved_xmm_base {} (len={}, spill_base={}, frame={})",
            ir.func_index,
            alloc.saved_xmm_base,
            alloc.used_callee_xmm.len(),
            spill_base,
            alloc.frame_size
        ));
    }
    let spill_limit = if !alloc.used_callee_xmm.is_empty() {
        alloc.saved_xmm_base
    } else {
        alloc.saved_ret_ptr_off.unwrap_or(alloc.frame_size)
    };
    let self_ret_layout = layout_rets(&ir.result_tys)?;
    if self_ret_layout.stack_bytes > 0 {
        let Some(off) = alloc.saved_ret_ptr_off else {
            return Err(format!(
                "verify_alloc fn {}: missing saved_ret_ptr_off for overflow returns",
                ir.func_index
            ));
        };
        let min_ret_ptr_off = if !alloc.used_callee_xmm.is_empty() {
            alloc.saved_xmm_base + saved_xmm_bytes
        } else {
            spill_base
        };
        if off < min_ret_ptr_off || off + 8 > alloc.frame_size || (off & 7) != 0 {
            return Err(format!(
                "verify_alloc fn {}: invalid saved_ret_ptr_off {off} (min={min_ret_ptr_off}, frame={})",
                ir.func_index, alloc.frame_size
            ));
        }
    }
    if let Some(r15_off) = alloc.store_saved_r15_off {
        let min_r15_off = if let Some(rp) = alloc.saved_ret_ptr_off {
            rp + 8
        } else if !alloc.used_callee_xmm.is_empty() {
            alloc.saved_xmm_base + saved_xmm_bytes
        } else {
            spill_base
        };
        if r15_off < min_r15_off || r15_off + 8 > alloc.frame_size || (r15_off & 7) != 0 {
            return Err(format!(
                "verify_alloc fn {}: invalid store_saved_r15_off {r15_off} (min={min_r15_off}, frame={})",
                ir.func_index, alloc.frame_size
            ));
        }
    }

    // Check every block reachable from bb0 is present in block_order and build succs.
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); n_blocks];
    let mut block_to_ord: Vec<u32> = vec![u32::MAX; n_blocks];
    for (oi, &b) in alloc.block_order.iter().enumerate() {
        block_to_ord[b as usize] = oi as u32;
    }
    for &b in &alloc.block_order {
        let bb = &ir.blocks[b as usize];
        bb.term.for_each_succ(&ir.br_tables, |s| {
            if !succs[b as usize].contains(&(s.0 as usize)) {
                succs[b as usize].push(s.0 as usize);
            }
        });
        for &s in &succs[b as usize] {
            if block_to_ord[s] == u32::MAX {
                return Err(format!(
                    "verify_alloc fn {}: reachable block bb{s} missing from block_order",
                    ir.func_index
                ));
            }
        }
    }

    // Collect defined values across reachable blocks and check their location validity.
    let mut defined_in_reach = vec![false; n_vals];
    let mut expected_remat: Vec<Option<RematConst>> = vec![None; n_vals];
    let mut expected_remat_addr: Vec<Option<(Val, i32, bool)>> = vec![None; n_vals];
    let mut has_any_clobber_or_call = false;
    let self_param_tys: Vec<Ty> = ir
        .params
        .iter()
        .map(|&pv| ir.val_tys[pv.0 as usize])
        .collect();
    let self_param_stack_bytes = layout_args(&self_param_tys)?.stack_bytes;
    for &b in &alloc.block_order {
        let bb = &ir.blocks[b as usize];
        for &p in &bb.params {
            defined_in_reach[p.0 as usize] = true;
        }
        for inst in &bb.insts {
            if let Some(r) = inst.res {
                defined_in_reach[r.0 as usize] = true;
                expected_remat[r.0 as usize] = match inst.op {
                    Op::ConstI32(c) => Some(RematConst::I32(c)),
                    Op::ConstI64(c) => Some(RematConst::I64(c)),
                    Op::ConstF32(b) => Some(RematConst::F32(b)),
                    Op::ConstF64(b) => Some(RematConst::F64(b)),
                    Op::GcNull | Op::ExternNull => Some(RematConst::I64(0)),
                    Op::GcConstI31(enc) => Some(RematConst::I64(i64::from(enc))),
                    Op::ExternConstI31(enc) => Some(RematConst::I64(
                        (super::module::GC_EXT_I31_TAG_HI | u64::from(enc)) as i64,
                    )),
                    _ => None,
                };
                expected_remat_addr[r.0 as usize] = match inst.op {
                    Op::I32BinImm(IntBinOp::Add, base, disp) if disp != 0 => {
                        Some((base, disp, false))
                    }
                    Op::I64BinImm(IntBinOp::Add, base, disp) if disp != 0 => {
                        Some((base, disp, true))
                    }
                    _ => None,
                };
            }
            match inst.op {
                Op::Call { args, rets, .. } | Op::CallIndirect { args, rets, .. } => {
                    has_any_clobber_or_call = true;
                    let arg_tys: Vec<Ty> = ir
                        .pool_slice(args)
                        .iter()
                        .map(|&v| ir.val_tys[v.0 as usize])
                        .collect();
                    let arg_layout = layout_args(&arg_tys)?;
                    if arg_layout.stack_bytes > alloc.outgoing_arg_bytes {
                        return Err(format!(
                            "verify_alloc fn {}: outgoing_arg_bytes ({}) < needed ({})",
                            ir.func_index, alloc.outgoing_arg_bytes, arg_layout.stack_bytes
                        ));
                    }
                    let ret_tys: Vec<Ty> = ir
                        .pool_slice(rets)
                        .iter()
                        .map(|&v| ir.val_tys[v.0 as usize])
                        .collect();
                    let ret_layout = layout_rets(&ret_tys)?;
                    if ret_layout.stack_bytes > alloc.ret_buf_bytes {
                        return Err(format!(
                            "verify_alloc fn {}: ret_buf_bytes ({}) < needed ({})",
                            ir.func_index, alloc.ret_buf_bytes, ret_layout.stack_bytes
                        ));
                    }
                    for &rv in ir.pool_slice(rets) {
                        defined_in_reach[rv.0 as usize] = true;
                    }
                }
                Op::MemCopy { .. }
                | Op::MemCopyIdx { .. }
                | Op::MemFill { .. }
                | Op::MemFillIdx { .. }
                | Op::MemGrow(_)
                | Op::MemGrowIdx { .. }
                | Op::MemInit { .. }
                | Op::TableInit { .. }
                | Op::TableCopy { .. }
                | Op::TableGrow { .. }
                | Op::TableFill { .. }
                | Op::Trunc(_, _)
                | Op::StructNew { .. }
                | Op::StructNewDefault { .. }
                | Op::StructNewDesc { .. }
                | Op::StructNewDefaultDesc { .. }
                | Op::ArrayNew { .. }
                | Op::ArrayNewDefault { .. }
                | Op::ArrayNewFixed { .. }
                | Op::ArrayNewData { .. }
                | Op::ArrayNewElem { .. }
                | Op::ArrayFill { .. }
                | Op::ArrayCopy { .. }
                | Op::ArrayInitData { .. }
                | Op::ArrayInitElem { .. }
                | Op::AnyConvertExtern(_)
                | Op::AtomicWait { .. }
                | Op::AtomicNotify { .. }
                | Op::ContNew { .. }
                | Op::ContBind { .. }
                | Op::ContSuspend { .. }
                | Op::ContSwitch { .. }
                | Op::ContResume { .. } => {
                    has_any_clobber_or_call = true;
                }
                Op::ExnAlloc { .. } if cfg.is_store => {
                    has_any_clobber_or_call = true;
                }
                _ => {}
            }
        }
        match bb.term {
            Term::CallCatch { args, ok_bb, .. } | Term::CallIndirectCatch { args, ok_bb, .. } => {
                has_any_clobber_or_call = true;
                let arg_tys: Vec<Ty> = ir
                    .pool_slice(args)
                    .iter()
                    .map(|&v| ir.val_tys[v.0 as usize])
                    .collect();
                let arg_layout = layout_args(&arg_tys)?;
                if arg_layout.stack_bytes > alloc.outgoing_arg_bytes {
                    return Err(format!(
                        "verify_alloc fn {}: outgoing_arg_bytes ({}) < CallCatch needed ({})",
                        ir.func_index, alloc.outgoing_arg_bytes, arg_layout.stack_bytes
                    ));
                }
                let ret_tys: Vec<Ty> = ir.blocks[ok_bb.0 as usize]
                    .params
                    .iter()
                    .map(|&v| ir.val_tys[v.0 as usize])
                    .collect();
                let ret_layout = layout_rets(&ret_tys)?;
                if ret_layout.stack_bytes > alloc.ret_buf_bytes {
                    return Err(format!(
                        "verify_alloc fn {}: ret_buf_bytes ({}) < CallCatch needed ({})",
                        ir.func_index, alloc.ret_buf_bytes, ret_layout.stack_bytes
                    ));
                }
            }
            Term::ReturnCall { args, .. } | Term::ReturnCallIndirect { args, .. } => {
                let arg_tys: Vec<Ty> = ir
                    .pool_slice(args)
                    .iter()
                    .map(|&v| ir.val_tys[v.0 as usize])
                    .collect();
                let arg_layout = layout_args(&arg_tys)?;
                let falls_back_to_call =
                    !cfg.is_store && arg_layout.stack_bytes > self_param_stack_bytes;
                has_any_clobber_or_call |= falls_back_to_call;
                if (cfg.is_store || falls_back_to_call)
                    && arg_layout.stack_bytes > alloc.outgoing_arg_bytes
                {
                    return Err(format!(
                        "verify_alloc fn {}: outgoing_arg_bytes ({}) < tail-call arguments ({})",
                        ir.func_index, alloc.outgoing_arg_bytes, arg_layout.stack_bytes
                    ));
                }
            }
            _ => {}
        }
    }
    if has_any_clobber_or_call {
        let pushes = (1 + alloc.used_callee_gp.len() as i32) * 8;
        if ((pushes + alloc.frame_size) & 15) != 0 {
            return Err(format!(
                "verify_alloc fn {}: misaligned stack frame (pushes={pushes}, frame_size={})",
                ir.func_index, alloc.frame_size
            ));
        }
    }

    for (vi, &is_def) in defined_in_reach.iter().enumerate() {
        if !is_def {
            continue;
        }
        let ty = ir.val_tys[vi];
        match alloc.locs[vi] {
            Loc::Gp(g) => {
                if ty.is_fp() {
                    return Err(format!(
                        "verify_alloc fn {}: FP value v{vi} ({ty:?}) in GP {g:?}",
                        ir.func_index
                    ));
                }
                if !cfg.is_alloc_gp(g) || cached_host_ro_regs.contains(&g) {
                    return Err(format!(
                        "verify_alloc fn {}: value v{vi} in non-allocatable GP {g:?}",
                        ir.func_index
                    ));
                }
                if cfg.is_callee_saved_gp(g) && !used_callee_set.contains(&g) {
                    return Err(format!(
                        "verify_alloc fn {}: callee-saved {g:?} used without saving",
                        ir.func_index
                    ));
                }
            }
            Loc::Xmm(x) => {
                if !ty.is_fp() {
                    return Err(format!(
                        "verify_alloc fn {}: GP value v{vi} ({ty:?}) in XMM {x:?}",
                        ir.func_index
                    ));
                }
                if !cfg.is_alloc_xmm(x) {
                    return Err(format!(
                        "verify_alloc fn {}: value v{vi} in non-allocatable XMM {x:?}",
                        ir.func_index
                    ));
                }
                if XMM_CALLEE_SAVED.contains(&x) && !used_callee_xmm_set.contains(&x) {
                    return Err(format!(
                        "verify_alloc fn {}: callee-saved {x:?} used without saving",
                        ir.func_index
                    ));
                }
            }
            Loc::Spill(off) => {
                let w = spill_width(ty);
                let align_mask = w - 1;
                if off < spill_base || off + w > spill_limit || (off & align_mask) != 0 {
                    return Err(format!(
                        "verify_alloc fn {}: invalid spill Loc::Spill({off}) for v{vi} ({ty:?}, width {w}, range {spill_base}..{spill_limit})",
                        ir.func_index
                    ));
                }
            }
            Loc::Remat(rc) => {
                if expected_remat[vi] != Some(rc) {
                    return Err(format!(
                        "verify_alloc fn {}: invalid Loc::Remat({rc:?}) for v{vi} (expected {:?})",
                        ir.func_index, expected_remat[vi]
                    ));
                }
            }
            Loc::RematAddr {
                base_val,
                base_reg,
                disp,
                is64,
            } => {
                if expected_remat_addr[vi] != Some((base_val, disp, is64)) {
                    return Err(format!(
                        "verify_alloc fn {}: invalid Loc::RematAddr for v{vi} (expected {:?})",
                        ir.func_index, expected_remat_addr[vi]
                    ));
                }
                if (base_val.0 as usize) >= n_vals
                    || alloc.locs[base_val.0 as usize] != Loc::Gp(base_reg)
                {
                    return Err(format!(
                        "verify_alloc fn {}: Loc::RematAddr base v{} is not in {base_reg:?}",
                        ir.func_index, base_val.0
                    ));
                }
            }
        }
    }

    // Independently compute exact live-in/live-out sets (over ALL values) on reachable blocks
    // using compact word bitsets for normal functions and a sparse sorted-Vec worklist for giant
    // functions (> 16 MiB dense bitset).
    let n_ord = alloc.block_order.len();
    let words = n_vals.div_ceil(64);
    let bitset_len = n_ord.saturating_mul(words);
    let use_sparse = bitset_len.saturating_mul(32) > 16 << 20;
    let mut live_out: Vec<u64> = Vec::new();
    let mut sparse_live_out: Vec<Vec<u32>> = Vec::new();
    if use_sparse {
        let mut s_use: Vec<Vec<u32>> = vec![Vec::new(); n_ord];
        let mut s_def: Vec<Vec<u32>> = vec![Vec::new(); n_ord];
        let mut d_st = vec![0u32; n_vals];
        let mut u_st = vec![0u32; n_vals];
        let mut st = 0u32;
        for (oi, &b) in alloc.block_order.iter().enumerate() {
            st = st.wrapping_add(1);
            if st == 0 {
                d_st.fill(0);
                u_st.fill(0);
                st = 1;
            }
            let bb = &ir.blocks[b as usize];
            for &p in &bb.params {
                let v = p.0 as usize;
                if d_st[v] != st {
                    d_st[v] = st;
                    s_def[oi].push(p.0);
                }
            }
            for inst in &bb.insts {
                inst.op.for_each_use(&ir.val_pool, |val| {
                    let v = val.0 as usize;
                    if d_st[v] != st && u_st[v] != st {
                        u_st[v] = st;
                        s_use[oi].push(val.0);
                    }
                });
                if let Some(r) = inst.res {
                    let v = r.0 as usize;
                    if d_st[v] != st {
                        d_st[v] = st;
                        s_def[oi].push(r.0);
                    }
                }
                match inst.op {
                    Op::Call { rets, .. } | Op::CallIndirect { rets, .. } => {
                        for &rv in ir.pool_slice(rets) {
                            let v = rv.0 as usize;
                            if d_st[v] != st {
                                d_st[v] = st;
                                s_def[oi].push(rv.0);
                            }
                        }
                    }
                    _ => {}
                }
            }
            bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |val| {
                let v = val.0 as usize;
                if d_st[v] != st && u_st[v] != st {
                    u_st[v] = st;
                    s_use[oi].push(val.0);
                }
            });
            super::sort::sort_u32(&mut s_use[oi]);
            super::sort::sort_u32(&mut s_def[oi]);
        }
        let mut preds: Vec<Vec<u32>> = vec![Vec::new(); n_ord];
        for (oi, &b) in alloc.block_order.iter().enumerate() {
            for &s in &succs[b as usize] {
                let soi = block_to_ord[s] as usize;
                preds[soi].push(oi as u32);
            }
        }
        let mut s_live_in: Vec<Vec<u32>> = vec![Vec::new(); n_ord];
        sparse_live_out = vec![Vec::new(); n_ord];
        let mut wl: std::collections::VecDeque<u32> = (0..n_ord as u32).rev().collect();
        let mut in_wl = vec![true; n_ord];
        let mut tmp_out: Vec<u32> = Vec::new();
        let mut tmp_in: Vec<u32> = Vec::new();
        let mut tmp_m: Vec<u32> = Vec::new();
        while let Some(oi_u32) = wl.pop_front() {
            let oi = oi_u32 as usize;
            in_wl[oi] = false;
            let bi = alloc.block_order[oi] as usize;
            tmp_out.clear();
            for &s in &succs[bi] {
                let sin = &s_live_in[block_to_ord[s] as usize];
                if sin.is_empty() {
                    continue;
                }
                if tmp_out.is_empty() {
                    tmp_out.extend_from_slice(sin);
                } else {
                    tmp_m.clear();
                    let (mut a, mut b) = (0usize, 0usize);
                    while a < tmp_out.len() && b < sin.len() {
                        match tmp_out[a].cmp(&sin[b]) {
                            std::cmp::Ordering::Less => {
                                tmp_m.push(tmp_out[a]);
                                a += 1;
                            }
                            std::cmp::Ordering::Greater => {
                                tmp_m.push(sin[b]);
                                b += 1;
                            }
                            std::cmp::Ordering::Equal => {
                                tmp_m.push(tmp_out[a]);
                                a += 1;
                                b += 1;
                            }
                        }
                    }
                    tmp_m.extend_from_slice(&tmp_out[a..]);
                    tmp_m.extend_from_slice(&sin[b..]);
                    std::mem::swap(&mut tmp_out, &mut tmp_m);
                }
            }
            tmp_in.clear();
            let u = &s_use[oi];
            let d = &s_def[oi];
            let (mut iu, mut io, mut id) = (0usize, 0usize, 0usize);
            while iu < u.len() || io < tmp_out.len() {
                while io < tmp_out.len() {
                    while id < d.len() && d[id] < tmp_out[io] {
                        id += 1;
                    }
                    if id < d.len() && d[id] == tmp_out[io] {
                        io += 1;
                    } else {
                        break;
                    }
                }
                match (u.get(iu).copied(), tmp_out.get(io).copied()) {
                    (Some(uv), Some(ov)) => match uv.cmp(&ov) {
                        std::cmp::Ordering::Less => {
                            tmp_in.push(uv);
                            iu += 1;
                        }
                        std::cmp::Ordering::Greater => {
                            tmp_in.push(ov);
                            io += 1;
                        }
                        std::cmp::Ordering::Equal => {
                            tmp_in.push(uv);
                            iu += 1;
                            io += 1;
                        }
                    },
                    (Some(uv), None) => {
                        tmp_in.push(uv);
                        iu += 1;
                    }
                    (None, Some(ov)) => {
                        tmp_in.push(ov);
                        io += 1;
                    }
                    (None, None) => break,
                }
            }
            if tmp_out != sparse_live_out[oi] {
                sparse_live_out[oi].clear();
                sparse_live_out[oi].extend_from_slice(&tmp_out);
            }
            if tmp_in != s_live_in[oi] {
                s_live_in[oi].clear();
                s_live_in[oi].extend_from_slice(&tmp_in);
                for &p in &preds[oi] {
                    if !in_wl[p as usize] {
                        in_wl[p as usize] = true;
                        wl.push_back(p);
                    }
                }
            }
        }
    } else {
        let mut blk_use = vec![0u64; bitset_len];
        let mut blk_def = vec![0u64; bitset_len];
        for (oi, &b) in alloc.block_order.iter().enumerate() {
            let bb = &ir.blocks[b as usize];
            let base = oi * words;
            for &p in &bb.params {
                let v = p.0 as usize;
                blk_def[base + (v >> 6)] |= 1u64 << (v & 63);
            }
            for inst in &bb.insts {
                inst.op.for_each_use(&ir.val_pool, |val| {
                    let v = val.0 as usize;
                    let w = v >> 6;
                    let bit = 1u64 << (v & 63);
                    if (blk_def[base + w] & bit) == 0 {
                        blk_use[base + w] |= bit;
                    }
                });
                if let Some(r) = inst.res {
                    let v = r.0 as usize;
                    blk_def[base + (v >> 6)] |= 1u64 << (v & 63);
                }
                match inst.op {
                    Op::Call { rets, .. } | Op::CallIndirect { rets, .. } => {
                        for &rv in ir.pool_slice(rets) {
                            let v = rv.0 as usize;
                            blk_def[base + (v >> 6)] |= 1u64 << (v & 63);
                        }
                    }
                    _ => {}
                }
            }
            bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |val| {
                let v = val.0 as usize;
                let w = v >> 6;
                let bit = 1u64 << (v & 63);
                if (blk_def[base + w] & bit) == 0 {
                    blk_use[base + w] |= bit;
                }
            });
        }

        let mut live_in = vec![0u64; bitset_len];
        live_out = vec![0u64; bitset_len];
        let mut changed = true;
        while changed {
            changed = false;
            for oi in (0..n_ord).rev() {
                let bi = alloc.block_order[oi] as usize;
                let base = oi * words;
                for w in 0..words {
                    let mut out_w = 0u64;
                    for &s in &succs[bi] {
                        let soi = block_to_ord[s] as usize;
                        out_w |= live_in[soi * words + w];
                    }
                    let in_w = blk_use[base + w] | (out_w & !blk_def[base + w]);
                    if out_w != live_out[base + w] || in_w != live_in[base + w] {
                        live_out[base + w] = out_w;
                        live_in[base + w] = in_w;
                        changed = true;
                    }
                }
            }
        }
    }

    // Incremental O(1)-per-value physical register and spill-slot disjointness tracker.
    let n_spill_slots = if spill_limit > spill_base {
        ((spill_limit - spill_base) / 8) as usize
    } else {
        0
    };
    struct LiveTracker {
        is_live_stamp: Vec<u32>,
        stamp: u32,
        gp_owner: [Option<u32>; 16],
        gp_mask: u16,
        remat_gp_refs: [u32; 16],
        remat_gp_base: [Option<u32>; 16],
        remat_gp_mask: u16,
        xmm_owner: [Option<u32>; 32],
        xmm_mask: u32,
        spill_owner: Vec<Option<u32>>,
        dirty_spills: Vec<usize>,
        spill_base: i32,
        spill_limit: i32,
        func_index: usize,
    }
    impl LiveTracker {
        #[allow(clippy::too_many_arguments)]
        fn check_gc_safepoint(
            &self,
            ir: &IrFunc,
            alloc: &AllocResult,
            cfg: AllocConfig,
            expected_remat: &[Option<RematConst>],
            bb: u32,
            inst_idx: u32,
            allow_all_regs: bool,
            allow_callee_regs: bool,
        ) -> Result<(), String> {
            let Some(plan) = alloc.safepoint_for(bb, inst_idx) else {
                return Err(format!(
                    "verify_alloc fn {} bb{bb} inst {inst_idx}: missing GC SafepointPlan",
                    self.func_index
                ));
            };
            let mut exp_gc_regs: Vec<super::asm::Gp> = Vec::new();
            let mut exp_ext_regs: Vec<super::asm::Gp> = Vec::new();
            for gid in 0..16 {
                if let Some(vi) = self.gp_owner[gid]
                    && ir.val_ref_kind(Val(vi)).is_traced()
                    && expected_remat[vi as usize].is_none()
                {
                    if let Loc::Gp(g) = alloc.locs[vi as usize]
                        && (allow_all_regs || (allow_callee_regs && cfg.is_callee_saved_gp(g)))
                    {
                        match ir.val_ref_kind(Val(vi)) {
                            ValRefKind::GcRef => exp_gc_regs.push(g),
                            ValRefKind::ExternRef => exp_ext_regs.push(g),
                            ValRefKind::None => {}
                        }
                    } else {
                        return Err(format!(
                            "verify_alloc fn {} bb{bb} inst {inst_idx}: live traced v{vi} in GP id {gid} at GC safepoint",
                            self.func_index
                        ));
                    }
                }
                if self.remat_gp_refs[gid] > 0
                    && let Some(vi) = self.remat_gp_base[gid]
                    && ir.val_ref_kind(Val(vi)).is_traced()
                    && expected_remat[vi as usize].is_none()
                {
                    return Err(format!(
                        "verify_alloc fn {} bb{bb} inst {inst_idx}: live traced v{vi} in RematAddr GP id {gid} at GC safepoint",
                        self.func_index
                    ));
                }
            }
            super::sort::sort_gp(&mut exp_gc_regs);
            exp_gc_regs.dedup();
            super::sort::sort_gp(&mut exp_ext_regs);
            exp_ext_regs.dedup();
            // Collect exact expected spilled GC / Extern root offsets from live spill slots.
            let mut exp_gc: Vec<i32> = Vec::new();
            let mut exp_ext: Vec<i32> = Vec::new();
            for &s in &self.dirty_spills {
                if let Some(vi) = self.spill_owner[s] {
                    if expected_remat[vi as usize].is_some() {
                        continue;
                    }
                    let off = self.spill_base + (s as i32) * 8;
                    match ir.val_ref_kind(Val(vi)) {
                        ValRefKind::GcRef => exp_gc.push(off),
                        ValRefKind::ExternRef => exp_ext.push(off),
                        ValRefKind::None => {}
                    }
                }
            }
            super::sort::sort_i32(&mut exp_gc);
            exp_gc.dedup();
            super::sort::sort_i32(&mut exp_ext);
            exp_ext.dedup();
            if plan.gc_slots != exp_gc
                || plan.ext_slots != exp_ext
                || plan.gc_regs != exp_gc_regs
                || plan.ext_regs != exp_ext_regs
            {
                return Err(format!(
                    "verify_alloc fn {} bb{bb} inst {inst_idx}: SafepointPlan mismatch: got gc={:?} ext={:?} gc_regs={:?} ext_regs={:?}, expected gc={:?} ext={:?} gc_regs={:?} ext_regs={:?}",
                    self.func_index,
                    plan.gc_slots,
                    plan.ext_slots,
                    plan.gc_regs,
                    plan.ext_regs,
                    exp_gc,
                    exp_ext,
                    exp_gc_regs,
                    exp_ext_regs
                ));
            }
            Ok(())
        }
        fn reset(&mut self) {
            self.stamp = self.stamp.wrapping_add(1);
            if self.stamp == 0 {
                self.is_live_stamp.fill(0);
                self.stamp = 1;
            }
            self.gp_owner = [None; 16];
            self.gp_mask = 0;
            self.remat_gp_refs = [0; 16];
            self.remat_gp_base = [None; 16];
            self.remat_gp_mask = 0;
            self.xmm_owner = [None; 32];
            self.xmm_mask = 0;
            for s in self.dirty_spills.drain(..) {
                self.spill_owner[s] = None;
            }
        }
        #[inline]
        fn insert(
            &mut self,
            vi: u32,
            ir: &IrFunc,
            alloc: &AllocResult,
            bb: u32,
            where_tag: &str,
            inst_idx: Option<usize>,
        ) -> Result<(), String> {
            let idx = vi as usize;
            if self.is_live_stamp[idx] == self.stamp {
                return Ok(());
            }
            self.is_live_stamp[idx] = self.stamp;
            match alloc.locs[idx] {
                Loc::Gp(g) => {
                    let gid = g.id() as usize;
                    if let Some(other) = self.gp_owner[gid] {
                        return Err(match inst_idx {
                            Some(ii) => format!(
                                "verify_alloc fn {} (bb{bb} inst {ii} {where_tag}): live values v{other} and v{vi} share GP {g:?}",
                                self.func_index
                            ),
                            None => format!(
                                "verify_alloc fn {} (bb{bb} {where_tag}): live values v{other} and v{vi} share GP {g:?}",
                                self.func_index
                            ),
                        });
                    }
                    if self.remat_gp_refs[gid] > 0 && self.remat_gp_base[gid] != Some(vi) {
                        return Err(format!(
                            "verify_alloc fn {} (bb{bb} {where_tag}): GP {g:?} overwritten by v{vi} while pinned by RematAddr base {:?}",
                            self.func_index, self.remat_gp_base[gid]
                        ));
                    }
                    self.gp_owner[gid] = Some(vi);
                    self.gp_mask |= 1u16 << gid;
                }
                Loc::Xmm(x) => {
                    let xid = x.id() as usize;
                    if let Some(other) = self.xmm_owner[xid] {
                        return Err(match inst_idx {
                            Some(ii) => format!(
                                "verify_alloc fn {} (bb{bb} inst {ii} {where_tag}): live values v{other} and v{vi} share XMM {x:?}",
                                self.func_index
                            ),
                            None => format!(
                                "verify_alloc fn {} (bb{bb} {where_tag}): live values v{other} and v{vi} share XMM {x:?}",
                                self.func_index
                            ),
                        });
                    }
                    self.xmm_owner[xid] = Some(vi);
                    self.xmm_mask |= 1u32 << xid;
                }
                Loc::Spill(off) => {
                    let w = spill_width(ir.val_tys[idx]);
                    if off < self.spill_base || off + w > self.spill_limit || (off & (w - 1)) != 0 {
                        return Err(format!(
                            "verify_alloc fn {}: invalid spill Loc::Spill({off}) for v{vi}",
                            self.func_index
                        ));
                    }
                    let slot = ((off - self.spill_base) / 8) as usize;
                    let count = (w / 8) as usize;
                    for s in slot..slot + count {
                        if let Some(other) = self.spill_owner[s] {
                            return Err(match inst_idx {
                                Some(ii) => format!(
                                    "verify_alloc fn {} (bb{bb} inst {ii} {where_tag}): live values v{other} and v{vi} have overlapping spill slots",
                                    self.func_index
                                ),
                                None => format!(
                                    "verify_alloc fn {} (bb{bb} {where_tag}): live values v{other} and v{vi} have overlapping spill slots",
                                    self.func_index
                                ),
                            });
                        }
                        self.spill_owner[s] = Some(vi);
                        self.dirty_spills.push(s);
                    }
                }
                Loc::Remat(_) => {}
                Loc::RematAddr {
                    base_val, base_reg, ..
                } => {
                    let gid = base_reg.id() as usize;
                    if let Some(other) = self.gp_owner[gid]
                        && other != base_val.0
                    {
                        return Err(format!(
                            "verify_alloc fn {} (bb{bb} {where_tag}): RematAddr v{vi} base {base_reg:?} (v{}) conflicts with live v{other}",
                            self.func_index, base_val.0
                        ));
                    }
                    if self.remat_gp_refs[gid] > 0 && self.remat_gp_base[gid] != Some(base_val.0) {
                        return Err(format!(
                            "verify_alloc fn {} (bb{bb} {where_tag}): RematAddr v{vi} base v{} conflicts with existing base {:?}",
                            self.func_index, base_val.0, self.remat_gp_base[gid]
                        ));
                    }
                    self.remat_gp_refs[gid] += 1;
                    self.remat_gp_base[gid] = Some(base_val.0);
                    self.remat_gp_mask |= 1u16 << gid;
                }
            }
            Ok(())
        }
        #[inline]
        fn remove(&mut self, vi: u32, ir: &IrFunc, alloc: &AllocResult) {
            let idx = vi as usize;
            if self.is_live_stamp[idx] != self.stamp {
                return;
            }
            self.is_live_stamp[idx] = 0;
            match alloc.locs[idx] {
                Loc::Gp(g) => {
                    let gid = g.id() as usize;
                    self.gp_owner[gid] = None;
                    self.gp_mask &= !(1u16 << gid);
                }
                Loc::Xmm(x) => {
                    let xid = x.id() as usize;
                    self.xmm_owner[xid] = None;
                    self.xmm_mask &= !(1u32 << xid);
                }
                Loc::Spill(off) => {
                    let w = spill_width(ir.val_tys[idx]);
                    let slot = ((off - self.spill_base) / 8) as usize;
                    let count = (w / 8) as usize;
                    for s in slot..slot + count {
                        self.spill_owner[s] = None;
                    }
                }
                Loc::Remat(_) => {}
                Loc::RematAddr { base_reg, .. } => {
                    let gid = base_reg.id() as usize;
                    self.remat_gp_refs[gid] = self.remat_gp_refs[gid].saturating_sub(1);
                    if self.remat_gp_refs[gid] == 0 {
                        self.remat_gp_base[gid] = None;
                        self.remat_gp_mask &= !(1u16 << gid);
                    }
                }
            }
        }
    }

    let mut tracker = LiveTracker {
        is_live_stamp: vec![0u32; n_vals],
        stamp: 0,
        gp_owner: [None; 16],
        gp_mask: 0,
        remat_gp_refs: [0; 16],
        remat_gp_base: [None; 16],
        remat_gp_mask: 0,
        xmm_owner: [None; 32],
        xmm_mask: 0,
        spill_owner: vec![None; n_spill_slots],
        dirty_spills: Vec::new(),
        spill_base,
        spill_limit,
        func_index: ir.func_index,
    };

    // Verify safepoints list ordering and emptiness for non-GC functions.
    if !ir.uses_gc && !alloc.safepoints.is_empty() {
        return Err(format!(
            "verify_alloc fn {}: non-GC function has {} safepoints",
            ir.func_index,
            alloc.safepoints.len()
        ));
    }
    if alloc
        .safepoints
        .windows(2)
        .any(|w| (w[0].block_id, w[0].inst_idx) >= (w[1].block_id, w[1].inst_idx))
    {
        return Err(format!(
            "verify_alloc fn {}: safepoints not strictly sorted by (block_id, inst_idx)",
            ir.func_index
        ));
    }
    let mut expected_safepoint_count: usize = 0;

    // Walk backward through each block verifying disjointness and clobber safety at every point.
    let mut defs: Vec<u32> = Vec::with_capacity(8);
    for (oi, &b) in alloc.block_order.iter().enumerate() {
        let bb = &ir.blocks[b as usize];
        // Verify all params of this block occupy distinct physical locations (for parallel edge moves).
        if bb.params.len() > 1 {
            tracker.reset();
            for &p in &bb.params {
                tracker.insert(p.0, ir, alloc, b, "params", None)?;
            }
        }
        tracker.reset();
        if use_sparse {
            for &vi in &sparse_live_out[oi] {
                tracker.insert(vi, ir, alloc, b, "live_out", None)?;
            }
        } else {
            let base = oi * words;
            for w in 0..words {
                let mut bits = live_out[base + w];
                while bits != 0 {
                    let tz = bits.trailing_zeros() as usize;
                    let vi = ((w << 6) + tz) as u32;
                    tracker.insert(vi, ir, alloc, b, "live_out", None)?;
                    bits &= bits - 1;
                }
            }
        }
        match bb.term {
            Term::CallCatch {
                args, catch_args, ..
            } => {
                for &v in ir.pool_slice(catch_args) {
                    tracker.insert(v.0, ir, alloc, b, "term.catch_args", None)?;
                }
                let hit_gp = MASK_GP_CALLER & (tracker.gp_mask | tracker.remat_gp_mask);
                if hit_gp != 0 {
                    let gid = hit_gp.trailing_zeros() as usize;
                    let vi = tracker.gp_owner[gid]
                        .or(tracker.remat_gp_base[gid])
                        .unwrap();
                    return Err(format!(
                        "verify_alloc fn {} bb{b} term: live value v{vi} in GP id {gid} clobbered by CallCatch",
                        ir.func_index
                    ));
                }
                let hit_xmm = MASK_XMM_CALLER & tracker.xmm_mask;
                if hit_xmm != 0 {
                    let xid = hit_xmm.trailing_zeros() as usize;
                    let vi = tracker.xmm_owner[xid].unwrap();
                    return Err(format!(
                        "verify_alloc fn {} bb{b} term: live value v{vi} in XMM id {xid} clobbered by CallCatch",
                        ir.func_index
                    ));
                }
                if ir.uses_gc {
                    expected_safepoint_count += 1;
                    tracker.check_gc_safepoint(
                        ir,
                        alloc,
                        cfg,
                        &expected_remat,
                        b,
                        u32::MAX,
                        false,
                        cfg.is_store,
                    )?;
                }
                for &v in ir.pool_slice(args) {
                    tracker.insert(v.0, ir, alloc, b, "term.args", None)?;
                }
            }
            Term::CallIndirectCatch {
                idx,
                args,
                catch_args,
                ..
            } => {
                for &v in ir.pool_slice(catch_args) {
                    tracker.insert(v.0, ir, alloc, b, "term.catch_args", None)?;
                }
                let hit_gp = MASK_GP_CALLER & (tracker.gp_mask | tracker.remat_gp_mask);
                if hit_gp != 0 {
                    let gid = hit_gp.trailing_zeros() as usize;
                    let vi = tracker.gp_owner[gid]
                        .or(tracker.remat_gp_base[gid])
                        .unwrap();
                    return Err(format!(
                        "verify_alloc fn {} bb{b} term: live value v{vi} in GP id {gid} clobbered by CallIndirectCatch",
                        ir.func_index
                    ));
                }
                let hit_xmm = MASK_XMM_CALLER & tracker.xmm_mask;
                if hit_xmm != 0 {
                    let xid = hit_xmm.trailing_zeros() as usize;
                    let vi = tracker.xmm_owner[xid].unwrap();
                    return Err(format!(
                        "verify_alloc fn {} bb{b} term: live value v{vi} in XMM id {xid} clobbered by CallIndirectCatch",
                        ir.func_index
                    ));
                }
                if ir.uses_gc {
                    expected_safepoint_count += 1;
                    tracker.check_gc_safepoint(
                        ir,
                        alloc,
                        cfg,
                        &expected_remat,
                        b,
                        u32::MAX,
                        false,
                        cfg.is_store,
                    )?;
                }
                tracker.insert(idx.0, ir, alloc, b, "term.idx", None)?;
                for &v in ir.pool_slice(args) {
                    tracker.insert(v.0, ir, alloc, b, "term.args", None)?;
                }
            }
            Term::ReturnCall { args, .. } | Term::ReturnCallIndirect { args, .. } => {
                if ir.uses_gc {
                    let arg_tys: Vec<Ty> = ir
                        .pool_slice(args)
                        .iter()
                        .map(|&v| ir.val_tys[v.0 as usize])
                        .collect();
                    if !cfg.is_store && layout_args(&arg_tys)?.stack_bytes > self_param_stack_bytes
                    {
                        expected_safepoint_count += 1;
                        tracker.check_gc_safepoint(
                            ir,
                            alloc,
                            cfg,
                            &expected_remat,
                            b,
                            u32::MAX,
                            false,
                            false,
                        )?;
                    }
                }
                let mut term_err: Option<String> = None;
                bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                    if term_err.is_none()
                        && let Err(e) = tracker.insert(v.0, ir, alloc, b, "term", None)
                    {
                        term_err = Some(e);
                    }
                });
                if let Some(e) = term_err {
                    return Err(e);
                }
            }
            _ => {
                let mut term_err: Option<String> = None;
                bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                    if term_err.is_none()
                        && let Err(e) = tracker.insert(v.0, ir, alloc, b, "term", None)
                    {
                        term_err = Some(e);
                    }
                });
                if let Some(e) = term_err {
                    return Err(e);
                }
            }
        }

        for (ii, inst) in bb.insts.iter().enumerate().rev() {
            defs.clear();
            if let Some(r) = inst.res {
                defs.push(r.0);
            }
            match inst.op {
                Op::Call { rets, .. } | Op::CallIndirect { rets, .. } => {
                    for &rv in ir.pool_slice(rets) {
                        defs.push(rv.0);
                    }
                }
                _ => {}
            }
            // All values defined by this instruction + all values live after it must be mutually disjoint.
            for &d in &defs {
                tracker.insert(d, ir, alloc, b, "post", Some(ii))?;
            }
            for &d in &defs {
                tracker.remove(d, ir, alloc);
            }
            // Now `tracker` holds the EXACT set of values live strictly ACROSS `inst`: check clobbers in O(1)!
            let (gp_clob, xmm_clob) = match inst.op {
                Op::Call { .. }
                | Op::CallIndirect { .. }
                | Op::ContNew { .. }
                | Op::ContBind { .. }
                | Op::ContSuspend { .. }
                | Op::ContSwitch { .. }
                | Op::ContResume { .. } => (MASK_GP_CALLER, MASK_XMM_CALLER),
                Op::MemCopy { .. }
                | Op::MemCopyIdx { .. }
                | Op::MemInit { .. }
                | Op::TableInit { .. }
                | Op::TableCopy { .. }
                | Op::TableGrow { .. }
                | Op::TableFill { .. }
                | Op::ArrayNew { .. }
                | Op::ArrayNewDefault { .. }
                | Op::ArrayNewData { .. }
                | Op::ArrayNewElem { .. }
                | Op::ArrayFill { .. }
                | Op::ArrayCopy { .. }
                | Op::ArrayInitData { .. }
                | Op::ArrayInitElem { .. }
                | Op::AtomicWait { .. }
                | Op::AtomicNotify { .. } => helper_clobbers(HelperKind::MemCopy),
                Op::AtomicRmw { op, .. } => {
                    let gp = match op {
                        super::ir::AtomicRmwOp::And
                        | super::ir::AtomicRmwOp::Or
                        | super::ir::AtomicRmwOp::Xor => {
                            (1u16 << super::asm::Gp::Rax.id()) | (1u16 << super::asm::Gp::Rcx.id())
                        }
                        _ => 1u16 << super::asm::Gp::Rax.id(),
                    };
                    (gp, 0)
                }
                Op::AtomicCmpxchg { .. } => (1u16 << super::asm::Gp::Rax.id(), 0),
                Op::MemFill { .. } | Op::MemFillIdx { .. } => helper_clobbers(HelperKind::MemFill),
                Op::MemGrow(_) | Op::MemGrowIdx { .. } => helper_clobbers(HelperKind::MemGrow),
                Op::Trunc(_, _) => helper_clobbers(HelperKind::Trunc),
                Op::I32Bin(op, _, _) | Op::I64Bin(op, _, _) => match op {
                    IntBinOp::DivS
                    | IntBinOp::DivU
                    | IntBinOp::DivUNz
                    | IntBinOp::RemS
                    | IntBinOp::RemU
                    | IntBinOp::RemUNz
                    | IntBinOp::MulHiS
                    | IntBinOp::MulHiU => (MASK_RAX_RDX, 0),
                    IntBinOp::Shl | IntBinOp::ShrS | IntBinOp::ShrU => {
                        if cfg.has_bmi2 {
                            (0, 0)
                        } else {
                            (MASK_RCX, 0)
                        }
                    }
                    IntBinOp::Rotl | IntBinOp::Rotr => (MASK_RCX, 0),
                    _ => (0, 0),
                },
                Op::I64BinImm(
                    op @ (IntBinOp::DivS | IntBinOp::DivU | IntBinOp::RemS | IntBinOp::RemU),
                    _,
                    imm,
                ) => {
                    let is_pow2 = if matches!(op, IntBinOp::DivU | IntBinOp::RemU) {
                        u64::from(imm as u32).is_power_of_two()
                    } else {
                        i64::from(imm).unsigned_abs().is_power_of_two()
                    };
                    if is_pow2 { (0, 0) } else { (MASK_RAX_RDX, 0) }
                }
                Op::F64AxpyLoop { .. } | Op::VecReduceLoop { .. } => {
                    (MASK_RAX_RDX | MASK_RCX, (1 << 0) | (1 << 1) | (1 << 2))
                }
                Op::VecElemLoop { .. } => (
                    MASK_RAX_RDX | MASK_RCX | (1 << 6),
                    (1 << 0) | (1 << 1) | (1 << 2),
                ),
                Op::SimdOuterLoop { .. } => {
                    for &x in &super::regalloc::XMM_CALLEE_SAVED {
                        if !used_callee_xmm_set.contains(&x) {
                            return Err(format!(
                                "verify_alloc fn {} bb{b} inst {ii}: SimdOuterLoop missing callee-saved {x:?}",
                                ir.func_index
                            ));
                        }
                    }
                    (MASK_RAX_RDX | MASK_RCX | (1 << 6) | (1 << 7), 0x3fff)
                }
                Op::PgoRecordCi { .. } => (1 << 0, 0),
                Op::SlpWideChain { desc_idx, args } if !cfg.allow_xmm16_31 => {
                    let n_loads = ir.wide_chains[desc_idx as usize].n_loads as usize;
                    for &bv in &ir.pool_slice(args)[1 + n_loads..] {
                        if alloc.locs[bv.0 as usize] == Loc::Xmm(super::asm::Xmm::Xmm0) {
                            return Err(format!(
                                "verify_alloc fn {} bb{b} inst {ii}: SlpWideChain bcast operand v{} allocated to clobbered Xmm0",
                                ir.func_index, bv.0
                            ));
                        }
                    }
                    (0, 1 << 0)
                }
                _ => (0, 0),
            };
            let hit_gp = gp_clob & (tracker.gp_mask | tracker.remat_gp_mask);
            if hit_gp != 0 {
                let gid = hit_gp.trailing_zeros() as usize;
                let vi = tracker.gp_owner[gid]
                    .or(tracker.remat_gp_base[gid])
                    .unwrap();
                return Err(format!(
                    "verify_alloc fn {} bb{b} inst {ii}: live value v{vi} in GP id {gid} clobbered by {:?}",
                    ir.func_index, inst.op
                ));
            }
            let hit_xmm = xmm_clob & tracker.xmm_mask;
            if hit_xmm != 0 {
                let xid = hit_xmm.trailing_zeros() as usize;
                let vi = tracker.xmm_owner[xid].unwrap();
                return Err(format!(
                    "verify_alloc fn {} bb{b} inst {ii}: live value v{vi} in XMM id {xid} clobbered by {:?}",
                    ir.func_index, inst.op
                ));
            }
            if ir.uses_gc
                && (matches!(inst.op, Op::Call { .. } | Op::CallIndirect { .. })
                    || inst.op.is_cont_call())
            {
                expected_safepoint_count += 1;
                tracker.check_gc_safepoint(
                    ir,
                    alloc,
                    cfg,
                    &expected_remat,
                    b,
                    ii as u32,
                    false,
                    cfg.is_store,
                )?;
            }
            let mut use_err: Option<String> = None;
            inst.op.for_each_use(&ir.val_pool, |v| {
                if use_err.is_none()
                    && let Err(e) = tracker.insert(v.0, ir, alloc, b, "pre", Some(ii))
                {
                    use_err = Some(e);
                }
            });
            if let Some(e) = use_err {
                return Err(e);
            }
            if ir.uses_gc && inst.op.is_gc_alloc() {
                expected_safepoint_count += 1;
                tracker.check_gc_safepoint(
                    ir,
                    alloc,
                    cfg,
                    &expected_remat,
                    b,
                    ii as u32,
                    true,
                    true,
                )?;
            }
        }
        // At block entry, all params + live_in must be mutually disjoint.
        for &p in &bb.params {
            tracker.insert(p.0, ir, alloc, b, "entry", None)?;
        }
    }
    if ir.uses_gc && alloc.safepoints.len() != expected_safepoint_count {
        return Err(format!(
            "verify_alloc fn {}: safepoints.len() ({}) != expected ({expected_safepoint_count})",
            ir.func_index,
            alloc.safepoints.len()
        ));
    }

    Ok(())
}
