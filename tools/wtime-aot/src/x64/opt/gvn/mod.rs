//! Dominator-scoped value numbering, memory forwarding, and bounds-check elimination.

mod bounds;
mod fold;
mod mem_gc;
mod state;

pub use state::Stage2Scratch;
pub(super) use state::{
    OP_FLAG_BYTE_LOAD, OP_FLAG_BYTE_STORE, OP_FLAG_DIV_REM, OP_FLAG_F32_ARITH, OP_FLAG_F32_MEM,
    OP_FLAG_F64_ARITH, OP_FLAG_F64_LOAD, OP_FLAG_INT_STORE, OP_FLAG_SDIV, OP_FLAG_SELECT,
    OP_FLAG_SREM, OP_FLAG_UNCHECKED_MEM, OP_FLAG_V128_MEM, eval_gc_concrete_ref_test,
};

use super::cfg::{rewrite_op_uses, rewrite_term_uses};
use super::{CfgDom, ModuleEffects, PassResult, Res, fx_map, fx_map_cap};
use crate::x64::ir::{Inst, IntBinOp, IrFunc, Op, Ty, Val};
use crate::x64::module::{CompileBudget, MAX_IR_VALS_PER_FN, X64Module};
use bounds::{
    EdgeFact, apply_edge_fact, compute_child_edge_fact, record_pure_op_bounds,
    refine_join_param_bounds,
};
use fold::{fold_branch_term, fold_pure_inst};
use mem_gc::{
    FnEffectSummary, invalidate_catching_call_term, process_mem_gc_inst, scan_fn_effects,
};
use state::{GvnDefOp, GvnState, NO_ADD_CONST, canonical_gvn_key};

/// A Wasm i64.add wraps, but a memory offset traps on overflow. A
/// dominating access proves the base is within memory. Even at maximum
/// growth the addition must fit, and the final displacement must fit x64.
fn memory64_displacement(max_bytes: u64, checked_end: u64, add: i32, offset: u64) -> Option<u64> {
    if add <= 0 || checked_end == 0 || max_bytes > u64::MAX - add as u64 {
        return None;
    }
    let displacement = offset.checked_add(add as u64)?;
    (displacement <= i32::MAX as u64).then_some(displacement)
}

/// Runs dominator-tree scoped GVN/CSE, post-inlining `const32` folding, `GlobalGet`/`MemSize`/`TableGet`/
/// alias-safe `Load` CSE, cross-block dominator `checked_max` bounds-check elimination, and wrap-safe
/// addressing-mode folding. Branch folding invalidates the caller’s CFG analysis.
pub(super) fn run_dom_gvn_and_bce_with_scratch(
    ir: &mut IrFunc,
    dom: &CfgDom,
    module: &X64Module,
    effects: &ModuleEffects,
    allow_bce: bool,
    budget: Option<&CompileBudget>,
    scratch: &mut Stage2Scratch,
) -> Res<PassResult> {
    if dom.rpo.is_empty() {
        return Ok(PassResult::default());
    }
    let mut folded_any_branch = false;
    let mut ir_mutated = false;
    let mut deferred_const_mul_hi: Vec<(u32, Val, Val, i64)> = Vec::new();

    let mem_min_bytes = module.mem_min_bytes(0);
    let mem_max_bytes = module.mem_max_bytes(0);

    let FnEffectSummary {
        fn_may_grow,
        fn_writes_mem,
        block_writes_mem,
        fn_writes_all_globals,
        fn_writes_any_global,
        fn_written_globals,
        fn_writes_all_tables,
        fn_written_tables,
        op_flags,
    } = scan_fn_effects(
        ir,
        dom,
        module,
        effects,
        std::mem::take(&mut scratch.fn_written_globals),
        std::mem::take(&mut scratch.block_writes_mem),
    );

    scratch.op_flags = op_flags;

    let n_vals = ir.val_tys.len();
    let mut subst = std::mem::take(&mut scratch.subst);
    if subst.capacity() > 16_384 && n_vals <= 4096 {
        subst = Vec::new();
    }
    // Cap `exprs` and `tables` bucket arrays after giant LPT-first functions so `clear()` on
    // hundreds of subsequent tiny functions never memsets 64 KiB+ of empty hashbrown ctrl bytes!
    let mut exprs = std::mem::take(&mut scratch.exprs);
    if exprs.capacity() > 2048 && n_vals <= 512 {
        exprs = fx_map_cap(n_vals.min(256));
    } else if exprs.capacity() > 16_384 && n_vals <= 4096 {
        exprs = fx_map_cap(n_vals);
    } else {
        exprs.clear();
    }
    let mut const32 = std::mem::take(&mut scratch.const32);
    const32.clear();
    if const32.capacity() > 16_384 && n_vals <= 4096 {
        const32.shrink_to(4096);
    }
    const32.resize(n_vals, None);
    let mut const64 = std::mem::take(&mut scratch.const64);
    if const64.capacity() > 1024 && n_vals <= 512 {
        const64 = fx_map();
    } else {
        const64.clear();
    }
    scratch.reduced_div_rem = false;
    let mut add_const = std::mem::take(&mut scratch.add_const);
    add_const.clear();
    if !module.memory64 {
        if add_const.capacity() > 16_384 && n_vals <= 4096 {
            add_const.shrink_to(4096);
        }
        add_const.resize(n_vals, NO_ADD_CONST);
    }
    let mut non_wrap_bound = std::mem::take(&mut scratch.non_wrap_bound);
    non_wrap_bound.clear();
    if non_wrap_bound.capacity() > 16_384 && n_vals <= 4096 {
        non_wrap_bound.shrink_to(4096);
    }
    non_wrap_bound.resize(n_vals, u64::MAX);
    let mut checked_max = std::mem::take(&mut scratch.checked_max);
    checked_max.clear();
    if checked_max.capacity() > 16_384 && n_vals <= 4096 {
        checked_max.shrink_to(4096);
    }
    checked_max.resize(n_vals, 0);
    let mut non_zero = std::mem::take(&mut scratch.non_zero);
    non_zero.clear();
    if non_zero.capacity() > 16_384 && n_vals <= 4096 {
        non_zero.shrink_to(4096);
    }
    non_zero.resize(n_vals, false);
    let mut min_u = std::mem::take(&mut scratch.min_u);
    if min_u.capacity() > 1024 && n_vals <= 512 {
        min_u = fx_map();
    } else {
        min_u.clear();
    }
    let mut globals = std::mem::take(&mut scratch.globals);
    globals.clear();
    globals.resize(module.globals.len(), None);
    let mut tables = std::mem::take(&mut scratch.tables);
    if tables.capacity() > 1024 && n_vals <= 512 {
        tables = fx_map();
    } else {
        tables.clear();
    }
    let mut mem_facts = std::mem::take(&mut scratch.mem_facts);
    mem_facts.clear();
    let mut rel_facts = std::mem::take(&mut scratch.rel_facts);
    rel_facts.clear();
    let mut gc_exprs = std::mem::take(&mut scratch.gc_exprs);
    if ir.uses_gc {
        if gc_exprs.capacity() > 1024 && n_vals <= 512 {
            gc_exprs = fx_map();
        } else {
            gc_exprs.clear();
        }
    } else if !gc_exprs.is_empty() {
        gc_exprs.clear();
    }
    let mut gc_exact_types = std::mem::take(&mut scratch.gc_exact_types);
    gc_exact_types.clear();
    if ir.uses_gc {
        if gc_exact_types.capacity() > 16_384 && n_vals <= 4096 {
            gc_exact_types.shrink_to(4096);
        }
        gc_exact_types.resize(n_vals, None);
    }
    let mut gc_type_facts = std::mem::take(&mut scratch.gc_type_facts);
    gc_type_facts.clear();
    let mut gc_field_epochs = std::mem::take(&mut scratch.gc_field_epochs);
    if ir.uses_gc {
        if gc_field_epochs.capacity() > 1024 && n_vals <= 512 {
            gc_field_epochs = fx_map();
        } else {
            gc_field_epochs.clear();
        }
    } else if !gc_field_epochs.is_empty() {
        gc_field_epochs.clear();
    }
    let mut undo = std::mem::take(&mut scratch.undo);
    undo.clear();
    if undo.capacity() > 16_384 && n_vals <= 4096 {
        undo.shrink_to(4096);
    }
    let mut undo_exprs = std::mem::take(&mut scratch.undo_exprs);
    undo_exprs.clear();
    if undo_exprs.capacity() > 16_384 && n_vals <= 4096 {
        undo_exprs.shrink_to(4096);
    }
    let mut undo_gc_exprs = std::mem::take(&mut scratch.undo_gc_exprs);
    undo_gc_exprs.clear();
    let mut undo_mem_facts = std::mem::take(&mut scratch.undo_mem_facts);
    undo_mem_facts.clear();
    let mut undo_mem_clears = std::mem::take(&mut scratch.undo_mem_clears);
    undo_mem_clears.clear();
    let mut def_op = std::mem::take(&mut scratch.gvn_def_op);
    def_op.clear();
    if def_op.capacity() > 16_384 && n_vals <= 4096 {
        def_op.shrink_to(4096);
    }
    def_op.resize(n_vals, GvnDefOp::None);

    if ir.uses_gc
        && let Some(fty) = module.func_type(ir.func_index)
    {
        for (&pv, &vt) in ir.params.iter().zip(fty.params.iter()) {
            if matches!(vt, wtime_types::ValType::Ref(rt) if !rt.nullable) {
                non_zero[pv.0 as usize] = true;
            }
        }
    }

    let mut st = GvnState {
        module,
        effects,
        fn_may_grow,
        fn_writes_mem,
        fn_writes_all_globals,
        fn_writes_any_global,
        fn_written_globals,
        fn_writes_all_tables,
        fn_written_tables,
        mem_min_bytes,
        mem_max_bytes,
        n_vals,
        subst,
        any_subst: false,
        record_undo: false,
        exprs,
        gc_exprs,
        const32,
        const64,
        add_const,
        non_wrap_bound,
        checked_max,
        non_zero,
        min_u,
        globals,
        mem_size: None,
        tables,
        mem_facts,
        rel_facts,
        gc_exact_types,
        gc_type_facts,
        gc_field_epochs,
        undo,
        undo_exprs,
        undo_gc_exprs,
        undo_mem_facts,
        undo_mem_clears,
        def_op,
        grow_epoch: 1,
        glob_epoch: 1,
        tbl_epoch: 1,
        gc_write_epoch: 1,
        gc_alloc_epoch: 1,
    };

    // Iterative DFS over dominator tree: `(block_id, edge_fact)` / `Exit { mark, epochs }`.
    // Track how many sibling `Enter` actions remain below us on `stack`: when `pending_enters == 0`
    // (always true for 1-block functions and along the final rightmost path of any dom tree),
    // no later sibling will ever read rolled-back state, so skip pushing `Exit` and `undo` entries!
    enum DfsAction {
        Enter(u32, EdgeFact),
        Exit {
            mark: usize,
            expr_mark: usize,
            gc_expr_mark: usize,
            epochs: (u32, u32, u32, u32, u32),
        },
    }
    let mut stack: Vec<DfsAction> = vec![DfsAction::Enter(0, EdgeFact::None)];
    let mut pending_enters: usize = 1;
    let mut steps = 0usize;
    let mut pool = std::mem::take(&mut ir.val_pool);

    let mut out_insts = std::mem::take(&mut scratch.out_insts);
    while let Some(act) = stack.pop() {
        steps += 1;
        if let Some(bg) = budget
            && (steps & 255) == 0
        {
            ir.val_pool = pool;
            bg.check_deadline()?;
            pool = std::mem::take(&mut ir.val_pool);
        }
        match act {
            DfsAction::Exit {
                mark,
                expr_mark,
                gc_expr_mark,
                epochs,
            } => {
                st.rollback(mark, expr_mark, gc_expr_mark);
                st.grow_epoch = epochs.0;
                st.glob_epoch = epochs.1;
                st.tbl_epoch = epochs.2;
                st.gc_write_epoch = epochs.3;
                st.gc_alloc_epoch = epochs.4;
            }
            DfsAction::Enter(bid, edge_fact) => {
                pending_enters -= 1;
                let need_undo = pending_enters > 0;
                st.record_undo = need_undo;
                if need_undo {
                    let mark = st.undo.len();
                    let expr_mark = st.undo_exprs.len();
                    let gc_expr_mark = st.undo_gc_exprs.len();
                    let saved_epochs = (
                        st.grow_epoch,
                        st.glob_epoch,
                        st.tbl_epoch,
                        st.gc_write_epoch,
                        st.gc_alloc_epoch,
                    );
                    stack.push(DfsAction::Exit {
                        mark,
                        expr_mark,
                        gc_expr_mark,
                        epochs: saved_epochs,
                    });
                }

                apply_edge_fact(edge_fact, &ir.val_tys, &mut st);

                // For multi-predecessor joins / loop headers, prove inductive `u32` upper bounds
                // on `Ty::I32` block parameters when EVERY non-self incoming edge proves an upper
                // bound (via dominating bounds, constants, or up to 4 single-pred branch guards).
                // Block params of `bid` are freshly defined here and never visible to sibling subtrees.
                if dom.preds(bid).len() > 1 && !ir.blocks[bid as usize].params.is_empty() {
                    st.record_undo = false;
                    refine_join_param_bounds(bid, ir, &pool, dom, &mut st);
                    st.record_undo = need_undo;
                }

                // At multi-predecessor joins/loops, conservatively invalidate mutable state (read-only facts persist!).
                // Preserve `mem_facts` across pure read-only 1-level diamonds (`if cond { load ... }`) where
                // every predecessor is either `idom` itself or a single-pred read-only child of `idom`.
                if dom.preds(bid).len() > 1 {
                    if st.fn_may_grow {
                        st.grow_epoch = st.grow_epoch.wrapping_add(1);
                    }
                    if st.fn_writes_mem {
                        let idom_b = dom.idom[bid as usize];
                        let mem_clean_join = idom_b != u32::MAX
                            && dom.preds(bid).iter().all(|&p| {
                                p == idom_b
                                    || (!block_writes_mem[p as usize]
                                        && dom.preds(p).len() == 1
                                        && dom.preds(p)[0] == idom_b)
                            });
                        if !mem_clean_join {
                            st.clear_mem_facts();
                        }
                    }
                    if st.fn_writes_all_globals || st.fn_writes_any_global {
                        st.glob_epoch = st.glob_epoch.wrapping_add(1);
                    }
                    if st.fn_writes_all_tables || st.fn_written_tables != 0 {
                        st.tbl_epoch = st.tbl_epoch.wrapping_add(1);
                    }
                    if ir.uses_gc {
                        st.gc_write_epoch = st.gc_write_epoch.wrapping_add(1);
                        st.gc_alloc_epoch = st.gc_alloc_epoch.wrapping_add(1);
                    }
                }

                let bb = &mut ir.blocks[bid as usize];
                out_insts.clear();
                for mut inst in bb.insts.drain(..) {
                    if st.any_subst {
                        rewrite_op_uses(&mut inst.op, &mut pool, &st.subst);
                    }

                    let Some(mut inst) = process_mem_gc_inst(
                        inst,
                        &mut st,
                        &ir.val_tys,
                        ir.uses_gc,
                        &pool,
                        allow_bce,
                        &mut out_insts,
                        &mut ir_mutated,
                    ) else {
                        continue;
                    };

                    if let Some(res) = inst.res
                        && fold_pure_inst(
                            &mut inst,
                            res,
                            bid,
                            &mut st,
                            &mut ir_mutated,
                            &mut scratch.reduced_div_rem,
                            &mut deferred_const_mul_hi,
                        )
                    {
                        continue;
                    }

                    // Pure expression GVN + constant / non-wrap-bound tracking.
                    if let Some(res) = inst.res {
                        if let Some(key) = canonical_gvn_key(inst.op) {
                            use std::collections::hash_map::Entry;
                            match st.exprs.entry(key) {
                                Entry::Occupied(entry) => {
                                    let prev_v = *entry.get();
                                    st.set_subst(res, prev_v);
                                    continue;
                                }
                                Entry::Vacant(entry) => {
                                    entry.insert(res);
                                    if st.record_undo {
                                        st.undo_exprs.push(key);
                                    }
                                }
                            }
                        }
                        // Facts recorded by `record_pure_op_bounds` apply strictly to the newly
                        // defined SSA value `res`, which cannot be referenced outside `bid`'s
                        // dominator subtree, so skip recording undo entries for them.
                        st.record_undo = false;
                        record_pure_op_bounds(inst.op, res, &mut st);
                        st.record_undo = need_undo;
                        let dop = GvnDefOp::from_op(inst.op);
                        if !matches!(dop, GvnDefOp::None) {
                            st.def_op[res.0 as usize] = dop;
                        }
                    }
                    out_insts.push(inst);
                }
                std::mem::swap(&mut bb.insts, &mut out_insts);
                out_insts.clear();
                if st.any_subst {
                    rewrite_term_uses(&mut bb.term, &mut pool, &ir.br_tables, &st.subst);
                }
                if fold_branch_term(&mut bb.term, &st) {
                    folded_any_branch = true;
                }

                // Compute optional branch-refined range facts for uniquely dominated children.
                let term_snap = bb.term;
                invalidate_catching_call_term(term_snap, ir.uses_gc, &mut st);
                // Push dom_children in reverse so they visit in forward order.
                for &child in dom.dom_children(bid).iter().rev() {
                    let ef = compute_child_edge_fact(bid, child, term_snap, ir.uses_gc, dom, &st);
                    stack.push(DfsAction::Enter(child, ef));
                    pending_enters += 1;
                }
            }
        }
    }
    ir.val_pool = pool;
    // Materialize constant multipliers for collapsed/constant schoolbook `mul_hi_u` matches.
    for (bid, res_v, ma, bc) in deferred_const_mul_hi {
        if ir.val_tys.len() >= MAX_IR_VALS_PER_FN {
            break;
        }
        let b_insts = &ir.blocks[bid as usize].insts;
        if let Some(pos) = b_insts.iter().position(|ins| ins.res == Some(res_v)) {
            let cv = ir.push_val(Ty::I64);
            ir.blocks[bid as usize].insts[pos].op = Op::I64Bin(IntBinOp::MulHiU, ma, cv);
            ir.blocks[bid as usize].insts.insert(
                pos,
                Inst {
                    res: Some(cv),
                    op: Op::ConstI64(bc),
                },
            );
            ir_mutated = true;
        }
    }
    // Return scratch buffers for reuse across functions on this worker thread.
    scratch.subst = st.subst;
    scratch.exprs = st.exprs;
    scratch.gc_exprs = st.gc_exprs;
    scratch.const32 = st.const32;
    scratch.const64 = st.const64;
    scratch.add_const = st.add_const;
    scratch.non_wrap_bound = st.non_wrap_bound;
    scratch.checked_max = st.checked_max;
    scratch.non_zero = st.non_zero;
    scratch.min_u = st.min_u;
    scratch.globals = st.globals;
    scratch.tables = st.tables;
    scratch.mem_facts = st.mem_facts;
    scratch.rel_facts = st.rel_facts;
    scratch.gc_exact_types = st.gc_exact_types;
    scratch.gc_type_facts = st.gc_type_facts;
    scratch.gc_field_epochs = st.gc_field_epochs;
    scratch.undo = st.undo;
    scratch.undo_exprs = st.undo_exprs;
    scratch.undo_gc_exprs = st.undo_gc_exprs;
    scratch.undo_mem_facts = st.undo_mem_facts;
    scratch.undo_mem_clears = st.undo_mem_clears;
    scratch.gvn_def_op = st.def_op;
    scratch.fn_written_globals = st.fn_written_globals;
    scratch.block_writes_mem = block_writes_mem;
    scratch.out_insts = out_insts;
    Ok(PassResult {
        changed_cfg: folded_any_branch,
        changed_ir: ir_mutated || st.any_subst || folded_any_branch,
    })
}
