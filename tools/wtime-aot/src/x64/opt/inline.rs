//! Budgeted helper inlining and profile-guided indirect-call optimization.

use super::{HashMap, Res, call_graph_sccs_from_edges, fx_map, rebuild_cfg_and_prune};
use crate::x64::ir::{
    Block, BlockId, BrTableData, ByteMaskCombine, CmpOp, Inst, IntBinOp, IrFunc, Op, Term, Ty, Val,
    ValRange,
};
use crate::x64::module::{
    CompileBudget, MAX_BLOCKS_PER_FN, MAX_IR_VALS_PER_FN, MAX_VAL_POOL_PER_FN, X64Module,
};

// ============================================================================
// 2. Budgeted Small-Leaf Inlining
// ============================================================================

const INLINE_MAX_CALLEE_INSTS: usize = 32;
const INLINE_MAX_CALLEE_BLOCKS: usize = 10;
const INLINE_MAX_CALLEE_VALS: usize = 96;
const INLINE_MAX_LOOP_CALLEE_INSTS: usize = 56;
const INLINE_MAX_LOOP_CALLEE_BLOCKS: usize = 14;
const INLINE_MAX_LOOP_CALLEE_VALS: usize = 160;
const INLINE_MAX_SINGLE_CALLEE_INSTS: usize = 64;
const INLINE_MAX_SINGLE_CALLEE_BLOCKS: usize = 16;
const INLINE_MAX_SINGLE_CALLEE_VALS: usize = 192;
const INLINE_MAX_CONST_DIV_CALLEE_INSTS: usize = 320;
const INLINE_MAX_CONST_DIV_CALLEE_BLOCKS: usize = 96;
const INLINE_MAX_CONST_DIV_CALLEE_VALS: usize = 768;
const INLINE_MAX_CALLER_INSTS: usize = 1536;
const INLINE_MAX_CALLER_BLOCKS: usize = 256;
const INLINE_MAX_CALLER_VALS: usize = 3072;
const INLINE_MAX_CONST_DIV_CALLER_INSTS: usize = 4096;
const INLINE_MAX_CONST_DIV_CALLER_BLOCKS: usize = 1024;
const INLINE_MAX_CONST_DIV_CALLER_VALS: usize = 8192;
const INLINE_MAX_ADDED_PER_CALLER: usize = 256;
const INLINE_MAX_CONST_DIV_ADDED_PER_CALLER: usize = 640;
const INLINE_MAX_MODULE_ADDED_INSTS: usize = 4_000_000;
/// Collects sorted `(callee_bi, call_count)` pairs for direct defined callees of `ir`.
pub fn collect_pre_inline_callees(ir: &IrFunc, n_imports: usize, n_defs: usize) -> Vec<(u32, u32)> {
    let mut raw: Vec<u32> = Vec::new();
    for bb in &ir.blocks {
        for inst in &bb.insts {
            if let Op::Call { func, .. } = inst.op {
                let f = func as usize;
                if f >= n_imports {
                    let c = f - n_imports;
                    if c < n_defs {
                        raw.push(c as u32);
                    }
                }
            }
        }
        if let Term::ReturnCall { func, .. } = bb.term {
            let f = func as usize;
            if f >= n_imports {
                let c = f - n_imports;
                if c < n_defs {
                    raw.push(c as u32);
                }
            }
        }
    }
    crate::x64::sort::sort_u32(&mut raw);
    let mut out: Vec<(u32, u32)> = Vec::new();
    for c in raw {
        if let Some(last) = out.last_mut()
            && last.0 == c
        {
            last.1 = last.1.saturating_add(1);
        } else {
            out.push((c, 1));
        }
    }
    out
}

/// Fallible variant of `collect_pre_inline_callees` for optional incremental cache preparation.
pub fn try_collect_pre_inline_callees(
    ir: &IrFunc,
    n_imports: usize,
    n_defs: usize,
) -> Option<Vec<(u32, u32)>> {
    let mut raw: Vec<u32> = Vec::new();
    for bb in &ir.blocks {
        for inst in &bb.insts {
            if let Op::Call { func, .. } = inst.op {
                let f = func as usize;
                if f >= n_imports {
                    let c = f - n_imports;
                    if c < n_defs {
                        if raw.len() == raw.capacity() {
                            raw.try_reserve(1).ok()?;
                        }
                        raw.push(c as u32);
                    }
                }
            }
        }
        if let Term::ReturnCall { func, .. } = bb.term {
            let f = func as usize;
            if f >= n_imports {
                let c = f - n_imports;
                if c < n_defs {
                    if raw.len() == raw.capacity() {
                        raw.try_reserve(1).ok()?;
                    }
                    raw.push(c as u32);
                }
            }
        }
    }
    crate::x64::sort::sort_u32(&mut raw);
    let mut out: Vec<(u32, u32)> = Vec::new();
    for c in raw {
        if let Some(last) = out.last_mut()
            && last.0 == c
        {
            last.1 = last.1.saturating_add(1);
        } else {
            if out.len() == out.capacity() {
                out.try_reserve(1).ok()?;
            }
            out.push((c, 1));
        }
    }
    Some(out)
}

/// Pre-inline summary tuple: `(inst_count, was_inlinable, sorted (callee_bi, call_count) pairs)`.
pub type PreInlineSummary = (usize, bool, Vec<(u32, u32)>);

/// Returns a bitmask of parameter indices `k < 64` used directly as the divisor of a
/// `DivS`/`DivU`/`RemS`/`RemU` inside `ir`, enabling constant-divisor loop specialization.
fn callee_div_rem_param_mask(ir: &IrFunc) -> u64 {
    if ir.params.is_empty() {
        return 0;
    }
    let mut mask = 0u64;
    for bb in &ir.blocks {
        for inst in &bb.insts {
            let div = match inst.op {
                Op::I32Bin(
                    IntBinOp::DivS
                    | IntBinOp::DivU
                    | IntBinOp::DivUNz
                    | IntBinOp::RemS
                    | IntBinOp::RemU
                    | IntBinOp::RemUNz,
                    _,
                    b,
                )
                | Op::I64Bin(
                    IntBinOp::DivS
                    | IntBinOp::DivU
                    | IntBinOp::DivUNz
                    | IntBinOp::RemS
                    | IntBinOp::RemU
                    | IntBinOp::RemUNz,
                    _,
                    b,
                ) => b,
                _ => continue,
            };
            if let Some(pos) = ir.params.iter().take(64).position(|&p| p == div) {
                mask |= 1u64 << pos;
            }
        }
    }
    mask
}

/// Counts total instructions in `ir` and tests whether it qualifies as an inline callee
/// along with collecting sorted `(callee_bi, call_count)` pairs in a single L1-hot pass.
pub fn try_collect_pre_inline_summary(
    ir: &IrFunc,
    n_imports: usize,
    n_defs: usize,
) -> Option<PreInlineSummary> {
    let mut inst_count = 0usize;
    let mut has_disallowed = false;
    let mut raw: Vec<u32> = Vec::new();
    for bb in &ir.blocks {
        inst_count += bb.insts.len();
        for inst in &bb.insts {
            match inst.op {
                Op::Call { func, .. } => {
                    let f = func as usize;
                    if f >= n_imports {
                        let c = f - n_imports;
                        if c < n_defs {
                            if raw.len() == raw.capacity() {
                                raw.try_reserve(1).ok()?;
                            }
                            raw.push(c as u32);
                        }
                    }
                }
                Op::ExnAlloc { .. }
                | Op::SlpWideChain { .. }
                | Op::Avx2ByteMask32 { .. }
                | Op::SimdOuterLoop { .. }
                | Op::ExnSetActive(_)
                | Op::ExnGetActive
                | Op::ExnClearActive
                | Op::ExnGetTag(_)
                | Op::TagId(_)
                | Op::ExnGetPayload { .. }
                | Op::PgoFuncEnter(_)
                | Op::PgoRecordCi { .. }
                | Op::ContNew { .. }
                | Op::ContBind { .. }
                | Op::ContSuspend { .. }
                | Op::ContSwitch { .. }
                | Op::ContResume { .. }
                | Op::ContReadResult { .. } => {
                    has_disallowed = true;
                }
                _ => {}
            }
        }
        match bb.term {
            Term::ReturnCall { func, .. } => {
                let f = func as usize;
                if f >= n_imports {
                    let c = f - n_imports;
                    if c < n_defs {
                        if raw.len() == raw.capacity() {
                            raw.try_reserve(1).ok()?;
                        }
                        raw.push(c as u32);
                    }
                }
            }
            Term::ReturnCallIndirect { .. }
            | Term::CallCatch { .. }
            | Term::CallIndirectCatch { .. }
            | Term::ThrowActive => {
                has_disallowed = true;
            }
            _ => {}
        }
    }
    crate::x64::sort::sort_u32(&mut raw);
    let mut out: Vec<(u32, u32)> = Vec::new();
    for c in raw {
        if let Some(last) = out.last_mut()
            && last.0 == c
        {
            last.1 = last.1.saturating_add(1);
        } else {
            if out.len() == out.capacity() {
                out.try_reserve(1).ok()?;
            }
            out.push((c, 1));
        }
    }
    let fits_single = inst_count <= INLINE_MAX_SINGLE_CALLEE_INSTS
        && ir.blocks.len() <= INLINE_MAX_SINGLE_CALLEE_BLOCKS
        && ir.val_tys.len() <= INLINE_MAX_SINGLE_CALLEE_VALS;
    let fits_const_div = !fits_single
        && inst_count <= INLINE_MAX_CONST_DIV_CALLEE_INSTS
        && ir.blocks.len() <= INLINE_MAX_CONST_DIV_CALLEE_BLOCKS
        && ir.val_tys.len() <= INLINE_MAX_CONST_DIV_CALLEE_VALS
        && callee_div_rem_param_mask(ir) != 0;
    let inlinable =
        !has_disallowed && callee_br_tables_inlinable(ir) && (fits_single || fits_const_div);
    Some((inst_count, inlinable, out))
}

const INLINE_MAX_CALLEE_BR_TABLES: usize = 2;
const INLINE_MAX_CALLEE_BR_TABLE_TARGETS: usize = 16;
const INLINE_MAX_CALLER_BR_TABLES: usize = 16;
const INLINE_MAX_CALLER_BR_TABLE_TARGETS: usize = 64;

fn callee_br_tables_inlinable(ir: &IrFunc) -> bool {
    if ir.br_tables.len() > INLINE_MAX_CALLEE_BR_TABLES {
        return false;
    }
    let total_targets: usize = ir.br_tables.iter().map(|t| t.targets.len()).sum();
    total_targets <= INLINE_MAX_CALLEE_BR_TABLE_TARGETS
}

fn caller_can_inline_br_tables(caller: &IrFunc, callee: &IrFunc) -> bool {
    if callee.br_tables.is_empty() {
        return true;
    }
    if !callee_br_tables_inlinable(callee) {
        return false;
    }
    if caller
        .br_tables
        .len()
        .saturating_add(callee.br_tables.len())
        > INLINE_MAX_CALLER_BR_TABLES
    {
        return false;
    }
    let caller_targets: usize = caller.br_tables.iter().map(|t| t.targets.len()).sum();
    let callee_targets: usize = callee.br_tables.iter().map(|t| t.targets.len()).sum();
    caller_targets.saturating_add(callee_targets) <= INLINE_MAX_CALLER_BR_TABLE_TARGETS
}

/// Returns `true` iff every instruction and terminator in `ir` is supported by `clone_callee_into_caller`.
fn callee_has_inlinable_ops(ir: &IrFunc) -> bool {
    !ir.blocks.iter().any(|bb| {
        matches!(
            bb.term,
            Term::ReturnCallIndirect { .. }
                | Term::CallCatch { .. }
                | Term::CallIndirectCatch { .. }
                | Term::ThrowActive
        ) || bb.insts.iter().any(|inst| {
            matches!(
                inst.op,
                Op::ExnAlloc { .. }
                    | Op::SlpWideChain { .. }
                    | Op::SimdOuterLoop { .. }
                    | Op::ExnSetActive(_)
                    | Op::ExnGetActive
                    | Op::ExnClearActive
                    | Op::ExnGetTag(_)
                    | Op::TagId(_)
                    | Op::ExnGetPayload { .. }
                    | Op::PgoFuncEnter(_)
                    | Op::PgoRecordCi { .. }
                    | Op::ContNew { .. }
                    | Op::ContBind { .. }
                    | Op::ContSuspend { .. }
                    | Op::ContSwitch { .. }
                    | Op::ContResume { .. }
                    | Op::ContReadResult { .. }
            )
        })
    })
}

/// Conservative check for whether `ir` could qualify as an inline callee under any threshold
/// (general, inside-loop, single-call-site, or constant-divisor loop specialization).
pub fn is_inlinable_ir(ir: &IrFunc) -> bool {
    if !callee_br_tables_inlinable(ir) {
        return false;
    }
    let insts = count_insts(ir);
    let fits_single = insts <= INLINE_MAX_SINGLE_CALLEE_INSTS
        && ir.blocks.len() <= INLINE_MAX_SINGLE_CALLEE_BLOCKS
        && ir.val_tys.len() <= INLINE_MAX_SINGLE_CALLEE_VALS;
    let fits_const_div = !fits_single
        && insts <= INLINE_MAX_CONST_DIV_CALLEE_INSTS
        && ir.blocks.len() <= INLINE_MAX_CONST_DIV_CALLEE_BLOCKS
        && ir.val_tys.len() <= INLINE_MAX_CONST_DIV_CALLEE_VALS
        && callee_div_rem_param_mask(ir) != 0;
    if !fits_single && !fits_const_div {
        return false;
    }
    callee_has_inlinable_ops(ir)
}

/// Fallible fast O(B + E) detection of blocks belonging to natural loops (backedges in RPO) in `ir`.
fn try_compute_in_loop_blocks(ir: &IrFunc) -> Option<Vec<bool>> {
    let n = ir.blocks.len();
    let mut in_loop = Vec::new();
    in_loop.try_reserve_exact(n).ok()?;
    in_loop.resize(n, false);
    if n <= 1 {
        return Some(in_loop);
    }
    let mut succs: Vec<Vec<usize>> = Vec::new();
    succs.try_reserve_exact(n).ok()?;
    for _ in 0..n {
        succs.push(Vec::new());
    }
    let mut seen = Vec::new();
    seen.try_reserve_exact(n).ok()?;
    seen.resize(n, u32::MAX);
    for (bi, bb) in ir.blocks.iter().enumerate() {
        let stamp = bi as u32;
        let mut oom = false;
        bb.term.for_each_succ(&ir.br_tables, |s| {
            if oom {
                return;
            }
            let sid = s.0 as usize;
            if sid < n && seen[sid] != stamp {
                seen[sid] = stamp;
                let row = &mut succs[bi];
                if row.len() == row.capacity() && row.try_reserve(1).is_err() {
                    oom = true;
                    return;
                }
                row.push(sid);
            }
        });
        if oom {
            return None;
        }
    }
    let mut visited = Vec::new();
    visited.try_reserve_exact(n).ok()?;
    visited.resize(n, false);
    let mut postorder = Vec::new();
    postorder.try_reserve_exact(n).ok()?;
    visited[0] = true;
    let mut dfs = Vec::new();
    dfs.try_reserve_exact(n).ok()?;
    dfs.push((0usize, 0usize));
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
    let mut rpo_pos = Vec::new();
    rpo_pos.try_reserve_exact(n).ok()?;
    rpo_pos.resize(n, u32::MAX);
    for (oi, &b) in postorder.iter().enumerate() {
        rpo_pos[b] = oi as u32;
    }
    let mut preds: Vec<Vec<usize>> = Vec::new();
    preds.try_reserve_exact(n).ok()?;
    for _ in 0..n {
        preds.push(Vec::new());
    }
    let mut backedges: Vec<(usize, usize)> = Vec::new();
    for &b in &postorder {
        let bp = rpo_pos[b];
        for &s in &succs[b] {
            let sp = rpo_pos[s];
            if sp != u32::MAX {
                let prow = &mut preds[s];
                if prow.len() == prow.capacity() {
                    prow.try_reserve(1).ok()?;
                }
                prow.push(b);
                if sp <= bp {
                    if backedges.len() == backedges.capacity() {
                        backedges.try_reserve(1).ok()?;
                    }
                    backedges.push((b, s));
                }
            }
        }
    }
    if backedges.is_empty() {
        return Some(in_loop);
    }
    let mut mark = Vec::new();
    mark.try_reserve_exact(n).ok()?;
    mark.resize(n, u32::MAX);
    let mut wl = Vec::new();
    wl.try_reserve_exact(n).ok()?;
    for (li, &(latch, hdr)) in backedges.iter().take(512).enumerate() {
        let stamp = li as u32;
        let hp = rpo_pos[hdr];
        in_loop[hdr] = true;
        mark[hdr] = stamp;
        if latch != hdr {
            in_loop[latch] = true;
            mark[latch] = stamp;
            wl.clear();
            wl.push(latch);
            while let Some(cur) = wl.pop() {
                for &p in &preds[cur] {
                    if rpo_pos[p] > hp && mark[p] != stamp {
                        mark[p] = stamp;
                        in_loop[p] = true;
                        wl.push(p);
                    }
                }
            }
        }
    }
    Some(in_loop)
}

/// Fallibly computes which defined functions have external references (exported, `start`, or in `call_indirect`).
fn try_compute_externally_referenced(module: &X64Module, n_defs: usize) -> Option<Vec<bool>> {
    let n_imports = module.imports.len();
    let mut ext = Vec::new();
    ext.try_reserve_exact(n_defs).ok()?;
    ext.resize(n_defs, false);
    for &(_, f) in &module.exported_funcs {
        if f >= n_imports && f - n_imports < n_defs {
            ext[f - n_imports] = true;
        }
    }
    if let Some(st) = module.start {
        let f = st as usize;
        if f >= n_imports && f - n_imports < n_defs {
            ext[f - n_imports] = true;
        }
    }
    for ci in &module.ci_sigs {
        for &(_, fi) in &ci.targets {
            let f = fi as usize;
            if f >= n_imports && f - n_imports < n_defs {
                ext[f - n_imports] = true;
            }
        }
    }
    Some(ext)
}

fn count_insts(ir: &IrFunc) -> usize {
    ir.blocks.iter().map(|b| b.insts.len()).sum()
}

#[derive(Clone, Copy)]
enum InlineCallSite {
    Call { inst_idx: usize, rets: ValRange },
    TailCall,
}

fn clone_callee_into_caller(
    caller: &mut IrFunc,
    callee: &IrFunc,
    call_bb: usize,
    site: InlineCallSite,
    call_args: ValRange,
) -> Res<()> {
    let base_val = caller.val_tys.len() as u32;
    let base_v128 = caller.v128_consts.len() as u32;
    let base_bt = caller.br_tables.len() as u32;

    // Pre-check ALL caps (`val_tys`, `blocks`, `val_pool`) BEFORE mutating `caller` so any
    // rejected inline leaves `caller` 100% untouched.
    let mut extra_ret_vals = 0usize;
    let mut needed_pool = 0usize;
    for td in &callee.br_tables {
        for &(_, r) in &td.unique_edges {
            needed_pool = needed_pool.saturating_add(r.len as usize);
        }
    }
    for cb in &callee.blocks {
        for inst in &cb.insts {
            match inst.op {
                Op::Call { args, rets, .. } | Op::CallIndirect { args, rets, .. } => {
                    needed_pool = needed_pool
                        .saturating_add(args.len as usize)
                        .saturating_add(rets.len as usize);
                }
                Op::StructNew { fields, .. } | Op::StructNewDesc { fields, .. } => {
                    needed_pool = needed_pool.saturating_add(fields.len as usize);
                }
                Op::ArrayNewFixed { elems, .. } => {
                    needed_pool = needed_pool.saturating_add(elems.len as usize);
                }
                _ => {}
            }
        }
        match cb.term {
            Term::Jump { args, .. } => needed_pool = needed_pool.saturating_add(args.len as usize),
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
                needed_pool = needed_pool
                    .saturating_add(then_args.len as usize)
                    .saturating_add(else_args.len as usize);
            }
            Term::Return { vals } => needed_pool = needed_pool.saturating_add(vals.len as usize),
            Term::ReturnCall { args, .. } => match site {
                InlineCallSite::Call { rets, .. } => {
                    extra_ret_vals = extra_ret_vals.saturating_add(rets.len as usize);
                    needed_pool = needed_pool
                        .saturating_add(args.len as usize)
                        .saturating_add((rets.len as usize).saturating_mul(2));
                }
                InlineCallSite::TailCall => {
                    needed_pool = needed_pool.saturating_add(args.len as usize);
                }
            },
            Term::ReturnCallIndirect { .. }
            | Term::CallCatch { .. }
            | Term::CallIndirectCatch { .. }
            | Term::ThrowActive => {
                return Err("x64: cannot inline indirect tail-calling or EH callee".into());
            }
            Term::BrTable { .. } | Term::Unreachable => {}
        }
    }
    if caller
        .val_tys
        .len()
        .saturating_add(callee.val_tys.len())
        .saturating_add(extra_ret_vals)
        > MAX_IR_VALS_PER_FN
    {
        return Err("x64: inline val limit".into());
    }
    let extra_blocks = usize::from(matches!(site, InlineCallSite::Call { .. }));
    if caller
        .blocks
        .len()
        .saturating_add(callee.blocks.len())
        .saturating_add(extra_blocks)
        > MAX_BLOCKS_PER_FN
    {
        return Err("x64: inline block limit".into());
    }
    if !callee_has_inlinable_ops(callee) {
        return Err("x64: cannot inline EH/PGO callee".into());
    }
    if caller.val_pool.len().saturating_add(needed_pool) > MAX_VAL_POOL_PER_FN {
        return Err("x64: inline val_pool limit".into());
    }

    caller.val_tys.extend_from_slice(&callee.val_tys);
    caller.v128_consts.extend_from_slice(&callee.v128_consts);
    if callee.uses_gc {
        if !caller.uses_gc {
            caller.uses_gc = true;
            caller
                .val_ref_kinds
                .resize(base_val as usize, crate::x64::ir::ValRefKind::None);
        }
        if callee.val_ref_kinds.len() == callee.val_tys.len() {
            caller
                .val_ref_kinds
                .extend_from_slice(&callee.val_ref_kinds);
        } else {
            caller
                .val_ref_kinds
                .resize(caller.val_tys.len(), crate::x64::ir::ValRefKind::None);
        }
    } else if caller.uses_gc {
        caller
            .val_ref_kinds
            .resize(caller.val_tys.len(), crate::x64::ir::ValRefKind::None);
    }

    let cont_bb = match site {
        InlineCallSite::Call { inst_idx, rets } => {
            // Split caller block at `inst_idx`:
            let ret_vals: Vec<Val> = caller.pool_slice(rets).to_vec();
            let tail_insts = caller.blocks[call_bb].insts.split_off(inst_idx + 1);
            caller.blocks[call_bb].insts.pop(); // remove Op::Call
            let orig_term = std::mem::replace(&mut caller.blocks[call_bb].term, Term::Unreachable);

            let cont_bb = BlockId(caller.blocks.len() as u32);
            caller.blocks.push(Block {
                params: ret_vals,
                insts: tail_insts,
                term: orig_term,
                is_loop_header: false,
                preds: 0,
            });
            Some(cont_bb)
        }
        InlineCallSite::TailCall => {
            caller.blocks[call_bb].term = Term::Unreachable;
            None
        }
    };

    let base_bb = caller.blocks.len() as u32;
    let map_v = |v: Val| Val(base_val + v.0);
    let map_b = |b: BlockId| BlockId(base_bb + b.0);
    let map_range = |pool: &mut Vec<Val>, src_pool: &[Val], r: ValRange| -> Res<ValRange> {
        if r.len == 0 {
            return Ok(ValRange::EMPTY);
        }
        let start = pool.len();
        if start + r.len as usize > MAX_VAL_POOL_PER_FN {
            return Err("x64: inline val_pool limit".into());
        }
        for &v in &src_pool[r.start as usize..r.start as usize + r.len as usize] {
            pool.push(map_v(v));
        }
        Ok(ValRange {
            start: start as u32,
            len: r.len,
        })
    };

    // Clone br_tables with remapped targets and arg ranges.
    for td in &callee.br_tables {
        let mut targets = Vec::with_capacity(td.targets.len());
        let mut unique_edges = Vec::with_capacity(td.unique_edges.len());
        let mut edge_map: HashMap<(BlockId, u32, u32), (BlockId, ValRange)> = fx_map();
        let mut map_edge =
            |e: (BlockId, ValRange), pool: &mut Vec<Val>| -> Res<(BlockId, ValRange)> {
                let key = (e.0, e.1.start, e.1.len);
                if let Some(&mapped) = edge_map.get(&key) {
                    return Ok(mapped);
                }
                let nr = map_range(pool, &callee.val_pool, e.1)?;
                let res = (map_b(e.0), nr);
                edge_map.insert(key, res);
                unique_edges.push(res);
                Ok(res)
            };
        for &e in &td.targets {
            targets.push(map_edge(e, &mut caller.val_pool)?);
        }
        let default = map_edge(td.default, &mut caller.val_pool)?;
        caller.br_tables.push(BrTableData {
            targets,
            default,
            unique_edges,
        });
    }

    // Clone callee blocks, remapping Val, BlockId, v128_consts, br_tables, and replacing Return -> Jump(cont_bb).
    for cb in &callee.blocks {
        let params: Vec<Val> = cb.params.iter().map(|&v| map_v(v)).collect();
        let mut insts = Vec::with_capacity(cb.insts.len());
        for inst in &cb.insts {
            let res = inst.res.map(map_v);
            let op = match inst.op {
                Op::ConstI32(c) => Op::ConstI32(c),
                Op::ConstI64(c) => Op::ConstI64(c),
                Op::ConstF32(c) => Op::ConstF32(c),
                Op::ConstF64(c) => Op::ConstF64(c),
                Op::ConstV128(idx) => Op::ConstV128(base_v128 + idx),
                Op::Copy(a) => Op::Copy(map_v(a)),
                Op::I32Eqz(a) => Op::I32Eqz(map_v(a)),
                Op::I64Eqz(a) => Op::I64Eqz(map_v(a)),
                Op::I32Clz(a) => Op::I32Clz(map_v(a)),
                Op::I32Ctz(a) => Op::I32Ctz(map_v(a)),
                Op::I32Popcnt(a) => Op::I32Popcnt(map_v(a)),
                Op::I64Clz(a) => Op::I64Clz(map_v(a)),
                Op::I64Ctz(a) => Op::I64Ctz(map_v(a)),
                Op::I64Popcnt(a) => Op::I64Popcnt(map_v(a)),
                Op::I32WrapI64(a) => Op::I32WrapI64(map_v(a)),
                Op::I64ExtendI32S(a) => Op::I64ExtendI32S(map_v(a)),
                Op::I64ExtendI32U(a) => Op::I64ExtendI32U(map_v(a)),
                Op::I32Extend8S(a) => Op::I32Extend8S(map_v(a)),
                Op::I32Extend16S(a) => Op::I32Extend16S(map_v(a)),
                Op::I64Extend8S(a) => Op::I64Extend8S(map_v(a)),
                Op::I64Extend16S(a) => Op::I64Extend16S(map_v(a)),
                Op::I64Extend32S(a) => Op::I64Extend32S(map_v(a)),
                Op::I32Bin(o, a, b) => Op::I32Bin(o, map_v(a), map_v(b)),
                Op::I64Bin(o, a, b) => Op::I64Bin(o, map_v(a), map_v(b)),
                Op::I32BinImm(o, a, imm) => Op::I32BinImm(o, map_v(a), imm),
                Op::I64BinImm(o, a, imm) => Op::I64BinImm(o, map_v(a), imm),
                Op::AddScaled {
                    is64,
                    base,
                    idx,
                    shift,
                    disp,
                } => Op::AddScaled {
                    is64,
                    base: map_v(base),
                    idx: map_v(idx),
                    shift,
                    disp,
                },
                Op::I32Cmp(o, a, b) => Op::I32Cmp(o, map_v(a), map_v(b)),
                Op::I32CmpImm(o, a, imm) => Op::I32CmpImm(o, map_v(a), imm),
                Op::I64Cmp(o, a, b) => Op::I64Cmp(o, map_v(a), map_v(b)),
                Op::I64CmpImm(o, a, imm) => Op::I64CmpImm(o, map_v(a), imm),
                Op::F32Cmp(o, a, b) => Op::F32Cmp(o, map_v(a), map_v(b)),
                Op::F64Cmp(o, a, b) => Op::F64Cmp(o, map_v(a), map_v(b)),
                Op::F32Un(o, a) => Op::F32Un(o, map_v(a)),
                Op::F64Un(o, a) => Op::F64Un(o, map_v(a)),
                Op::F32Bin(o, a, b) => Op::F32Bin(o, map_v(a), map_v(b)),
                Op::F64Bin(o, a, b) => Op::F64Bin(o, map_v(a), map_v(b)),
                Op::F32DemoteF64(a) => Op::F32DemoteF64(map_v(a)),
                Op::F64PromoteF32(a) => Op::F64PromoteF32(map_v(a)),
                Op::F32ConvertI32S(a) => Op::F32ConvertI32S(map_v(a)),
                Op::F32ConvertI32U(a) => Op::F32ConvertI32U(map_v(a)),
                Op::F32ConvertI64S(a) => Op::F32ConvertI64S(map_v(a)),
                Op::F32ConvertI64U(a) => Op::F32ConvertI64U(map_v(a)),
                Op::F64ConvertI32S(a) => Op::F64ConvertI32S(map_v(a)),
                Op::F64ConvertI32U(a) => Op::F64ConvertI32U(map_v(a)),
                Op::F64ConvertI64S(a) => Op::F64ConvertI64S(map_v(a)),
                Op::F64ConvertI64U(a) => Op::F64ConvertI64U(map_v(a)),
                Op::I32ReinterpretF32(a) => Op::I32ReinterpretF32(map_v(a)),
                Op::I64ReinterpretF64(a) => Op::I64ReinterpretF64(map_v(a)),
                Op::F32ReinterpretI32(a) => Op::F32ReinterpretI32(map_v(a)),
                Op::F64ReinterpretI64(a) => Op::F64ReinterpretI64(map_v(a)),
                Op::Trunc(t, a) => Op::Trunc(t, map_v(a)),
                Op::Select { cond, a, b } => Op::Select {
                    cond: map_v(cond),
                    a: map_v(a),
                    b: map_v(b),
                },
                Op::CmpSelect { kind, a, b, tv, fv } => Op::CmpSelect {
                    kind,
                    a: map_v(a),
                    b: map_v(b),
                    tv: map_v(tv),
                    fv: map_v(fv),
                },
                Op::GlobalGet(g) => Op::GlobalGet(g),
                Op::GlobalSet(g, a) => Op::GlobalSet(g, map_v(a)),
                Op::TableGet { table, idx } => Op::TableGet {
                    table,
                    idx: map_v(idx),
                },
                Op::TableSet { table, idx, val } => Op::TableSet {
                    table,
                    idx: map_v(idx),
                    val: map_v(val),
                },
                Op::BoundsCheck {
                    addr,
                    end_off,
                    for_bulk,
                } => Op::BoundsCheck {
                    addr: map_v(addr),
                    end_off,
                    for_bulk,
                },
                Op::Load {
                    kind,
                    addr,
                    offset,
                    checked,
                } => Op::Load {
                    kind,
                    addr: map_v(addr),
                    offset,
                    checked,
                },
                Op::LoadScaled {
                    kind,
                    addr,
                    scale,
                    offset,
                } => Op::LoadScaled {
                    kind,
                    addr: map_v(addr),
                    scale,
                    offset,
                },
                Op::Store {
                    kind,
                    addr,
                    val,
                    offset,
                    checked,
                } => Op::Store {
                    kind,
                    addr: map_v(addr),
                    val: map_v(val),
                    offset,
                    checked,
                },
                Op::StoreScaled {
                    kind,
                    addr,
                    val,
                    scale,
                    offset,
                } => Op::StoreScaled {
                    kind,
                    addr: map_v(addr),
                    val: map_v(val),
                    scale,
                    offset,
                },
                Op::V128LoadLane {
                    width,
                    addr,
                    vec,
                    offset,
                    lane,
                    checked,
                } => Op::V128LoadLane {
                    width,
                    addr: map_v(addr),
                    vec: map_v(vec),
                    offset,
                    lane,
                    checked,
                },
                Op::V128StoreLane {
                    width,
                    addr,
                    vec,
                    offset,
                    lane,
                    checked,
                } => Op::V128StoreLane {
                    width,
                    addr: map_v(addr),
                    vec: map_v(vec),
                    offset,
                    lane,
                    checked,
                },
                Op::MemSize => Op::MemSize,
                Op::MemSizeIdx(m) => Op::MemSizeIdx(m),
                Op::MemByteLen(m) => Op::MemByteLen(m),
                Op::MemGrow(a) => Op::MemGrow(map_v(a)),
                Op::MemGrowIdx { mem, delta } => Op::MemGrowIdx {
                    mem,
                    delta: map_v(delta),
                },
                Op::LoadMem {
                    mem,
                    kind,
                    addr,
                    offset,
                    checked,
                } => Op::LoadMem {
                    mem,
                    kind,
                    addr: map_v(addr),
                    offset,
                    checked,
                },
                Op::StoreMem {
                    mem,
                    kind,
                    addr,
                    val,
                    offset,
                } => Op::StoreMem {
                    mem,
                    kind,
                    addr: map_v(addr),
                    val: map_v(val),
                    offset,
                },
                Op::V128LoadLaneMem {
                    mem,
                    width,
                    addr,
                    vec,
                    offset,
                    lane,
                } => Op::V128LoadLaneMem {
                    mem,
                    width,
                    addr: map_v(addr),
                    vec: map_v(vec),
                    offset,
                    lane,
                },
                Op::V128StoreLaneMem {
                    mem,
                    width,
                    addr,
                    vec,
                    offset,
                    lane,
                } => Op::V128StoreLaneMem {
                    mem,
                    width,
                    addr: map_v(addr),
                    vec: map_v(vec),
                    offset,
                    lane,
                },
                Op::MemCopy { dst, src, len } => Op::MemCopy {
                    dst: map_v(dst),
                    src: map_v(src),
                    len: map_v(len),
                },
                Op::MemCopyIdx {
                    dst_mem,
                    src_mem,
                    dst,
                    src,
                    len,
                } => Op::MemCopyIdx {
                    dst_mem,
                    src_mem,
                    dst: map_v(dst),
                    src: map_v(src),
                    len: map_v(len),
                },
                Op::MemFill { dst, val, len } => Op::MemFill {
                    dst: map_v(dst),
                    val: map_v(val),
                    len: map_v(len),
                },
                Op::MemFillIdx { mem, dst, val, len } => Op::MemFillIdx {
                    mem,
                    dst: map_v(dst),
                    val: map_v(val),
                    len: map_v(len),
                },
                Op::MemInit {
                    data,
                    mem,
                    dst,
                    src,
                    len,
                } => Op::MemInit {
                    data,
                    mem,
                    dst: map_v(dst),
                    src: map_v(src),
                    len: map_v(len),
                },
                Op::DataDrop(d) => Op::DataDrop(d),
                Op::TableInit {
                    elem,
                    table,
                    dst,
                    src,
                    len,
                } => Op::TableInit {
                    elem,
                    table,
                    dst: map_v(dst),
                    src: map_v(src),
                    len: map_v(len),
                },
                Op::ElemDrop(e) => Op::ElemDrop(e),
                Op::TableCopy {
                    dst_table,
                    src_table,
                    dst,
                    src,
                    len,
                } => Op::TableCopy {
                    dst_table,
                    src_table,
                    dst: map_v(dst),
                    src: map_v(src),
                    len: map_v(len),
                },
                Op::TableGrow { table, init, delta } => Op::TableGrow {
                    table,
                    init: map_v(init),
                    delta: map_v(delta),
                },
                Op::TableSize(t) => Op::TableSize(t),
                Op::TableFill {
                    table,
                    dst,
                    val,
                    len,
                } => Op::TableFill {
                    table,
                    dst: map_v(dst),
                    val: map_v(val),
                    len: map_v(len),
                },
                Op::MemCopyConst {
                    dst,
                    src,
                    len,
                    dst_checked,
                    src_checked,
                } => Op::MemCopyConst {
                    dst: map_v(dst),
                    src: map_v(src),
                    len,
                    dst_checked,
                    src_checked,
                },
                Op::MemFillConst {
                    dst,
                    val,
                    len,
                    checked,
                } => Op::MemFillConst {
                    dst: map_v(dst),
                    val: map_v(val),
                    len,
                    checked,
                },
                Op::MemByteSum {
                    base,
                    count,
                    offset,
                } => Op::MemByteSum {
                    base: map_v(base),
                    count: map_v(count),
                    offset,
                },
                Op::MemByteBlur3Div {
                    base,
                    count,
                    src_off,
                    dst_off,
                    divisor,
                } => Op::MemByteBlur3Div {
                    base: map_v(base),
                    count: map_v(count),
                    src_off,
                    dst_off,
                    divisor,
                },
                Op::F64AxpyLoop {
                    dst,
                    src,
                    count,
                    scale,
                    is_sub,
                } => Op::F64AxpyLoop {
                    dst: map_v(dst),
                    src: map_v(src),
                    count: map_v(count),
                    scale: map_v(scale),
                    is_sub,
                },
                Op::VecElemLoop {
                    kind,
                    dst,
                    src_a,
                    src_b,
                    count,
                    rhs_is_scalar,
                } => Op::VecElemLoop {
                    kind,
                    dst: map_v(dst),
                    src_a: map_v(src_a),
                    src_b: map_v(src_b),
                    count: map_v(count),
                    rhs_is_scalar,
                },
                Op::VecReduceLoop {
                    kind,
                    src_a,
                    src_b,
                    count,
                } => Op::VecReduceLoop {
                    kind,
                    src_a: map_v(src_a),
                    src_b: map_v(src_b),
                    count: map_v(count),
                },
                Op::F64x4BinMem {
                    op,
                    dst,
                    dst_off,
                    lhs,
                    lhs_off,
                    rhs,
                    rhs_off,
                    rhs_is_splat,
                } => Op::F64x4BinMem {
                    op,
                    dst: map_v(dst),
                    dst_off,
                    lhs: map_v(lhs),
                    lhs_off,
                    rhs: map_v(rhs),
                    rhs_off,
                    rhs_is_splat,
                },
                Op::Avx2ByteMask32 {
                    combine,
                    mem_a,
                    addr_a,
                    off_a,
                    checked_a,
                    vec_a,
                    mem_b,
                    addr_b,
                    off_b,
                    checked_b,
                    vec_b,
                } => Op::Avx2ByteMask32 {
                    combine,
                    mem_a,
                    addr_a: map_v(addr_a),
                    off_a,
                    checked_a,
                    vec_a: map_v(vec_a),
                    mem_b,
                    addr_b: if combine != ByteMaskCombine::None {
                        map_v(addr_b)
                    } else {
                        map_v(addr_a)
                    },
                    off_b,
                    checked_b,
                    vec_b: if combine != ByteMaskCombine::None {
                        map_v(vec_b)
                    } else {
                        map_v(vec_a)
                    },
                },
                Op::V128Splat { kind, val } => Op::V128Splat {
                    kind,
                    val: map_v(val),
                },
                Op::V128ExtractLane { kind, v, lane } => Op::V128ExtractLane {
                    kind,
                    v: map_v(v),
                    lane,
                },
                Op::V128ReplaceLane { kind, v, x, lane } => Op::V128ReplaceLane {
                    kind,
                    v: map_v(v),
                    x: map_v(x),
                    lane,
                },
                Op::V128Shuffle { a, b, lanes_idx } => Op::V128Shuffle {
                    a: map_v(a),
                    b: map_v(b),
                    lanes_idx: base_v128 + lanes_idx,
                },
                Op::V128Un { op, a } => Op::V128Un { op, a: map_v(a) },
                Op::V128Bin { op, a, b } => Op::V128Bin {
                    op,
                    a: map_v(a),
                    b: map_v(b),
                },
                Op::V128Ternary { op, a, b, c } => Op::V128Ternary {
                    op,
                    a: map_v(a),
                    b: map_v(b),
                    c: map_v(c),
                },
                Op::V128ToI32 { op, a } => Op::V128ToI32 { op, a: map_v(a) },
                Op::V128Shift { op, v, shift } => Op::V128Shift {
                    op,
                    v: map_v(v),
                    shift: map_v(shift),
                },
                Op::Call { func, args, rets } => Op::Call {
                    func,
                    args: map_range(&mut caller.val_pool, &callee.val_pool, args)?,
                    rets: map_range(&mut caller.val_pool, &callee.val_pool, rets)?,
                },
                Op::CallIndirect {
                    ci_id,
                    idx,
                    args,
                    rets,
                } => Op::CallIndirect {
                    ci_id,
                    idx: map_v(idx),
                    args: map_range(&mut caller.val_pool, &callee.val_pool, args)?,
                    rets: map_range(&mut caller.val_pool, &callee.val_pool, rets)?,
                },
                Op::FuncRef(f) => Op::FuncRef(f),
                Op::ExnAlloc { .. }
                | Op::SlpWideChain { .. }
                | Op::SimdOuterLoop { .. }
                | Op::ExnSetActive(_)
                | Op::ExnGetActive
                | Op::ExnClearActive
                | Op::ExnGetTag(_)
                | Op::TagId(_)
                | Op::ExnGetPayload { .. }
                | Op::PgoFuncEnter(_)
                | Op::PgoRecordCi { .. } => {
                    unreachable!("EH/PGO-gen callee excluded by is_inlinable_ir")
                }
                Op::GcNull => Op::GcNull,
                Op::ExternNull => Op::ExternNull,
                Op::GcConstI31(c) => Op::GcConstI31(c),
                Op::ExternConstI31(c) => Op::ExternConstI31(c),
                Op::RefEq(a, b) => Op::RefEq(map_v(a), map_v(b)),
                Op::RefI31(a) => Op::RefI31(map_v(a)),
                Op::I31GetS(a) => Op::I31GetS(map_v(a)),
                Op::I31GetU(a) => Op::I31GetU(map_v(a)),
                Op::AnyConvertExtern(a) => Op::AnyConvertExtern(map_v(a)),
                Op::ExternConvertAny(a) => Op::ExternConvertAny(map_v(a)),
                Op::StructNew { ty, fields } => Op::StructNew {
                    ty,
                    fields: map_range(&mut caller.val_pool, &callee.val_pool, fields)?,
                },
                Op::StructNewDefault(ty) => Op::StructNewDefault(ty),
                Op::StructNewDesc { ty, desc, fields } => Op::StructNewDesc {
                    ty,
                    desc: map_v(desc),
                    fields: map_range(&mut caller.val_pool, &callee.val_pool, fields)?,
                },
                Op::StructNewDefaultDesc { ty, desc } => Op::StructNewDefaultDesc {
                    ty,
                    desc: map_v(desc),
                },
                Op::RefGetDesc { ty, obj } => Op::RefGetDesc {
                    ty,
                    obj: map_v(obj),
                },
                Op::StructGet {
                    ty,
                    field,
                    kind,
                    obj,
                } => Op::StructGet {
                    ty,
                    field,
                    kind,
                    obj: map_v(obj),
                },
                Op::StructSet {
                    ty,
                    field,
                    obj,
                    val,
                } => Op::StructSet {
                    ty,
                    field,
                    obj: map_v(obj),
                    val: map_v(val),
                },
                Op::ArrayNew { ty, init, len } => Op::ArrayNew {
                    ty,
                    init: map_v(init),
                    len: map_v(len),
                },
                Op::ArrayNewDefault { ty, len } => Op::ArrayNewDefault {
                    ty,
                    len: map_v(len),
                },
                Op::ArrayNewFixed { ty, elems } => Op::ArrayNewFixed {
                    ty,
                    elems: map_range(&mut caller.val_pool, &callee.val_pool, elems)?,
                },
                Op::ArrayNewData { ty, data, src, len } => Op::ArrayNewData {
                    ty,
                    data,
                    src: map_v(src),
                    len: map_v(len),
                },
                Op::ArrayNewElem { ty, elem, src, len } => Op::ArrayNewElem {
                    ty,
                    elem,
                    src: map_v(src),
                    len: map_v(len),
                },
                Op::ArrayGet {
                    ty,
                    kind,
                    arr,
                    idx,
                    checked,
                } => Op::ArrayGet {
                    ty,
                    kind,
                    arr: map_v(arr),
                    idx: map_v(idx),
                    checked,
                },
                Op::ArraySet {
                    ty,
                    arr,
                    idx,
                    val,
                    checked,
                } => Op::ArraySet {
                    ty,
                    arr: map_v(arr),
                    idx: map_v(idx),
                    val: map_v(val),
                    checked,
                },
                Op::ArrayLen(a) => Op::ArrayLen(map_v(a)),
                Op::ArrayFill {
                    ty,
                    arr,
                    dst,
                    val,
                    len,
                } => Op::ArrayFill {
                    ty,
                    arr: map_v(arr),
                    dst: map_v(dst),
                    val: map_v(val),
                    len: map_v(len),
                },
                Op::ArrayCopy {
                    dst_ty,
                    src_ty,
                    dst,
                    dst_off,
                    src,
                    src_off,
                    len,
                } => Op::ArrayCopy {
                    dst_ty,
                    src_ty,
                    dst: map_v(dst),
                    dst_off: map_v(dst_off),
                    src: map_v(src),
                    src_off: map_v(src_off),
                    len: map_v(len),
                },
                Op::ArrayInitData {
                    ty,
                    data,
                    arr,
                    dst,
                    src,
                    len,
                } => Op::ArrayInitData {
                    ty,
                    data,
                    arr: map_v(arr),
                    dst: map_v(dst),
                    src: map_v(src),
                    len: map_v(len),
                },
                Op::ArrayInitElem {
                    ty,
                    elem,
                    arr,
                    dst,
                    src,
                    len,
                } => Op::ArrayInitElem {
                    ty,
                    elem,
                    arr: map_v(arr),
                    dst: map_v(dst),
                    src: map_v(src),
                    len: map_v(len),
                },
                Op::RefTest {
                    val,
                    nullable,
                    heap,
                } => Op::RefTest {
                    val: map_v(val),
                    nullable,
                    heap,
                },
                Op::RefCast {
                    val,
                    nullable,
                    heap,
                } => Op::RefCast {
                    val: map_v(val),
                    nullable,
                    heap,
                },
                Op::RefTestDescEq {
                    val,
                    desc,
                    nullable,
                    heap,
                } => Op::RefTestDescEq {
                    val: map_v(val),
                    desc: map_v(desc),
                    nullable,
                    heap,
                },
                Op::RefCastDescEq {
                    val,
                    desc,
                    nullable,
                    heap,
                } => Op::RefCastDescEq {
                    val: map_v(val),
                    desc: map_v(desc),
                    nullable,
                    heap,
                },
                Op::AtomicFence => Op::AtomicFence,
                Op::AtomicLoad {
                    mem,
                    width,
                    res_ty,
                    addr,
                    offset,
                } => Op::AtomicLoad {
                    mem,
                    width,
                    res_ty,
                    addr: map_v(addr),
                    offset,
                },
                Op::AtomicStore {
                    mem,
                    width,
                    addr,
                    val,
                    offset,
                } => Op::AtomicStore {
                    mem,
                    width,
                    addr: map_v(addr),
                    val: map_v(val),
                    offset,
                },
                Op::AtomicRmw {
                    mem,
                    op,
                    width,
                    res_ty,
                    addr,
                    val,
                    offset,
                } => Op::AtomicRmw {
                    mem,
                    op,
                    width,
                    res_ty,
                    addr: map_v(addr),
                    val: map_v(val),
                    offset,
                },
                Op::AtomicCmpxchg {
                    mem,
                    width,
                    res_ty,
                    addr,
                    expected,
                    replacement,
                    offset,
                } => Op::AtomicCmpxchg {
                    mem,
                    width,
                    res_ty,
                    addr: map_v(addr),
                    expected: map_v(expected),
                    replacement: map_v(replacement),
                    offset,
                },
                Op::AtomicWait {
                    mem,
                    is_64,
                    addr,
                    expected,
                    timeout,
                    offset,
                } => Op::AtomicWait {
                    mem,
                    is_64,
                    addr: map_v(addr),
                    expected: map_v(expected),
                    timeout: map_v(timeout),
                    offset,
                },
                Op::AtomicNotify {
                    mem,
                    addr,
                    count,
                    offset,
                } => Op::AtomicNotify {
                    mem,
                    addr: map_v(addr),
                    count: map_v(count),
                    offset,
                },
                Op::CiCheckTarget {
                    ci_id,
                    idx,
                    expected_func,
                } => Op::CiCheckTarget {
                    ci_id,
                    idx: map_v(idx),
                    expected_func,
                },
                Op::ContNew { .. }
                | Op::ContBind { .. }
                | Op::ContSuspend { .. }
                | Op::ContSwitch { .. }
                | Op::ContResume { .. }
                | Op::ContReadResult { .. } => {
                    unreachable!("continuation ops excluded from inline")
                }
                Op::Trap(code) => Op::Trap(code),
            };
            insts.push(Inst { res, op });
        }
        let term = match cb.term {
            Term::Jump { target, args } => Term::Jump {
                target: map_b(target),
                args: map_range(&mut caller.val_pool, &callee.val_pool, args)?,
            },
            Term::BranchIf {
                cond,
                then_bb,
                then_args,
                else_bb,
                else_args,
            } => Term::BranchIf {
                cond: map_v(cond),
                then_bb: map_b(then_bb),
                then_args: map_range(&mut caller.val_pool, &callee.val_pool, then_args)?,
                else_bb: map_b(else_bb),
                else_args: map_range(&mut caller.val_pool, &callee.val_pool, else_args)?,
            },
            Term::CmpBranch {
                kind,
                a,
                b,
                then_bb,
                then_args,
                else_bb,
                else_args,
            } => Term::CmpBranch {
                kind,
                a: map_v(a),
                b: map_v(b),
                then_bb: map_b(then_bb),
                then_args: map_range(&mut caller.val_pool, &callee.val_pool, then_args)?,
                else_bb: map_b(else_bb),
                else_args: map_range(&mut caller.val_pool, &callee.val_pool, else_args)?,
            },
            Term::BrTable { idx, table_idx } => Term::BrTable {
                idx: map_v(idx),
                table_idx: base_bt + table_idx,
            },
            Term::Return { vals } => {
                let mapped_vals = map_range(&mut caller.val_pool, &callee.val_pool, vals)?;
                if let Some(cont_bb) = cont_bb {
                    Term::Jump {
                        target: cont_bb,
                        args: mapped_vals,
                    }
                } else {
                    Term::Return { vals: mapped_vals }
                }
            }
            Term::ReturnCall { func, args } => {
                let mapped_args = map_range(&mut caller.val_pool, &callee.val_pool, args)?;
                if let Some(cont_bb) = cont_bb {
                    let cont_params = caller.blocks[cont_bb.0 as usize].params.clone();
                    let mut fresh_rets = Vec::with_capacity(cont_params.len());
                    for orig_rv in cont_params {
                        let ty = caller.val_tys[orig_rv.0 as usize];
                        let nv = caller.push_val(ty);
                        if caller.uses_gc {
                            let rk = caller.val_ref_kind(orig_rv);
                            caller.val_ref_kinds[nv.0 as usize] = rk;
                        }
                        fresh_rets.push(nv);
                    }
                    let call_rets_r = caller.push_pool(&fresh_rets)?;
                    let jump_args_r = caller.push_pool(&fresh_rets)?;
                    insts.push(Inst {
                        res: None,
                        op: Op::Call {
                            func,
                            args: mapped_args,
                            rets: call_rets_r,
                        },
                    });
                    Term::Jump {
                        target: cont_bb,
                        args: jump_args_r,
                    }
                } else {
                    Term::ReturnCall {
                        func,
                        args: mapped_args,
                    }
                }
            }
            Term::ReturnCallIndirect { .. }
            | Term::CallCatch { .. }
            | Term::CallIndirectCatch { .. }
            | Term::ThrowActive => {
                unreachable!("indirect tail-calling or EH callee excluded above")
            }
            Term::Unreachable => Term::Unreachable,
        };
        caller.blocks.push(Block {
            params,
            insts,
            term,
            is_loop_header: false,
            preds: 0,
        });
    }

    caller.blocks[call_bb].term = Term::Jump {
        target: BlockId(base_bb),
        args: call_args,
    };
    caller.early_pruned = 0;
    Ok(())
}

/// Execution mode for `inline_small_helpers_subset`, distinguishing cold non-cache builds,
/// cold builds capturing optional incremental cache metadata (where core inlining must run
/// exactly once and never retry on partially mutated IR), and speculative warm builds on
/// disposable IR clones (where any OOM cleanly aborts speculation via `Ok(None)`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum InlineMode {
    ColdNoCache,
    ColdCaptureCache,
    WarmSpeculative,
}

/// Per-function tracking produced by `inline_small_helpers_subset` for incremental caching.
pub struct InlineTrack {
    pub inlined_callees: Vec<Vec<u32>>,
    pub added_insts: Vec<u32>,
    pub was_inlinable: Vec<bool>,
    pub hit_module_cap: bool,
    /// `false` if optional cache-tracking metadata could not be allocated under memory pressure.
    pub tracking_complete: bool,
}

/// Budgeted bottom-up helper inlining across the module (or a dirty/cone subset when `irs[bi]`
/// is `Some` only for active functions), supporting general, loop-call-site, and single-call-site
/// thresholds and returning exact per-function inline tracking.
/// - `InlineMode::WarmSpeculative`: any OOM returns `Ok(None)` so the caller discards its
///   disposable `work_irs` and retries cold.
/// - `InlineMode::ColdCaptureCache`: tracking-only OOM disables tracking (`tracking_complete = false`)
///   and completes the exact single deterministic inlining pass without mutating and retrying;
///   core inlining OOM returns `Err(...)`.
/// - `InlineMode::ColdNoCache`: no tracking allocations; core inlining OOM returns `Err(...)`.
#[allow(dead_code, clippy::too_many_arguments)]
pub fn inline_small_helpers_subset(
    irs: &mut [Option<IrFunc>],
    in_cycle: &[bool],
    topo_bottom_up: &[usize],
    total_call_counts: &[u32],
    module: &X64Module,
    initial_added_insts: usize,
    mode: InlineMode,
    budget: Option<&CompileBudget>,
) -> Res<Option<InlineTrack>> {
    inline_small_helpers_subset_parallel(
        irs,
        in_cycle,
        topo_bottom_up,
        total_call_counts,
        module,
        initial_added_insts,
        mode,
        1,
        budget,
    )
}

struct CallerInlineOutcome {
    caller_insts: usize,
    caller_added: usize,
    did_inline: bool,
    hit_module_cap: bool,
    inlined: Vec<u32>,
    track_ok: bool,
    became_inlinable: bool,
}

const PGO_HOT_INLINE_CALLEE_INSTS: usize = 128;
const PGO_HOT_INLINE_CALLEE_BLOCKS: usize = 16;
const PGO_HOT_INLINE_CALLEE_VALS: usize = 256;
const PGO_HOT_INLINE_ADDED_PER_CALLER: usize = 512;
const PGO_HOT_INLINE_CALLER_INSTS: usize = 2048;
const PGO_COLD_INLINE_CALLEE_INSTS: usize = 8;

#[allow(clippy::too_many_arguments)]
fn inline_single_caller(
    caller_ir: &mut IrFunc,
    caller_bi: usize,
    caller_init_insts: usize,
    irs_ro: &[Option<IrFunc>],
    inst_counts: &[usize],
    in_cycle: &[bool],
    ext_ref: &[bool],
    total_call_counts: &[u32],
    inlined_ro: &[Vec<u32>],
    n_imports: usize,
    n_defs: usize,
    max_total_add: usize,
    mut track_ok: bool,
    warm: bool,
    pgo: Option<&crate::pgo::PgoProfile>,
    optimize_for_size: bool,
    squid_cold: &[bool],
    budget: Option<&CompileBudget>,
) -> Res<Option<CallerInlineOutcome>> {
    let caller_is_hot = pgo.is_some_and(|p| p.is_hot_func(caller_bi));
    let caller_is_cold = pgo.is_some_and(|p| p.is_cold_func(caller_bi))
        || squid_cold.get(caller_bi).copied().unwrap_or(false);
    // Per-block edge temperature from WTPGO2 (`1` = hot edge, `-1` = cold edge, `0` = neutral).
    // Newly cloned / split blocks inherit their call-site block's temperature.
    let mut block_edge_temp: Option<Vec<i8>> =
        pgo.filter(|p| p.has_func_edges(caller_bi as u32)).map(|p| {
            (0..caller_ir.blocks.len())
                .map(|b| {
                    if p.is_cold_edge_site(caller_bi as u32, b as u32) {
                        -1i8
                    } else if p.is_hot_edge_site(caller_bi as u32, b as u32) {
                        1i8
                    } else {
                        0i8
                    }
                })
                .collect()
        });
    let mut caller_insts = caller_init_insts;
    let mut caller_in_loop: Option<Vec<bool>> = None;
    let mut caller_const_nz: Option<Vec<bool>> = None;
    let mut caller_added = 0usize;
    let mut did_inline = false;
    let mut hit_module_cap = false;
    let mut local_inlined: Vec<u32> = Vec::new();
    let mut inline_steps = 0usize;

    let mut bi = 0usize;
    while bi < caller_ir.blocks.len() {
        let edge_temp = block_edge_temp
            .as_ref()
            .and_then(|v| v.get(bi).copied())
            .unwrap_or(0);
        let edge_hot = edge_temp > 0;
        let edge_cold = edge_temp < 0;
        let site_is_hot = (caller_is_hot || edge_hot) && !edge_cold;
        let site_is_cold = caller_is_cold || edge_cold;
        let mut split_block = false;
        let mut ii = 0usize;
        while ii < caller_ir.blocks[bi].insts.len() {
            inline_steps += 1;
            if let Some(bg) = budget
                && (inline_steps & 4095) == 0
            {
                bg.check_deadline()?;
            }
            if caller_added >= max_total_add {
                hit_module_cap = true;
                break;
            }
            let max_added_cap = if site_is_hot {
                INLINE_MAX_CONST_DIV_ADDED_PER_CALLER.max(PGO_HOT_INLINE_ADDED_PER_CALLER)
            } else if optimize_for_size {
                12
            } else {
                INLINE_MAX_CONST_DIV_ADDED_PER_CALLER
            };
            let max_caller_cap = if site_is_hot {
                INLINE_MAX_CONST_DIV_CALLER_INSTS.max(PGO_HOT_INLINE_CALLER_INSTS)
            } else {
                INLINE_MAX_CONST_DIV_CALLER_INSTS
            };
            if caller_added >= max_added_cap || caller_insts >= max_caller_cap {
                break;
            }
            let Op::Call { func, args, rets } = caller_ir.blocks[bi].insts[ii].op else {
                ii += 1;
                continue;
            };
            let f = func as usize;
            if f < n_imports {
                ii += 1;
                continue;
            }
            let callee_bi = f - n_imports;
            if callee_bi == caller_bi
                || callee_bi >= n_defs
                || in_cycle[callee_bi]
                || squid_cold.get(callee_bi).copied().unwrap_or(false)
            {
                ii += 1;
                continue;
            }
            let Some(callee_ir) = irs_ro[callee_bi].as_ref() else {
                ii += 1;
                continue;
            };
            let c_insts = inst_counts[callee_bi];
            let c_blocks = callee_ir.blocks.len();
            let c_vals = callee_ir.val_tys.len();
            if site_is_cold && c_insts > PGO_COLD_INLINE_CALLEE_INSTS {
                ii += 1;
                continue;
            }
            let pgo_hot_pair = !edge_cold
                && ((caller_is_hot && pgo.is_some_and(|p| p.is_hot_func(callee_bi))) || edge_hot);
            let hard_max_insts = if pgo_hot_pair {
                INLINE_MAX_CONST_DIV_CALLEE_INSTS.max(PGO_HOT_INLINE_CALLEE_INSTS)
            } else {
                INLINE_MAX_CONST_DIV_CALLEE_INSTS
            };
            let hard_max_blocks = if pgo_hot_pair {
                INLINE_MAX_CONST_DIV_CALLEE_BLOCKS.max(PGO_HOT_INLINE_CALLEE_BLOCKS)
            } else {
                INLINE_MAX_CONST_DIV_CALLEE_BLOCKS
            };
            let hard_max_vals = if pgo_hot_pair {
                INLINE_MAX_CONST_DIV_CALLEE_VALS.max(PGO_HOT_INLINE_CALLEE_VALS)
            } else {
                INLINE_MAX_CONST_DIV_CALLEE_VALS
            };
            // Reject obviously oversized or non-inlinable callees BEFORE computing `try_compute_in_loop_blocks`!
            if !caller_can_inline_br_tables(caller_ir, callee_ir)
                || c_insts > hard_max_insts
                || c_blocks > hard_max_blocks
                || c_vals > hard_max_vals
                || caller_ir.blocks.len() + c_blocks + 1 > INLINE_MAX_CONST_DIV_CALLER_BLOCKS
                || caller_ir.val_tys.len() + c_vals > INLINE_MAX_CONST_DIV_CALLER_VALS
                || !callee_has_inlinable_ops(callee_ir)
            {
                ii += 1;
                continue;
            }
            let qualifies_pgo_hot = pgo_hot_pair
                && caller_added < PGO_HOT_INLINE_ADDED_PER_CALLER
                && caller_insts < PGO_HOT_INLINE_CALLER_INSTS
                && c_insts <= PGO_HOT_INLINE_CALLEE_INSTS
                && c_blocks <= PGO_HOT_INLINE_CALLEE_BLOCKS
                && c_vals <= PGO_HOT_INLINE_CALLEE_VALS;
            // Originals are emitted even after all their callsites disappear. Outside hot
            // PGO pairs, require the cloned work to be cheaper than the removed call.
            if optimize_for_size && !qualifies_pgo_hot {
                let single_site =
                    !ext_ref[callee_bi] && total_call_counts.get(callee_bi).copied() == Some(1);
                let tiny = c_blocks == 1
                    && callee_ir.params.len() <= 2
                    && callee_ir.result_tys.len() <= 1
                    && (c_insts == 0
                        || (single_site
                            && c_insts == 1
                            && matches!(
                                callee_ir.blocks[0].insts[0].op,
                                Op::ConstI32(_) | Op::Copy(_) | Op::I32WrapI64(_)
                            )));
                if !tiny || caller_added >= 12 {
                    ii += 1;
                    continue;
                }
            }
            let caller_fits_standard = caller_added < INLINE_MAX_ADDED_PER_CALLER
                && caller_insts < INLINE_MAX_CALLER_INSTS
                && caller_ir.blocks.len() + c_blocks < INLINE_MAX_CALLER_BLOCKS
                && caller_ir.val_tys.len() + c_vals <= INLINE_MAX_CALLER_VALS;
            let fits_single_cap = caller_fits_standard
                && c_insts <= INLINE_MAX_SINGLE_CALLEE_INSTS
                && c_blocks <= INLINE_MAX_SINGLE_CALLEE_BLOCKS
                && c_vals <= INLINE_MAX_SINGLE_CALLEE_VALS;
            let div_param_mask = if !fits_single_cap && !qualifies_pgo_hot {
                let m = callee_div_rem_param_mask(callee_ir);
                if m == 0 {
                    ii += 1;
                    continue;
                }
                m
            } else {
                0
            };
            let is_single_site = fits_single_cap
                && !ext_ref[callee_bi]
                && total_call_counts.get(callee_bi).copied().unwrap_or(0) == 1;
            let block_in_loop = if is_single_site || qualifies_pgo_hot {
                false
            } else if fits_single_cap
                && c_insts <= INLINE_MAX_CALLEE_INSTS
                && c_blocks <= INLINE_MAX_CALLEE_BLOCKS
                && c_vals <= INLINE_MAX_CALLEE_VALS
            {
                // Already fits normal (non-loop) inline thresholds — skip loop detection unless
                // we actually inline (handled below for `caller_in_loop` tracking).
                false
            } else {
                if caller_in_loop.is_none() {
                    let has_loop = caller_ir.blocks.iter().any(|b| b.is_loop_header);
                    let v = if !has_loop {
                        Vec::new()
                    } else {
                        let Some(v) = try_compute_in_loop_blocks(caller_ir) else {
                            if warm {
                                return Ok(None);
                            }
                            return Err(
                                "x64: out of memory computing loop blocks during inlining".into()
                            );
                        };
                        v
                    };
                    caller_in_loop = Some(v);
                }
                caller_in_loop
                    .as_ref()
                    .and_then(|v| v.get(bi).copied())
                    .unwrap_or(false)
            };
            let qualifies_standard = qualifies_pgo_hot
                || if caller_fits_standard {
                    let (max_insts, max_blocks, max_vals) = if is_single_site {
                        (
                            INLINE_MAX_SINGLE_CALLEE_INSTS,
                            INLINE_MAX_SINGLE_CALLEE_BLOCKS,
                            INLINE_MAX_SINGLE_CALLEE_VALS,
                        )
                    } else if block_in_loop {
                        (
                            INLINE_MAX_LOOP_CALLEE_INSTS,
                            INLINE_MAX_LOOP_CALLEE_BLOCKS,
                            INLINE_MAX_LOOP_CALLEE_VALS,
                        )
                    } else {
                        (
                            INLINE_MAX_CALLEE_INSTS,
                            INLINE_MAX_CALLEE_BLOCKS,
                            INLINE_MAX_CALLEE_VALS,
                        )
                    };
                    c_insts <= max_insts && c_blocks <= max_blocks && c_vals <= max_vals
                } else {
                    false
                };
            let qualifies_const_div = if !qualifies_standard && block_in_loop {
                let mask = if div_param_mask != 0 {
                    div_param_mask
                } else {
                    callee_div_rem_param_mask(callee_ir)
                };
                if mask != 0 {
                    let cnz = caller_const_nz.get_or_insert_with(|| {
                        let mut v = vec![false; caller_ir.val_tys.len()];
                        for obb in &caller_ir.blocks {
                            for ins in &obb.insts {
                                if let Some(r) = ins.res {
                                    match ins.op {
                                        Op::ConstI32(c) if c != 0 => v[r.0 as usize] = true,
                                        Op::ConstI64(c) if c != 0 => v[r.0 as usize] = true,
                                        _ => {}
                                    }
                                }
                            }
                        }
                        v
                    });
                    if cnz.len() < caller_ir.val_tys.len() {
                        cnz.resize(caller_ir.val_tys.len(), false);
                    }
                    caller_ir
                        .pool_slice(args)
                        .iter()
                        .enumerate()
                        .take(64)
                        .any(|(k, &av)| (mask & (1u64 << k)) != 0 && cnz[av.0 as usize])
                } else {
                    false
                }
            } else {
                false
            };
            if !qualifies_standard && !qualifies_const_div {
                ii += 1;
                continue;
            }
            // If we skipped loop detection above because the callee already qualified without loop
            // thresholds, compute `caller_in_loop` now so newly cloned blocks inherit exact loop status.
            let block_in_loop = if let Some(ref cil) = caller_in_loop {
                cil.get(bi).copied().unwrap_or(false)
            } else {
                let v = if caller_ir.blocks.iter().any(|b| b.is_loop_header) {
                    let Some(v) = try_compute_in_loop_blocks(caller_ir) else {
                        if warm {
                            return Ok(None);
                        }
                        return Err(
                            "x64: out of memory computing loop blocks during inlining".into()
                        );
                    };
                    v
                } else {
                    Vec::new()
                };
                let res = v.get(bi).copied().unwrap_or(false);
                caller_in_loop = Some(v);
                res
            };
            if let Some(ref mut cil) = caller_in_loop {
                let needed_blocks = caller_ir.blocks.len() + c_blocks + 1;
                let extra_loop_slots = needed_blocks.saturating_sub(cil.len());
                if cil.try_reserve(extra_loop_slots).is_err() {
                    if warm {
                        return Ok(None);
                    }
                    return Err("x64: out of memory extending loop blocks during inlining".into());
                }
            }
            let ok = clone_callee_into_caller(
                caller_ir,
                callee_ir,
                bi,
                InlineCallSite::Call { inst_idx: ii, rets },
                args,
            )
            .is_ok();
            if ok {
                let new_blocks_len = caller_ir.blocks.len();
                if let Some(ref mut cil) = caller_in_loop {
                    cil.resize(new_blocks_len, block_in_loop);
                }
                if let Some(ref mut bet) = block_edge_temp {
                    bet.resize(new_blocks_len, edge_temp);
                }
                let cost = c_insts.max(1);
                caller_insts += cost;
                caller_added += cost;
                did_inline = true;
                split_block = true;
                if track_ok {
                    let src = &inlined_ro[callee_bi];
                    if local_inlined.try_reserve(1 + src.len()).is_ok() {
                        local_inlined.push(callee_bi as u32);
                        local_inlined.extend_from_slice(src);
                    } else {
                        track_ok = false;
                        local_inlined.clear();
                    }
                }
                break;
            }
            ii += 1;
        }
        if !split_block && let Term::ReturnCall { func, args } = caller_ir.blocks[bi].term {
            inline_steps += 1;
            if let Some(bg) = budget
                && (inline_steps & 4095) == 0
            {
                bg.check_deadline()?;
            }
            let max_added_cap = if site_is_hot {
                INLINE_MAX_CONST_DIV_ADDED_PER_CALLER.max(PGO_HOT_INLINE_ADDED_PER_CALLER)
            } else if optimize_for_size {
                12
            } else {
                INLINE_MAX_CONST_DIV_ADDED_PER_CALLER
            };
            let max_caller_cap = if site_is_hot {
                INLINE_MAX_CONST_DIV_CALLER_INSTS.max(PGO_HOT_INLINE_CALLER_INSTS)
            } else {
                INLINE_MAX_CONST_DIV_CALLER_INSTS
            };
            if caller_added >= max_total_add {
                hit_module_cap = true;
            } else if caller_added < max_added_cap && caller_insts < max_caller_cap {
                let f = func as usize;
                if f >= n_imports {
                    let callee_bi = f - n_imports;
                    if callee_bi != caller_bi
                        && callee_bi < n_defs
                        && !in_cycle[callee_bi]
                        && !squid_cold.get(callee_bi).copied().unwrap_or(false)
                        && let Some(callee_ir) = irs_ro[callee_bi].as_ref()
                        && caller_ir.result_tys == callee_ir.result_tys
                    {
                        let c_insts = inst_counts[callee_bi];
                        let c_blocks = callee_ir.blocks.len();
                        let c_vals = callee_ir.val_tys.len();
                        let pgo_hot_pair = !edge_cold
                            && ((caller_is_hot && pgo.is_some_and(|p| p.is_hot_func(callee_bi)))
                                || edge_hot);
                        let hard_max_insts = if pgo_hot_pair {
                            INLINE_MAX_CONST_DIV_CALLEE_INSTS.max(PGO_HOT_INLINE_CALLEE_INSTS)
                        } else {
                            INLINE_MAX_CONST_DIV_CALLEE_INSTS
                        };
                        let hard_max_blocks = if pgo_hot_pair {
                            INLINE_MAX_CONST_DIV_CALLEE_BLOCKS.max(PGO_HOT_INLINE_CALLEE_BLOCKS)
                        } else {
                            INLINE_MAX_CONST_DIV_CALLEE_BLOCKS
                        };
                        let hard_max_vals = if pgo_hot_pair {
                            INLINE_MAX_CONST_DIV_CALLEE_VALS.max(PGO_HOT_INLINE_CALLEE_VALS)
                        } else {
                            INLINE_MAX_CONST_DIV_CALLEE_VALS
                        };
                        let passes_hard_caps = !(site_is_cold
                            && c_insts > PGO_COLD_INLINE_CALLEE_INSTS)
                            && caller_can_inline_br_tables(caller_ir, callee_ir)
                            && c_insts <= hard_max_insts
                            && c_blocks <= hard_max_blocks
                            && c_vals <= hard_max_vals
                            && caller_ir.blocks.len() + c_blocks
                                <= INLINE_MAX_CONST_DIV_CALLER_BLOCKS
                            && caller_ir.val_tys.len() + c_vals <= INLINE_MAX_CONST_DIV_CALLER_VALS
                            && callee_has_inlinable_ops(callee_ir);
                        let qualifies_pgo_hot = passes_hard_caps
                            && pgo_hot_pair
                            && caller_added < PGO_HOT_INLINE_ADDED_PER_CALLER
                            && caller_insts < PGO_HOT_INLINE_CALLER_INSTS
                            && c_insts <= PGO_HOT_INLINE_CALLEE_INSTS
                            && c_blocks <= PGO_HOT_INLINE_CALLEE_BLOCKS
                            && c_vals <= PGO_HOT_INLINE_CALLEE_VALS;
                        let size_ok = !optimize_for_size
                            || qualifies_pgo_hot
                            || (caller_added < 12
                                && c_blocks == 1
                                && callee_ir.params.len() <= 2
                                && callee_ir.result_tys.len() <= 1
                                && (c_insts == 0
                                    || (!ext_ref[callee_bi]
                                        && total_call_counts.get(callee_bi).copied() == Some(1)
                                        && c_insts == 1
                                        && matches!(
                                            callee_ir.blocks[0].insts[0].op,
                                            Op::ConstI32(_) | Op::Copy(_) | Op::I32WrapI64(_)
                                        ))));
                        let caller_fits_standard = caller_added < INLINE_MAX_ADDED_PER_CALLER
                            && caller_insts < INLINE_MAX_CALLER_INSTS
                            && caller_ir.blocks.len() + c_blocks <= INLINE_MAX_CALLER_BLOCKS
                            && caller_ir.val_tys.len() + c_vals <= INLINE_MAX_CALLER_VALS;
                        let is_single_site = caller_fits_standard
                            && c_insts <= INLINE_MAX_SINGLE_CALLEE_INSTS
                            && c_blocks <= INLINE_MAX_SINGLE_CALLEE_BLOCKS
                            && c_vals <= INLINE_MAX_SINGLE_CALLEE_VALS
                            && !ext_ref[callee_bi]
                            && total_call_counts.get(callee_bi).copied().unwrap_or(0) == 1;
                        let qualifies_tail = passes_hard_caps
                            && size_ok
                            && (qualifies_pgo_hot
                                || (caller_fits_standard
                                    && if is_single_site {
                                        c_insts <= INLINE_MAX_SINGLE_CALLEE_INSTS
                                            && c_blocks <= INLINE_MAX_SINGLE_CALLEE_BLOCKS
                                            && c_vals <= INLINE_MAX_SINGLE_CALLEE_VALS
                                    } else {
                                        c_insts <= INLINE_MAX_CALLEE_INSTS
                                            && c_blocks <= INLINE_MAX_CALLEE_BLOCKS
                                            && c_vals <= INLINE_MAX_CALLEE_VALS
                                    }));
                        if qualifies_tail {
                            let block_in_loop = caller_in_loop
                                .as_ref()
                                .and_then(|v| v.get(bi).copied())
                                .unwrap_or(false);
                            let mut reserve_ok = true;
                            if let Some(ref mut cil) = caller_in_loop {
                                let needed_blocks = caller_ir.blocks.len() + c_blocks;
                                let extra_loop_slots = needed_blocks.saturating_sub(cil.len());
                                if cil.try_reserve(extra_loop_slots).is_err() {
                                    reserve_ok = false;
                                }
                            }
                            if reserve_ok
                                && clone_callee_into_caller(
                                    caller_ir,
                                    callee_ir,
                                    bi,
                                    InlineCallSite::TailCall,
                                    args,
                                )
                                .is_ok()
                            {
                                let new_blocks_len = caller_ir.blocks.len();
                                if let Some(ref mut cil) = caller_in_loop {
                                    cil.resize(new_blocks_len, block_in_loop);
                                }
                                if let Some(ref mut bet) = block_edge_temp {
                                    bet.resize(new_blocks_len, edge_temp);
                                }
                                let cost = c_insts.max(1);
                                caller_insts += cost;
                                caller_added += cost;
                                did_inline = true;
                                if track_ok {
                                    let src = &inlined_ro[callee_bi];
                                    if local_inlined.try_reserve(1 + src.len()).is_ok() {
                                        local_inlined.push(callee_bi as u32);
                                        local_inlined.extend_from_slice(src);
                                    } else {
                                        track_ok = false;
                                        local_inlined.clear();
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        bi += 1;
    }

    let mut became_inlinable = false;
    if did_inline {
        if track_ok {
            crate::x64::sort::sort_u32(&mut local_inlined);
            local_inlined.dedup();
        }
        if (caller_insts <= INLINE_MAX_SINGLE_CALLEE_INSTS
            && caller_ir.blocks.len() > INLINE_MAX_SINGLE_CALLEE_BLOCKS)
            || (caller_insts <= INLINE_MAX_CONST_DIV_CALLEE_INSTS
                && caller_ir.blocks.len() > INLINE_MAX_CONST_DIV_CALLEE_BLOCKS
                && callee_div_rem_param_mask(caller_ir) != 0)
        {
            rebuild_cfg_and_prune(caller_ir, budget)?;
        }
        if is_inlinable_ir(caller_ir) {
            became_inlinable = true;
        }
    }
    Ok(Some(CallerInlineOutcome {
        caller_insts,
        caller_added,
        did_inline,
        hit_module_cap,
        inlined: local_inlined,
        track_ok,
        became_inlinable,
    }))
}

/// Parallel call-graph-stratum bottom-up small-helper inlining.
/// Guarantees bit-for-bit identical IR and `InlineTrack` to sequential `topo_bottom_up` inlining
/// by processing callers in dependency strata and chunking parallel strata strictly within the
/// worst-case remaining `INLINE_MAX_MODULE_ADDED_INSTS` headroom.
#[allow(clippy::too_many_arguments)]
pub fn inline_small_helpers_subset_parallel(
    irs: &mut [Option<IrFunc>],
    in_cycle: &[bool],
    topo_bottom_up: &[usize],
    total_call_counts: &[u32],
    module: &X64Module,
    initial_added_insts: usize,
    mode: InlineMode,
    n_workers: usize,
    budget: Option<&CompileBudget>,
) -> Res<Option<InlineTrack>> {
    inline_small_helpers_subset_parallel_with_pre(
        irs,
        in_cycle,
        topo_bottom_up,
        total_call_counts,
        module,
        initial_added_insts,
        mode,
        n_workers,
        None,
        None,
        None,
        budget,
    )
}

/// Same as `inline_small_helpers_subset_parallel`, optionally reusing precomputed
/// `pre_callees`, `pre_inst_counts`, and `pre_was_inlinable` from Phase 5a to avoid
/// scanning all IR functions serially before stratum inlining.
#[allow(clippy::too_many_arguments)]
pub fn inline_small_helpers_subset_parallel_with_pre(
    irs: &mut [Option<IrFunc>],
    in_cycle: &[bool],
    topo_bottom_up: &[usize],
    total_call_counts: &[u32],
    module: &X64Module,
    initial_added_insts: usize,
    mode: InlineMode,
    n_workers: usize,
    pre_callees: Option<&[Vec<(u32, u32)>]>,
    pre_inst_counts: Option<&[usize]>,
    pre_was_inlinable: Option<&[bool]>,
    budget: Option<&CompileBudget>,
) -> Res<Option<InlineTrack>> {
    inline_small_helpers_subset_parallel_with_pre_and_pgo(
        irs,
        in_cycle,
        topo_bottom_up,
        total_call_counts,
        module,
        initial_added_insts,
        mode,
        n_workers,
        pre_callees,
        pre_inst_counts,
        pre_was_inlinable,
        None,
        false,
        budget,
    )
}

/// Same as `inline_small_helpers_subset_parallel_with_pre`, additionally guided by an optional
/// verified `WTPGO1` profile (`--pgo-use`) that expands inlining for hot caller/callee pairs and
/// suppresses non-tiny inlining inside cold callers.
#[allow(clippy::too_many_arguments)]
pub fn inline_small_helpers_subset_parallel_with_pre_and_pgo(
    irs: &mut [Option<IrFunc>],
    in_cycle: &[bool],
    topo_bottom_up: &[usize],
    total_call_counts: &[u32],
    module: &X64Module,
    initial_added_insts: usize,
    mode: InlineMode,
    n_workers: usize,
    pre_callees: Option<&[Vec<(u32, u32)>]>,
    pre_inst_counts: Option<&[usize]>,
    pre_was_inlinable: Option<&[bool]>,
    pgo: Option<&crate::pgo::PgoProfile>,
    optimize_for_size: bool,
    budget: Option<&CompileBudget>,
) -> Res<Option<InlineTrack>> {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    let n_imports = module.imports.len();
    let n_defs = irs.len();
    let warm = mode == InlineMode::WarmSpeculative;
    let mut track_ok = mode != InlineMode::ColdNoCache;
    let mut inlined_callees: Vec<Vec<u32>> = Vec::new();
    let mut added_insts: Vec<u32> = Vec::new();
    let mut was_inlinable: Vec<bool> = Vec::new();
    if track_ok {
        let init_ok = (|| -> Option<()> {
            inlined_callees.try_reserve_exact(n_defs).ok()?;
            for _ in 0..n_defs {
                inlined_callees.push(Vec::new());
            }
            added_insts.try_reserve_exact(n_defs).ok()?;
            added_insts.resize(n_defs, 0);
            was_inlinable.try_reserve_exact(n_defs).ok()?;
            if let Some(pre_w) = pre_was_inlinable
                && pre_w.len() == n_defs
            {
                was_inlinable.extend_from_slice(pre_w);
            } else {
                was_inlinable.resize(n_defs, false);
            }
            Some(())
        })()
        .is_some();
        if !init_ok {
            if warm {
                return Ok(None);
            }
            track_ok = false;
            inlined_callees = Vec::new();
            added_insts = Vec::new();
            was_inlinable = Vec::new();
        }
    }
    if n_defs <= 1 {
        return Ok(Some(InlineTrack {
            inlined_callees,
            added_insts,
            was_inlinable,
            hit_module_cap: false,
            tracking_complete: track_ok,
        }));
    }
    let Some(ext_ref) = try_compute_externally_referenced(module, n_defs) else {
        if warm {
            return Ok(None);
        }
        return Err("x64: out of memory allocating externally-referenced table".into());
    };
    let mut inst_counts: Vec<usize> = {
        let mut counts = Vec::new();
        if counts.try_reserve_exact(n_defs).is_err() {
            if warm {
                return Ok(None);
            }
            return Err("x64: out of memory allocating inline instruction counts".into());
        }
        if let Some(pre_ic) = pre_inst_counts
            && pre_ic.len() == n_defs
        {
            counts.extend_from_slice(pre_ic);
        } else {
            for o in irs.iter() {
                counts.push(o.as_ref().map_or(0, count_insts));
            }
        }
        counts
    };
    if track_ok && pre_was_inlinable.is_none_or(|p| p.len() != n_defs) {
        for (bi, o) in irs.iter().enumerate() {
            if let Some(ir) = o {
                was_inlinable[bi] = !module.is_squid_cold(bi) && is_inlinable_ir(ir);
            }
        }
    }
    let mut total_added_insts = initial_added_insts;
    let mut hit_module_cap = total_added_insts >= INLINE_MAX_MODULE_ADDED_INSTS;
    if hit_module_cap {
        return Ok(Some(InlineTrack {
            inlined_callees,
            added_insts,
            was_inlinable,
            hit_module_cap: true,
            tracking_complete: track_ok,
        }));
    }

    let max_worst_per_caller = if pgo.is_some() {
        (INLINE_MAX_CONST_DIV_ADDED_PER_CALLER + INLINE_MAX_CONST_DIV_CALLEE_INSTS)
            .max(PGO_HOT_INLINE_ADDED_PER_CALLER + PGO_HOT_INLINE_CALLEE_INSTS)
    } else {
        INLINE_MAX_CONST_DIV_ADDED_PER_CALLER + INLINE_MAX_CONST_DIV_CALLEE_INSTS
    };
    let active_some_count = if warm {
        irs.iter().filter(|o| o.is_some()).count()
    } else {
        n_defs
    };
    let try_build_strata = || -> Option<Vec<Vec<usize>>> {
        let mut stratum = Vec::new();
        stratum.try_reserve_exact(n_defs).ok()?;
        stratum.resize(n_defs, 0u32);
        let mut max_s = 0u32;
        let mut has_div_reach = Vec::new();
        has_div_reach.try_reserve_exact(n_defs).ok()?;
        has_div_reach.resize(n_defs, false);
        let may_inline_callee = |c: usize, has_div: &[bool]| -> bool {
            !module.is_squid_cold(c)
                && (inst_counts[c] <= INLINE_MAX_SINGLE_CALLEE_INSTS
                    || (inst_counts[c] <= INLINE_MAX_CONST_DIV_CALLEE_INSTS && has_div[c])
                    || (inst_counts[c] <= PGO_HOT_INLINE_CALLEE_INSTS
                        && pgo.is_some_and(|p| p.is_hot_func(c) || !p.edge_counts.is_empty())))
        };
        if let Some(pc) = pre_callees
            && pc.len() == n_defs
        {
            for &bi in topo_bottom_up {
                if irs[bi].is_none() {
                    continue;
                }
                let own_div = pre_was_inlinable
                    .and_then(|pw| pw.get(bi).copied())
                    .map_or_else(
                        || {
                            inst_counts[bi] <= INLINE_MAX_CONST_DIV_CALLEE_INSTS
                                && irs[bi]
                                    .as_ref()
                                    .is_some_and(|ir| callee_div_rem_param_mask(ir) != 0)
                        },
                        |w| w && inst_counts[bi] > INLINE_MAX_SINGLE_CALLEE_INSTS,
                    );
                let mut s = 0u32;
                let mut reach_div = own_div;
                for &(c_u32, _) in &pc[bi] {
                    let c = c_u32 as usize;
                    // Callees exceeding all inline thresholds can never be inlined
                    // (inlining only increases instruction counts), so they create zero stratum deps!
                    if c != bi
                        && c < n_defs
                        && !in_cycle[c]
                        && irs[c].is_some()
                        && may_inline_callee(c, &has_div_reach)
                    {
                        s = s.max(stratum[c].saturating_add(1));
                        if has_div_reach[c]
                            || (inst_counts[c] <= INLINE_MAX_SINGLE_CALLEE_INSTS
                                && irs[c]
                                    .as_ref()
                                    .is_some_and(|ir| callee_div_rem_param_mask(ir) != 0))
                        {
                            reach_div = true;
                        }
                    }
                }
                stratum[bi] = s;
                has_div_reach[bi] = reach_div;
                max_s = max_s.max(s);
            }
        } else {
            for &bi in topo_bottom_up {
                let Some(ir) = irs[bi].as_ref() else {
                    continue;
                };
                let mut s = 0u32;
                let mut reach_div = inst_counts[bi] <= INLINE_MAX_CONST_DIV_CALLEE_INSTS
                    && callee_div_rem_param_mask(ir) != 0;
                for bb in &ir.blocks {
                    for inst in &bb.insts {
                        if let Op::Call { func, .. } = inst.op {
                            let f = func as usize;
                            if f >= n_imports {
                                let c = f - n_imports;
                                if c != bi
                                    && c < n_defs
                                    && !in_cycle[c]
                                    && irs[c].is_some()
                                    && may_inline_callee(c, &has_div_reach)
                                {
                                    s = s.max(stratum[c].saturating_add(1));
                                    if has_div_reach[c] {
                                        reach_div = true;
                                    }
                                }
                            }
                        }
                    }
                }
                stratum[bi] = s;
                has_div_reach[bi] = reach_div;
                max_s = max_s.max(s);
            }
        }
        let n_strata = (max_s as usize).checked_add(1)?;
        let mut buckets: Vec<Vec<usize>> = Vec::new();
        buckets.try_reserve_exact(n_strata).ok()?;
        for _ in 0..n_strata {
            buckets.push(Vec::new());
        }
        for &bi in topo_bottom_up {
            // Stratum 0 functions have ZERO direct calls to any potentially-inlinable `!in_cycle`
            // defined callee `c != bi` present in `irs`, so `inline_single_caller` is a no-op!
            let st = stratum[bi] as usize;
            if st > 0 && irs[bi].is_some() && inst_counts[bi] < INLINE_MAX_CONST_DIV_CALLER_INSTS {
                let b = &mut buckets[st];
                if b.len() == b.capacity() {
                    b.try_reserve(1).ok()?;
                }
                b.push(bi);
            }
        }
        Some(buckets)
    };

    let parallel_strata = if n_workers > 1 && active_some_count > 16 {
        try_build_strata()
    } else {
        None
    };

    if let Some(strata) = parallel_strata {
        let mut can_be_inlined: Option<Vec<bool>> = if pre_callees
            .is_some_and(|p| p.len() == n_defs)
        {
            let mut v = Vec::new();
            if v.try_reserve_exact(n_defs).is_ok() {
                if let Some(pre_w) = pre_was_inlinable
                    && pre_w.len() == n_defs
                {
                    v.extend_from_slice(pre_w);
                } else if track_ok && was_inlinable.len() == n_defs {
                    v.extend_from_slice(&was_inlinable);
                } else {
                    for (bi, o) in irs.iter().enumerate() {
                        v.push(
                            !module.is_squid_cold(bi) && o.as_ref().is_some_and(is_inlinable_ir),
                        );
                    }
                }
                Some(v)
            } else {
                None
            }
        } else {
            None
        };
        let mut active_bucket: Vec<usize> = Vec::new();
        let mut fell_back_to_seq = false;
        'strata: for raw_bucket in &strata {
            if let Some(bg) = budget {
                bg.check_deadline()?;
            }
            if raw_bucket.is_empty() {
                continue;
            }
            let bucket: &[usize] =
                if let (Some(pc), Some(cbi)) = (pre_callees, can_be_inlined.as_deref()) {
                    active_bucket.clear();
                    for &bi in raw_bucket {
                        if pc[bi].iter().any(|&(c, _)| {
                            let ci = c as usize;
                            ci != bi && ci < n_defs && !in_cycle[ci] && cbi[ci]
                        }) {
                            active_bucket.push(bi);
                        }
                    }
                    if active_bucket.is_empty() {
                        continue;
                    }
                    &active_bucket
                } else {
                    raw_bucket
                };
            let mut off = 0usize;
            while off < bucket.len() {
                if total_added_insts >= INLINE_MAX_MODULE_ADDED_INSTS {
                    hit_module_cap = true;
                    break 'strata;
                }
                let rem_cap = INLINE_MAX_MODULE_ADDED_INSTS - total_added_insts;
                let safe_chunk = rem_cap / max_worst_per_caller;
                let rem_items = bucket.len() - off;
                if rem_items >= 16 && safe_chunk >= 16 {
                    let take = rem_items.min(safe_chunk);
                    let chunk = &bucket[off..off + take];
                    let mut extracted: Vec<(usize, IrFunc)> = Vec::new();
                    if extracted.try_reserve_exact(take).is_err() {
                        if warm {
                            return Ok(None);
                        }
                        fell_back_to_seq = true;
                        break 'strata;
                    }
                    for &bi in chunk {
                        extracted.push((bi, irs[bi].take().unwrap()));
                    }
                    let irs_ro: &[Option<IrFunc>] = irs;
                    let inst_counts_ro: &[usize] = &inst_counts;
                    let inlined_ro: &[Vec<u32>] = &inlined_callees;
                    let ext_ref_ro: &[bool] = &ext_ref;
                    let work = Mutex::new(extracted);
                    let workers = n_workers.min(take.div_ceil(8)).max(1);
                    let worker_outs: Mutex<Vec<Vec<(usize, IrFunc, CallerInlineOutcome)>>> =
                        Mutex::new(Vec::with_capacity(workers));
                    let failed = AtomicBool::new(false);
                    let oom_warm = AtomicBool::new(false);
                    let first_err: Mutex<Option<(usize, String)>> = Mutex::new(None);
                    let run_w = || {
                        let mut local_in: Vec<(usize, IrFunc)> = Vec::with_capacity(8);
                        let mut local_out: Vec<(usize, IrFunc, CallerInlineOutcome)> = Vec::new();
                        'wloop: loop {
                            if failed.load(Ordering::Acquire) {
                                break;
                            }
                            {
                                let mut w = work.lock().unwrap_or_else(|g| g.into_inner());
                                let n_take = w.len().min(8);
                                if n_take == 0 {
                                    break;
                                }
                                let split = w.len() - n_take;
                                local_in.extend(w.drain(split..));
                            }
                            for (bi, mut caller_ir) in local_in.drain(..) {
                                if failed.load(Ordering::Acquire) {
                                    break 'wloop;
                                }
                                match inline_single_caller(
                                    &mut caller_ir,
                                    bi,
                                    inst_counts_ro[bi],
                                    irs_ro,
                                    inst_counts_ro,
                                    in_cycle,
                                    ext_ref_ro,
                                    total_call_counts,
                                    inlined_ro,
                                    n_imports,
                                    n_defs,
                                    rem_cap,
                                    track_ok,
                                    warm,
                                    pgo,
                                    optimize_for_size,
                                    &module.squid_cold_funcs,
                                    budget,
                                ) {
                                    Ok(Some(outcome)) => {
                                        local_out.push((bi, caller_ir, outcome));
                                    }
                                    Ok(None) => {
                                        oom_warm.store(true, Ordering::Release);
                                        failed.store(true, Ordering::Release);
                                        break 'wloop;
                                    }
                                    Err(e) => {
                                        failed.store(true, Ordering::Release);
                                        let mut g =
                                            first_err.lock().unwrap_or_else(|g| g.into_inner());
                                        if g.as_ref().is_none_or(|(p, _)| bi < *p) {
                                            *g = Some((bi, e));
                                        }
                                        break 'wloop;
                                    }
                                }
                            }
                        }
                        worker_outs
                            .lock()
                            .unwrap_or_else(|g| g.into_inner())
                            .push(local_out);
                    };
                    std::thread::scope(|s| {
                        for _ in 1..workers {
                            let _ = std::thread::Builder::new().spawn_scoped(s, run_w);
                        }
                        run_w();
                    });
                    if oom_warm.load(Ordering::Acquire) {
                        return Ok(None);
                    }
                    if let Some((_, err)) =
                        first_err.into_inner().unwrap_or_else(|g| g.into_inner())
                    {
                        return Err(err);
                    }
                    for batch in worker_outs.into_inner().unwrap_or_else(|g| g.into_inner()) {
                        for (bi, caller_ir, out) in batch {
                            irs[bi] = Some(caller_ir);
                            if !out.track_ok && track_ok {
                                track_ok = false;
                                inlined_callees.clear();
                            }
                            if out.did_inline {
                                inst_counts[bi] = out.caller_insts;
                                total_added_insts += out.caller_added;
                                if out.became_inlinable
                                    && let Some(ref mut cbi) = can_be_inlined
                                {
                                    cbi[bi] = true;
                                }
                                if track_ok {
                                    added_insts[bi] = out.caller_added as u32;
                                    inlined_callees[bi] = out.inlined;
                                    if out.became_inlinable {
                                        was_inlinable[bi] = true;
                                    }
                                }
                            }
                        }
                    }
                    off += take;
                } else {
                    let bi = bucket[off];
                    let Some(mut caller_ir) = irs[bi].take() else {
                        off += 1;
                        continue;
                    };
                    let outcome = inline_single_caller(
                        &mut caller_ir,
                        bi,
                        inst_counts[bi],
                        irs,
                        &inst_counts,
                        in_cycle,
                        &ext_ref,
                        total_call_counts,
                        &inlined_callees,
                        n_imports,
                        n_defs,
                        rem_cap,
                        track_ok,
                        warm,
                        pgo,
                        optimize_for_size,
                        &module.squid_cold_funcs,
                        budget,
                    )?;
                    irs[bi] = Some(caller_ir);
                    let Some(out) = outcome else {
                        return Ok(None);
                    };
                    if !out.track_ok && track_ok {
                        track_ok = false;
                        inlined_callees.clear();
                    }
                    if out.did_inline {
                        inst_counts[bi] = out.caller_insts;
                        total_added_insts += out.caller_added;
                        if out.became_inlinable
                            && let Some(ref mut cbi) = can_be_inlined
                        {
                            cbi[bi] = true;
                        }
                        if track_ok {
                            added_insts[bi] = out.caller_added as u32;
                            inlined_callees[bi] = out.inlined;
                            if out.became_inlinable {
                                was_inlinable[bi] = true;
                            }
                        }
                    }
                    if out.hit_module_cap || total_added_insts >= INLINE_MAX_MODULE_ADDED_INSTS {
                        hit_module_cap = true;
                        break 'strata;
                    }
                    off += 1;
                }
            }
        }
        if !fell_back_to_seq {
            return Ok(Some(InlineTrack {
                inlined_callees,
                added_insts,
                was_inlinable,
                hit_module_cap,
                tracking_complete: track_ok,
            }));
        }
    }

    for (step, &caller_bi) in topo_bottom_up.iter().enumerate() {
        if let Some(bg) = budget
            && (step & 63) == 0
        {
            bg.check_deadline()?;
        }
        let max_caller_cap = if pgo
            .is_some_and(|p| p.is_hot_func(caller_bi) || p.has_func_edges(caller_bi as u32))
        {
            INLINE_MAX_CONST_DIV_CALLER_INSTS.max(PGO_HOT_INLINE_CALLER_INSTS)
        } else {
            INLINE_MAX_CONST_DIV_CALLER_INSTS
        };
        if irs[caller_bi].is_none() || inst_counts[caller_bi] >= max_caller_cap {
            continue;
        }
        if total_added_insts >= INLINE_MAX_MODULE_ADDED_INSTS {
            hit_module_cap = true;
            break;
        }
        let rem_cap = INLINE_MAX_MODULE_ADDED_INSTS - total_added_insts;
        let mut caller_ir = irs[caller_bi].take().unwrap();
        let outcome = inline_single_caller(
            &mut caller_ir,
            caller_bi,
            inst_counts[caller_bi],
            irs,
            &inst_counts,
            in_cycle,
            &ext_ref,
            total_call_counts,
            &inlined_callees,
            n_imports,
            n_defs,
            rem_cap,
            track_ok,
            warm,
            pgo,
            optimize_for_size,
            &module.squid_cold_funcs,
            budget,
        )?;
        irs[caller_bi] = Some(caller_ir);
        let Some(out) = outcome else {
            return Ok(None);
        };
        if !out.track_ok && track_ok {
            track_ok = false;
            inlined_callees.clear();
        }
        if out.did_inline {
            inst_counts[caller_bi] = out.caller_insts;
            total_added_insts += out.caller_added;
            if track_ok {
                added_insts[caller_bi] = out.caller_added as u32;
                inlined_callees[caller_bi] = out.inlined;
                if out.became_inlinable {
                    was_inlinable[caller_bi] = true;
                }
            }
        }
        if out.hit_module_cap || total_added_insts >= INLINE_MAX_MODULE_ADDED_INSTS {
            hit_module_cap = true;
            break;
        }
    }
    Ok(Some(InlineTrack {
        inlined_callees,
        added_insts,
        was_inlinable,
        hit_module_cap,
        tracking_complete: track_ok,
    }))
}

/// Budgeted bottom-up small-helper inlining across the module (keeping originals intact for
/// indirect/exported callers). Runs first so all downstream passes optimize inlined bodies.
pub fn inline_small_helpers(
    irs: &mut [IrFunc],
    module: &X64Module,
    budget: Option<&CompileBudget>,
) -> Res<()> {
    inline_small_helpers_with_pgo(irs, module, None, budget)
}

/// Budgeted bottom-up small-helper inlining across the module, optionally guided by a `WTPGO1` profile.
pub fn inline_small_helpers_with_pgo(
    irs: &mut [IrFunc],
    module: &X64Module,
    pgo: Option<&crate::pgo::PgoProfile>,
    budget: Option<&CompileBudget>,
) -> Res<()> {
    inline_small_helpers_with_policy(irs, module, pgo, false, budget)
}

pub fn inline_small_helpers_with_policy(
    irs: &mut [IrFunc],
    module: &X64Module,
    pgo: Option<&crate::pgo::PgoProfile>,
    optimize_for_size: bool,
    budget: Option<&CompileBudget>,
) -> Res<()> {
    let n_imports = module.imports.len();
    let n_defs = irs.len();
    if n_defs <= 1 {
        return Ok(());
    }
    let pre: Vec<Vec<(u32, u32)>> = irs
        .iter()
        .map(|ir| collect_pre_inline_callees(ir, n_imports, n_defs))
        .collect();
    let mut total_call_counts = vec![0u32; n_defs];
    let mut edges: Vec<Vec<usize>> = Vec::with_capacity(n_defs);
    for cs in &pre {
        edges.push(cs.iter().map(|&(c, _)| c as usize).collect());
        for &(c, cnt) in cs {
            total_call_counts[c as usize] = total_call_counts[c as usize].saturating_add(cnt);
        }
    }
    let (in_cycle, topo_bottom_up) = call_graph_sccs_from_edges(&edges);
    let mut opt_irs: Vec<Option<IrFunc>> = irs
        .iter_mut()
        .map(|ir| {
            Some(std::mem::replace(
                ir,
                IrFunc {
                    func_index: 0,
                    params: Vec::new(),
                    result_tys: Vec::new(),
                    val_tys: Vec::new(),
                    val_ref_kinds: Vec::new(),
                    blocks: Vec::new(),
                    val_pool: Vec::new(),
                    v128_consts: Vec::new(),
                    br_tables: Vec::new(),
                    cont_handlers: Vec::new(),
                    wide_chains: Vec::new(),
                    outer_simd_loops: Vec::new(),
                    needs_stack_check: true,
                    elided_callee_stack_bytes: 0,
                    memory64: false,
                    context_switching_funcs: None,
                    uses_gc: false,
                    early_pruned: 0,
                },
            ))
        })
        .collect();
    let res = inline_small_helpers_subset_parallel_with_pre_and_pgo(
        &mut opt_irs,
        &in_cycle,
        &topo_bottom_up,
        &total_call_counts,
        module,
        0,
        InlineMode::ColdNoCache,
        1,
        None,
        None,
        None,
        pgo,
        optimize_for_size,
        budget,
    );
    for (dst, src) in irs.iter_mut().zip(opt_irs) {
        *dst = src.unwrap();
    }
    res.map(|_| ())
}

/// Instruments lowered SSA IR (`--pgo-gen`) with per-function entry counters (`Op::PgoFuncEnter`)
/// and per-`CallIndirect`/`call_ref` Boyer–Moore heavy-hitter trackers (`Op::PgoRecordCi`) in a
/// deterministic `(bi, bb, inst)` site order shared identically with `devirtualize_hot_indirect_calls`.
pub fn instrument_pgo(irs: &mut [IrFunc], max_ci_sites: u32) -> Res<u32> {
    let mut next_site: u32 = 0;
    for (bi, ir) in irs.iter_mut().enumerate() {
        let def_idx = u32::try_from(bi).map_err(|_| "pgo: defined function index exceeds u32")?;
        if !ir.blocks.is_empty() {
            ir.blocks[0].insts.insert(
                0,
                Inst {
                    res: None,
                    op: Op::PgoFuncEnter(def_idx),
                },
            );
        }
        for bb in &mut ir.blocks {
            let mut ii = 0usize;
            while ii < bb.insts.len() {
                if let Op::CallIndirect { ci_id, idx, .. } = bb.insts[ii].op {
                    if next_site >= max_ci_sites {
                        return Err(format!(
                            "pgo: indirect call site {next_site} exceeds upper bound {max_ci_sites}"
                        ));
                    }
                    let site = next_site;
                    next_site += 1;
                    bb.insts.insert(
                        ii,
                        Inst {
                            res: None,
                            op: Op::PgoRecordCi { site, ci_id, idx },
                        },
                    );
                    ii += 2;
                } else {
                    ii += 1;
                }
            }
        }
    }
    Ok(next_site)
}

/// Packed `WTPGO2` conditional-branch edge assignment:
/// `(edges_meta, func_cond_edges)` where `edges_meta` holds `(func_bi, src_bb, dst_bb)` triples
/// and `func_cond_edges[bi][src_bb]` holds `(then_edge_id, else_edge_id)`.
pub type PgoV2EdgeAssignment = (Vec<(u32, u32, u32)>, Vec<Vec<(Option<u32>, Option<u32>)>>);

/// Assigns bounded deterministic `WTPGO2` conditional-branch edge counter IDs across post-Stage-2
/// IR functions (`0..irs.len()`), returning:
/// - `edges_meta`: packed `(func_bi, src_bb, dst_bb)` list (`len <= max_edges`, unique triples),
/// - `func_cond_edges`: per-function, per-block `(then_edge_id, else_edge_id)` lookup table.
pub fn assign_pgo_v2_edges(irs: &[IrFunc], max_edges: usize) -> PgoV2EdgeAssignment {
    let mut edges_meta: Vec<(u32, u32, u32)> = Vec::new();
    let mut func_cond_edges: Vec<Vec<(Option<u32>, Option<u32>)>> = Vec::with_capacity(irs.len());
    for (bi, ir) in irs.iter().enumerate() {
        let mut blk_edges = vec![(None, None); ir.blocks.len()];
        let func_bi = bi as u32;
        for (src_bb, bb) in ir.blocks.iter().enumerate() {
            let (then_bb, else_bb) = match bb.term {
                Term::BranchIf {
                    then_bb, else_bb, ..
                }
                | Term::CmpBranch {
                    then_bb, else_bb, ..
                } => (then_bb.0, else_bb.0),
                _ => continue,
            };
            let then_id = if edges_meta.len() < max_edges {
                let id = edges_meta.len() as u32;
                edges_meta.push((func_bi, src_bb as u32, then_bb));
                Some(id)
            } else {
                None
            };
            let else_id = if else_bb == then_bb {
                then_id
            } else if edges_meta.len() < max_edges {
                let id = edges_meta.len() as u32;
                edges_meta.push((func_bi, src_bb as u32, else_bb));
                Some(id)
            } else {
                None
            };
            blk_edges[src_bb] = (then_id, else_id);
        }
        func_cond_edges.push(blk_edges);
    }
    (edges_meta, func_cond_edges)
}

/// Speculatively devirtualizes hot monomorphic (1-target) and polymorphic (2–3 target)
/// `Op::CallIndirect` / `call_ref` sites using a verified `WTPGO1`/`WTPGO2` profile. Runs right
/// BEFORE `inline_small_helpers` so every guarded direct callee arm can be inlined directly,
/// while the trailing slow arm preserves exact Wasm traps and cold-target fallback semantics.
pub fn devirtualize_hot_indirect_calls(
    irs: &mut [IrFunc],
    module: &X64Module,
    pgo: &crate::pgo::PgoProfile,
) -> Res<usize> {
    enum GuardKind {
        CallRefEq(i64),
        StoreCallRef(u32),
        UniqueSlot32(i32),
        UniqueSlot64(i64),
        TableCheck,
    }

    let mut next_site: usize = 0;
    let mut devirt_count: usize = 0;

    for ir in irs.iter_mut() {
        let orig_blocks = ir.blocks.len();
        for orig_bi in 0..orig_blocks {
            // Walk a block (following any newly split `merge_bb` tails in original order so
            // sequential `site_id`s match `instrument_pgo` 1:1 even with multiple CallIndirects per block!).
            let mut cur_bi = orig_bi;
            let mut ii = 0usize;
            loop {
                if ii >= ir.blocks[cur_bi].insts.len() {
                    break;
                }
                let Op::CallIndirect {
                    ci_id,
                    idx,
                    args,
                    rets,
                } = ir.blocks[cur_bi].insts[ii].op
                else {
                    ii += 1;
                    continue;
                };
                let site = next_site;
                next_site += 1;

                let raw_targets = pgo.hot_devirt_targets(site);
                if raw_targets.is_empty() {
                    ii += 1;
                    continue;
                }
                let Some(ci) = module.ci_sigs.get(ci_id as usize) else {
                    ii += 1;
                    continue;
                };

                // Choose the cheapest exact non-trapping guard for each ranked target:
                // - `call_ref`: `idx == expected_func + 1` (or `Op::FuncRef` compare on StoreCdylib)
                // - static table where `expected_func` occupies a unique slot `k`: `idx == k`
                // - dynamic table or multi-slot static table: `Op::CiCheckTarget`
                let mut valid_targets: Vec<(u32, GuardKind)> =
                    Vec::with_capacity(raw_targets.len());
                for expected_func in raw_targets {
                    if (expected_func as usize) >= module.func_canon_sig.len()
                        || module.func_canon_sig[expected_func as usize] != ci.canon_sig
                        || valid_targets.iter().any(|(f, _)| *f == expected_func)
                    {
                        continue;
                    }
                    let guard_kind = if ci.is_call_ref {
                        if module.target == crate::x64::module::X64Target::StoreCdylib {
                            GuardKind::StoreCallRef(expected_func)
                        } else {
                            GuardKind::CallRefEq(i64::from(expected_func) + 1)
                        }
                    } else if !ci.is_dynamic {
                        let mut found_slot: Option<u32> = None;
                        let mut multi = false;
                        for &(slot, fi) in &ci.targets {
                            if fi == expected_func {
                                if found_slot.is_some() {
                                    multi = true;
                                    break;
                                }
                                found_slot = Some(slot);
                            }
                        }
                        match (found_slot, multi) {
                            (None, _) => continue,
                            (Some(slot), false) if !ci.table_is64 => {
                                GuardKind::UniqueSlot32(slot as i32)
                            }
                            (Some(slot), false) => GuardKind::UniqueSlot64(i64::from(slot)),
                            (Some(_), true) => GuardKind::TableCheck,
                        }
                    } else {
                        GuardKind::TableCheck
                    };
                    valid_targets.push((expected_func, guard_kind));
                }
                if valid_targets.is_empty() {
                    ii += 1;
                    continue;
                }

                let k = valid_targets.len();
                let new_blocks = 2 * k + 1;
                let need_vals = (rets.len as usize)
                    .saturating_mul(k + 1)
                    .saturating_add(2 * k + 2);
                let need_pool = (rets.len as usize)
                    .saturating_add(args.len as usize)
                    .saturating_mul(k + 1)
                    .saturating_add(4);
                if ir.blocks.len() + new_blocks > MAX_BLOCKS_PER_FN
                    || ir.val_tys.len().saturating_add(need_vals) > MAX_IR_VALS_PER_FN
                    || ir.val_pool.len().saturating_add(need_pool) > MAX_VAL_POOL_PER_FN
                {
                    ii += 1;
                    continue;
                }

                let orig_rets: Vec<Val> = ir.pool_slice(rets).to_vec();
                let args_copy: Vec<Val> = ir.pool_slice(args).to_vec();
                let make_arm_rets = |ir: &mut IrFunc| -> Vec<Val> {
                    let mut out = Vec::with_capacity(orig_rets.len());
                    for &rv in &orig_rets {
                        let ty = ir.val_tys[rv.0 as usize];
                        let nv = ir.push_val(ty);
                        if ir.uses_gc {
                            let rk = ir.val_ref_kind(rv);
                            ir.val_ref_kinds[nv.0 as usize] = rk;
                        }
                        out.push(nv);
                    }
                    out
                };

                let mut fast_arms: Vec<(u32, ValRange, ValRange)> = Vec::with_capacity(k);
                for &(expected_func, _) in &valid_targets {
                    let fr = make_arm_rets(ir);
                    let fr_r = ir.push_pool(&fr)?;
                    let fa_r = ir.push_pool(&args_copy)?;
                    fast_arms.push((expected_func, fa_r, fr_r));
                }
                let slow_rets = make_arm_rets(ir);
                let slow_rets_r = ir.push_pool(&slow_rets)?;
                let slow_args_r = ir.push_pool(&args_copy)?;

                // Split `cur_bi` right at instruction `ii` into an ordered 1..=3 target IC chain:
                //   check_0 (`cur_bi`): guard_0 -> BranchIf(cond_0, fast_0, check_1 or slow_bb)
                //   check_m (1..k):     guard_m -> BranchIf(cond_m, fast_m, check_{m+1} or slow_bb)
                //   fast_m (0..k):      Call(target_m, fast_args_m) -> fast_rets_m; Jump(merge_bb, fast_rets_m)
                //   slow_bb:            CallIndirect(ci_id, idx, slow_args) -> slow_rets; Jump(merge_bb, slow_rets)
                //   merge_bb(params = orig_rets): ...tail..., orig_term
                let tail_insts = ir.blocks[cur_bi].insts.split_off(ii + 1);
                ir.blocks[cur_bi].insts.pop(); // remove original Op::CallIndirect
                let orig_term = std::mem::replace(&mut ir.blocks[cur_bi].term, Term::Unreachable);

                let base_bb = ir.blocks.len() as u32;
                let fast_bb_id = |m: usize| BlockId(base_bb + (m as u32));
                let check_bb_id = |m: usize| {
                    if m == 0 {
                        BlockId(cur_bi as u32)
                    } else {
                        BlockId(base_bb + (k as u32) + ((m - 1) as u32))
                    }
                };
                let slow_bb_id = BlockId(base_bb + (2 * k - 1) as u32);
                let merge_bb_id = BlockId(base_bb + (2 * k) as u32);

                let emit_guard_into = |ir: &mut IrFunc,
                                       insts: &mut Vec<Inst>,
                                       expected_func: u32,
                                       guard_kind: &GuardKind|
                 -> Val {
                    match *guard_kind {
                        GuardKind::CallRefEq(tag) => {
                            let cv = ir.push_val(Ty::I64);
                            insts.push(Inst {
                                res: Some(cv),
                                op: Op::ConstI64(tag),
                            });
                            let c = ir.push_val(Ty::I32);
                            insts.push(Inst {
                                res: Some(c),
                                op: Op::I64Cmp(CmpOp::Eq, idx, cv),
                            });
                            c
                        }
                        GuardKind::StoreCallRef(func_idx) => {
                            let fv = ir.push_val(Ty::I64);
                            insts.push(Inst {
                                res: Some(fv),
                                op: Op::FuncRef(func_idx),
                            });
                            let c = ir.push_val(Ty::I32);
                            insts.push(Inst {
                                res: Some(c),
                                op: Op::I64Cmp(CmpOp::Eq, idx, fv),
                            });
                            c
                        }
                        GuardKind::UniqueSlot32(slot) => {
                            let c = ir.push_val(Ty::I32);
                            insts.push(Inst {
                                res: Some(c),
                                op: Op::I32CmpImm(CmpOp::Eq, idx, slot),
                            });
                            c
                        }
                        GuardKind::UniqueSlot64(slot) => {
                            let cv = ir.push_val(Ty::I64);
                            insts.push(Inst {
                                res: Some(cv),
                                op: Op::ConstI64(slot),
                            });
                            let c = ir.push_val(Ty::I32);
                            insts.push(Inst {
                                res: Some(c),
                                op: Op::I64Cmp(CmpOp::Eq, idx, cv),
                            });
                            c
                        }
                        GuardKind::TableCheck => {
                            let c = ir.push_val(Ty::I32);
                            insts.push(Inst {
                                res: Some(c),
                                op: Op::CiCheckTarget {
                                    ci_id,
                                    idx,
                                    expected_func,
                                },
                            });
                            c
                        }
                    }
                };

                // Arm 0 guard lives at the tail of `cur_bi`.
                let mut arm0_guard_insts = Vec::with_capacity(2);
                let cond0 = emit_guard_into(
                    ir,
                    &mut arm0_guard_insts,
                    valid_targets[0].0,
                    &valid_targets[0].1,
                );
                ir.blocks[cur_bi].insts.extend(arm0_guard_insts);
                ir.blocks[cur_bi].term = Term::BranchIf {
                    cond: cond0,
                    then_bb: fast_bb_id(0),
                    then_args: ValRange::EMPTY,
                    else_bb: if k > 1 { check_bb_id(1) } else { slow_bb_id },
                    else_args: ValRange::EMPTY,
                };

                // Push `fast_0 .. fast_{k-1}` at `base_bb .. base_bb + k`.
                for &(expected_func, fast_args_r, fast_rets_r) in &fast_arms {
                    ir.blocks.push(Block {
                        params: Vec::new(),
                        insts: vec![Inst {
                            res: None,
                            op: Op::Call {
                                func: expected_func,
                                args: fast_args_r,
                                rets: fast_rets_r,
                            },
                        }],
                        term: Term::Jump {
                            target: merge_bb_id,
                            args: fast_rets_r,
                        },
                        is_loop_header: false,
                        preds: 1,
                    });
                }

                // Push intermediate guard blocks `check_1 .. check_{k-1}` at `base_bb + k .. base_bb + 2*k - 1`.
                for (m, (expected_func, guard_kind)) in valid_targets.iter().enumerate().skip(1) {
                    let mut g_insts = Vec::with_capacity(2);
                    let cond_m = emit_guard_into(ir, &mut g_insts, *expected_func, guard_kind);
                    ir.blocks.push(Block {
                        params: Vec::new(),
                        insts: g_insts,
                        term: Term::BranchIf {
                            cond: cond_m,
                            then_bb: fast_bb_id(m),
                            then_args: ValRange::EMPTY,
                            else_bb: if m + 1 < k {
                                check_bb_id(m + 1)
                            } else {
                                slow_bb_id
                            },
                            else_args: ValRange::EMPTY,
                        },
                        is_loop_header: false,
                        preds: 1,
                    });
                }

                // Push `slow_bb` at `base_bb + 2*k - 1`.
                ir.blocks.push(Block {
                    params: Vec::new(),
                    insts: vec![Inst {
                        res: None,
                        op: Op::CallIndirect {
                            ci_id,
                            idx,
                            args: slow_args_r,
                            rets: slow_rets_r,
                        },
                    }],
                    term: Term::Jump {
                        target: merge_bb_id,
                        args: slow_rets_r,
                    },
                    is_loop_header: false,
                    preds: 1,
                });

                // Push `merge_bb` at `base_bb + 2*k`.
                ir.blocks.push(Block {
                    params: orig_rets,
                    insts: tail_insts,
                    term: orig_term,
                    is_loop_header: false,
                    preds: (k + 1) as u32,
                });

                devirt_count += 1;
                cur_bi = merge_bb_id.0 as usize;
                ii = 0;
            }
        }
    }
    for ir in irs.iter_mut() {
        devirt_count += devirtualize_direct_indirect_calls_in_func(ir, module)?;
    }
    Ok(devirt_count)
}

/// Directly (without runtime guard branches) devirtualizes `call_ref`, `return_call_ref`,
/// `call_indirect`, `return_call_indirect`, and catching variants (`CallIndirectCatch`) whenever
/// the callee operand resolves through SSA copies/casts to:
/// - a known function reference (`Op::FuncRef(f)` on `StoreCdylib`, `Op::ConstI64(f + 1)` on
///   `Cdylib`/`StandaloneExec`) matching `ci.canon_sig`, OR
/// - a constant in-bounds slot index in a static non-dynamic funcref table (`!ci.is_dynamic`).
///
/// Null, OOB, and signature-mismatch sites are intentionally left untouched so exact Wasm trap
/// codes remain bit-identical.
pub fn devirtualize_direct_indirect_calls_in_func(
    ir: &mut IrFunc,
    module: &X64Module,
) -> Res<usize> {
    if module.ci_sigs.is_empty() {
        return Ok(0);
    }
    // Quick bail when function has no indirect/ref call instructions or terminators.
    let mut has_ci = false;
    'scan: for bb in &ir.blocks {
        if matches!(
            bb.term,
            Term::ReturnCallIndirect { .. } | Term::CallIndirectCatch { .. }
        ) {
            has_ci = true;
            break;
        }
        for inst in &bb.insts {
            if matches!(inst.op, Op::CallIndirect { .. }) {
                has_ci = true;
                break 'scan;
            }
        }
    }
    if !has_ci {
        return Ok(0);
    }

    // Build single-pass `val -> defining Op` map (`O(N)` with zero hashing).
    let n_vals = ir.val_tys.len();
    let mut def_op: Vec<Option<Op>> = vec![None; n_vals];
    for bb in &ir.blocks {
        for inst in &bb.insts {
            if let Some(r) = inst.res {
                def_op[r.0 as usize] = Some(inst.op);
            }
        }
    }

    let is_store = module.target == crate::x64::module::X64Target::StoreCdylib;
    let val_pool = &ir.val_pool;

    // Resolve `val` through copies and non-changing `RefCast` / immutable `StructGet(StructNew)`
    // (bounded depth 8) to a known direct function index if valid for `ci`.
    let resolve_direct_target = |mut v: Val, ci_id: u32| -> Option<u32> {
        let ci = module.ci_sigs.get(ci_id as usize)?;
        for _ in 0..8 {
            let op = *def_op.get(v.0 as usize)?;
            match op? {
                Op::Copy(src) => {
                    v = src;
                    continue;
                }
                Op::RefCast { val, .. } => {
                    // If `val` resolves to a valid direct function matching `ci.canon_sig`, then
                    // either `RefCast` already succeeded (valid cast) or trapped before the call;
                    // in both cases the surviving callee value equals `val`.
                    v = val;
                    continue;
                }
                Op::StructGet { ty, field, obj, .. } if ci.is_call_ref => {
                    // Forward immutable closure function fields directly from `StructNew` even
                    // before Stage 2 SRA runs (enabling Phase 5b inlining of closure bodies!).
                    let crate::x64::module::GcCompositeInfo::Struct { ref fields, .. } =
                        module.gc_type(ty).composite
                    else {
                        return None;
                    };
                    let sf = fields.get(field as usize)?;
                    if sf.mutable {
                        return None;
                    }
                    if let Some(Op::StructNew {
                        ty: def_ty,
                        fields: fvals,
                    }) = def_op.get(obj.0 as usize).copied().flatten()
                        && module.type_canon[def_ty as usize] == module.type_canon[ty as usize]
                        && (field as usize) < (fvals.len as usize)
                    {
                        v = val_pool[fvals.start as usize + field as usize];
                        continue;
                    }
                    return None;
                }
                Op::FuncRef(f) if ci.is_call_ref && is_store => {
                    if module.func_canon_sig.get(f as usize).copied() == Some(ci.canon_sig) {
                        return Some(f);
                    }
                    return None;
                }
                Op::ConstI64(tag) if ci.is_call_ref && !is_store && tag >= 1 => {
                    let f = (tag - 1) as u32;
                    if module.func_canon_sig.get(f as usize).copied() == Some(ci.canon_sig) {
                        return Some(f);
                    }
                    return None;
                }
                Op::ConstI32(k) if !ci.is_call_ref && !ci.table_is64 => {
                    return ci.immutable_slot_target(k as u32);
                }
                Op::ConstI64(k) if !ci.is_call_ref && ci.table_is64 => {
                    let slot = u32::try_from(k as u64).ok()?;
                    return ci.immutable_slot_target(slot);
                }
                _ => return None,
            }
        }
        None
    };

    let mut count = 0usize;
    for bb in &mut ir.blocks {
        for inst in &mut bb.insts {
            if let Op::CallIndirect {
                ci_id,
                idx,
                args,
                rets,
            } = inst.op
                && let Some(func) = resolve_direct_target(idx, ci_id)
            {
                inst.op = Op::Call { func, args, rets };
                count += 1;
            }
        }
        match bb.term {
            Term::ReturnCallIndirect { ci_id, idx, args } => {
                if let Some(func) = resolve_direct_target(idx, ci_id) {
                    bb.term = Term::ReturnCall { func, args };
                    count += 1;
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
                if let Some(func) = resolve_direct_target(idx, ci_id) {
                    bb.term = Term::CallCatch {
                        func,
                        args,
                        ok_bb,
                        catch_bb,
                        catch_args,
                    };
                    count += 1;
                }
            }
            _ => {}
        }
    }
    Ok(count)
}

/// Scans `ir` after Stage 2 optimization for all direct call targets (`Op::Call`, `Term::ReturnCall`,
/// `Term::CallCatch`) and unions any newly exposed callees (e.g. from Stage 2 post-SRA `call_ref`
/// devirtualization) into sorted, deduplicated `direct_callees` for incremental cache soundness.
pub fn append_post_stage2_direct_callees(ir: &IrFunc, direct_callees: &mut Vec<u32>) {
    let orig_len = direct_callees.len();
    for bb in &ir.blocks {
        for inst in &bb.insts {
            if let Op::Call { func, .. } = inst.op
                && direct_callees[..orig_len].binary_search(&func).is_err()
            {
                direct_callees.push(func);
            }
        }
        match bb.term {
            Term::ReturnCall { func, .. } | Term::CallCatch { func, .. }
                if direct_callees[..orig_len].binary_search(&func).is_err() =>
            {
                direct_callees.push(func);
            }
            _ => {}
        }
    }
    if direct_callees.len() > orig_len {
        crate::x64::sort::sort_u32(direct_callees);
        direct_callees.dedup();
    }
}

/// Statically devirtualizes direct `call_ref`/constant-index `call_indirect` sites AND guarded
/// `Op::CallIndirect` sites targeting immutable private funcref tables where strictly one slot
/// holds a defined function matching the call signature.
///
/// Runs BEFORE call-graph collection and inlining so `inline_small_helpers` can inline the direct
/// callee while preserving exact Wasm OOB/null/signature-mismatch trap semantics on all other
/// indices.
pub fn devirtualize_static_single_target_indirect_calls_in_func(
    ir: &mut IrFunc,
    module: &X64Module,
) -> Res<usize> {
    let mut devirt_count: usize = devirtualize_direct_indirect_calls_in_func(ir, module)?;
    if !module
        .ci_sigs
        .iter()
        .any(|ci| ci.static_single_target.is_some())
    {
        return Ok(devirt_count);
    }
    let orig_blocks = ir.blocks.len();
    for orig_bi in 0..orig_blocks {
        let mut cur_bi = orig_bi;
        let mut ii = 0usize;
        loop {
            if ii >= ir.blocks[cur_bi].insts.len() {
                break;
            }
            let Op::CallIndirect {
                ci_id,
                idx,
                args,
                rets,
            } = ir.blocks[cur_bi].insts[ii].op
            else {
                ii += 1;
                continue;
            };
            let Some(ci) = module.ci_sigs.get(ci_id as usize) else {
                ii += 1;
                continue;
            };
            if ci.is_call_ref {
                ii += 1;
                continue;
            }
            let Some((slot_idx, expected_func)) = ci.static_single_target else {
                ii += 1;
                continue;
            };
            let need_vals = (rets.len as usize).saturating_mul(2).saturating_add(4);
            let need_pool = (rets.len as usize)
                .saturating_add(args.len as usize)
                .saturating_mul(2)
                .saturating_add(4);
            if ir.blocks.len() + 3 > MAX_BLOCKS_PER_FN
                || ir.val_tys.len().saturating_add(need_vals) > MAX_IR_VALS_PER_FN
                || ir.val_pool.len().saturating_add(need_pool) > MAX_VAL_POOL_PER_FN
            {
                ii += 1;
                continue;
            }

            let orig_rets: Vec<Val> = ir.pool_slice(rets).to_vec();
            let mut fast_rets = Vec::with_capacity(orig_rets.len());
            let mut slow_rets = Vec::with_capacity(orig_rets.len());
            for &rv in &orig_rets {
                let ty = ir.val_tys[rv.0 as usize];
                let rk = ir.val_ref_kind(rv);
                let fr = ir.push_val(ty);
                let sr = ir.push_val(ty);
                if ir.uses_gc {
                    ir.val_ref_kinds[fr.0 as usize] = rk;
                    ir.val_ref_kinds[sr.0 as usize] = rk;
                }
                fast_rets.push(fr);
                slow_rets.push(sr);
            }
            let fast_rets_r = ir.push_pool(&fast_rets)?;
            let slow_rets_r = ir.push_pool(&slow_rets)?;
            let args_copy: Vec<Val> = ir.pool_slice(args).to_vec();
            let fast_args_r = ir.push_pool(&args_copy)?;
            let slow_args_r = ir.push_pool(&args_copy)?;

            let tail_insts = ir.blocks[cur_bi].insts.split_off(ii + 1);
            ir.blocks[cur_bi].insts.pop(); // remove original Op::CallIndirect
            let orig_term = std::mem::replace(&mut ir.blocks[cur_bi].term, Term::Unreachable);

            let cond_v = if ci.table_is64 {
                let cv = ir.push_val(Ty::I64);
                ir.blocks[cur_bi].insts.push(Inst {
                    res: Some(cv),
                    op: Op::ConstI64(i64::from(slot_idx)),
                });
                let c = ir.push_val(Ty::I32);
                ir.blocks[cur_bi].insts.push(Inst {
                    res: Some(c),
                    op: Op::I64Cmp(CmpOp::Eq, idx, cv),
                });
                c
            } else {
                let c = ir.push_val(Ty::I32);
                ir.blocks[cur_bi].insts.push(Inst {
                    res: Some(c),
                    op: Op::I32CmpImm(CmpOp::Eq, idx, slot_idx as i32),
                });
                c
            };

            let fast_bb_id = BlockId(ir.blocks.len() as u32);
            let slow_bb_id = BlockId((ir.blocks.len() + 1) as u32);
            let merge_bb_id = BlockId((ir.blocks.len() + 2) as u32);

            ir.blocks[cur_bi].term = Term::BranchIf {
                cond: cond_v,
                then_bb: fast_bb_id,
                then_args: ValRange::EMPTY,
                else_bb: slow_bb_id,
                else_args: ValRange::EMPTY,
            };
            ir.blocks.push(Block {
                params: Vec::new(),
                insts: vec![Inst {
                    res: None,
                    op: Op::Call {
                        func: expected_func,
                        args: fast_args_r,
                        rets: fast_rets_r,
                    },
                }],
                term: Term::Jump {
                    target: merge_bb_id,
                    args: fast_rets_r,
                },
                is_loop_header: false,
                preds: 1,
            });
            ir.blocks.push(Block {
                params: Vec::new(),
                insts: vec![Inst {
                    res: None,
                    op: Op::CallIndirect {
                        ci_id,
                        idx,
                        args: slow_args_r,
                        rets: slow_rets_r,
                    },
                }],
                term: Term::Jump {
                    target: merge_bb_id,
                    args: slow_rets_r,
                },
                is_loop_header: false,
                preds: 1,
            });
            ir.blocks.push(Block {
                params: orig_rets,
                insts: tail_insts,
                term: orig_term,
                is_loop_header: false,
                preds: 2,
            });

            devirt_count += 1;
            cur_bi = merge_bb_id.0 as usize;
            ii = 0;
        }
    }
    Ok(devirt_count)
}

/// Module-wide wrapper over [`devirtualize_static_single_target_indirect_calls_in_func`].
pub fn devirtualize_static_single_target_indirect_calls(
    irs: &mut [IrFunc],
    module: &X64Module,
) -> Res<usize> {
    let mut total = 0usize;
    for ir in irs.iter_mut() {
        total += devirtualize_static_single_target_indirect_calls_in_func(ir, module)?;
    }
    Ok(total)
}

// ============================================================================
// 4. Opt-In Cross-Module Pure Leaf Inlining
// ============================================================================

/// Maximum IR instruction count for a cross-module pure leaf inline candidate.
pub const CROSS_MODULE_INLINE_MAX_INSTS: usize = 48;
/// Maximum basic-block count for a cross-module pure leaf inline candidate.
pub const CROSS_MODULE_INLINE_MAX_BLOCKS: usize = 16;
/// Maximum SSA value count for a cross-module pure leaf inline candidate.
pub const CROSS_MODULE_INLINE_MAX_VALS: usize = 96;

/// Strict allowlist of pure, side-effect-free, module-independent scalar/SIMD IR ops permitted
/// in opt-in cross-module leaf inlining. Excludes all memory, table, global, GC, call, exception,
/// atomic, and profile operations.
pub fn is_pure_cross_module_leaf_op(op: &Op) -> bool {
    matches!(
        op,
        Op::ConstI32(_)
            | Op::ConstI64(_)
            | Op::ConstF32(_)
            | Op::ConstF64(_)
            | Op::ConstV128(_)
            | Op::Copy(_)
            | Op::I32Eqz(_)
            | Op::I64Eqz(_)
            | Op::I32Clz(_)
            | Op::I32Ctz(_)
            | Op::I32Popcnt(_)
            | Op::I64Clz(_)
            | Op::I64Ctz(_)
            | Op::I64Popcnt(_)
            | Op::I32WrapI64(_)
            | Op::I64ExtendI32S(_)
            | Op::I64ExtendI32U(_)
            | Op::I32Extend8S(_)
            | Op::I32Extend16S(_)
            | Op::I64Extend8S(_)
            | Op::I64Extend16S(_)
            | Op::I64Extend32S(_)
            | Op::I32Bin(..)
            | Op::I32BinImm(..)
            | Op::I64Bin(..)
            | Op::I64BinImm(..)
            | Op::AddScaled { .. }
            | Op::I32Cmp(..)
            | Op::I32CmpImm(..)
            | Op::I64Cmp(..)
            | Op::I64CmpImm(..)
            | Op::F32Cmp(..)
            | Op::F64Cmp(..)
            | Op::F32Un(..)
            | Op::F64Un(..)
            | Op::F32Bin(..)
            | Op::F64Bin(..)
            | Op::F32DemoteF64(_)
            | Op::F64PromoteF32(_)
            | Op::F32ConvertI32S(_)
            | Op::F32ConvertI32U(_)
            | Op::F32ConvertI64S(_)
            | Op::F32ConvertI64U(_)
            | Op::F64ConvertI32S(_)
            | Op::F64ConvertI32U(_)
            | Op::F64ConvertI64S(_)
            | Op::F64ConvertI64U(_)
            | Op::I32ReinterpretF32(_)
            | Op::I64ReinterpretF64(_)
            | Op::F32ReinterpretI32(_)
            | Op::F64ReinterpretI64(_)
            | Op::Trunc(..)
            | Op::Select { .. }
            | Op::CmpSelect { .. }
            | Op::V128Splat { .. }
            | Op::V128ExtractLane { .. }
            | Op::V128ReplaceLane { .. }
            | Op::V128Shuffle { .. }
            | Op::V128Un { .. }
            | Op::V128Bin { .. }
            | Op::V128Ternary { .. }
            | Op::V128ToI32 { .. }
            | Op::V128Shift { .. }
            | Op::Trap(_)
    )
}

/// Strictly verifies that `ir` is a pure, side-effect-free, bounded cross-module leaf
/// (`<= 48` IR ops, scalar/SIMD arithmetic & control only, no memory/table/global/GC/call/EH/atomic).
pub fn verify_pure_cross_module_leaf_ir(ir: &IrFunc) -> Result<(), String> {
    verify_leaf(ir, is_pure_cross_module_leaf_op)
}

// A promoted caller and callee use the same instance and linear memory.
// Store builds can also inline writes in place. The normal inliner
// preserves their order relative to loads, traps and control flow.
pub(in crate::x64) fn same_module_leaf(ir: &IrFunc, allow_stores: bool) -> bool {
    verify_leaf(ir, |op| {
        is_pure_cross_module_leaf_op(op)
            || matches!(
                op,
                Op::Load { .. } | Op::LoadScaled { .. } | Op::BoundsCheck { .. }
            )
            || (allow_stores && matches!(op, Op::Store { .. } | Op::StoreScaled { .. }))
    })
    .is_ok()
}

fn verify_leaf(ir: &IrFunc, allowed: impl Fn(&Op) -> bool) -> Result<(), String> {
    if ir.uses_gc {
        return Err("x64: cross-module inline body must not use GC references".into());
    }
    if !callee_br_tables_inlinable(ir) {
        return Err("x64: cross-module inline body exceeds br_table inline cap".into());
    }
    if ir.blocks.len() > CROSS_MODULE_INLINE_MAX_BLOCKS {
        return Err(format!(
            "x64: cross-module inline body has {} blocks (max {CROSS_MODULE_INLINE_MAX_BLOCKS})",
            ir.blocks.len()
        ));
    }
    if ir.val_tys.len() > CROSS_MODULE_INLINE_MAX_VALS {
        return Err(format!(
            "x64: cross-module inline body has {} SSA vals (max {CROSS_MODULE_INLINE_MAX_VALS})",
            ir.val_tys.len()
        ));
    }
    let insts = count_insts(ir);
    if insts > CROSS_MODULE_INLINE_MAX_INSTS {
        return Err(format!(
            "x64: cross-module inline body has {insts} IR ops (max {CROSS_MODULE_INLINE_MAX_INSTS})"
        ));
    }
    for (bi, bb) in ir.blocks.iter().enumerate() {
        match bb.term {
            Term::Jump { .. }
            | Term::BranchIf { .. }
            | Term::CmpBranch { .. }
            | Term::BrTable { .. }
            | Term::Return { .. }
            | Term::Unreachable => {}
            _ => {
                return Err(format!(
                    "x64: cross-module inline body block {bi} has impure terminator {:?}",
                    bb.term
                ));
            }
        }
        for inst in &bb.insts {
            if !allowed(&inst.op) {
                return Err(format!(
                    "x64: cross-module inline body block {bi} contains impure op {:?}",
                    inst.op
                ));
            }
        }
    }
    Ok(())
}

/// Validates, admits, lowers, and purity-verifies all supplied opt-in cross-module leaf inline
/// specifications against `caller_module`, returning an `import_idx -> IrFunc` lookup table.
pub fn prepare_cross_module_inlines(
    specs: &[crate::x64::CrossModuleInline],
    caller_module: &X64Module,
    budget: Option<&CompileBudget>,
) -> Result<std::collections::BTreeMap<u32, IrFunc>, String> {
    let mut out = std::collections::BTreeMap::new();
    if specs.is_empty() {
        return Ok(out);
    }
    let vfeatures = crate::x64::module::x64_validate_features();
    let vlimits = crate::x64::module::x64_validate_limits();
    let mut opt_scratch = crate::x64::ir::OptIrScratch::default();

    for spec in specs {
        if let Some(bg) = budget {
            bg.check_deadline()?;
        }
        let imp_idx = spec.import_idx as usize;
        if imp_idx >= caller_module.imports.len() {
            return Err(format!(
                "x64: cross-module inline import_idx {} out of bounds (caller has {} imports)",
                spec.import_idx,
                caller_module.imports.len()
            ));
        }
        if out.contains_key(&spec.import_idx) {
            return Err(format!(
                "x64: duplicate cross-module inline for import_idx {}",
                spec.import_idx
            ));
        }
        let import_sig = &caller_module.module_types[caller_module.func_type_idx[imp_idx] as usize];
        if import_sig
            .params
            .iter()
            .chain(import_sig.results.iter())
            .any(|vt| matches!(vt, wtime_types::ValType::Ref(_)))
        {
            return Err(format!(
                "x64: cross-module inline import_idx {} uses reference types in signature",
                spec.import_idx
            ));
        }
        if spec.wasm_body_module_bytes.len() > crate::x64::MAX_WASM_BYTES_X64 {
            return Err(format!(
                "x64: cross-module inline wasm module ({} B) exceeds cap {} B",
                spec.wasm_body_module_bytes.len(),
                crate::x64::MAX_WASM_BYTES_X64
            ));
        }
        let validated =
            wtime_validate::validate(&spec.wasm_body_module_bytes, &vfeatures, &vlimits).map_err(
                |e| {
                    format!(
                        "x64: cross-module inline import_idx {} invalid callee wasm: {e}",
                        spec.import_idx
                    )
                },
            )?;
        let callee_module = crate::x64::module::admit_x64_module_for_target(
            validated.decoded(),
            crate::x64::module::X64Target::StoreCdylib,
            budget,
        )
        .map_err(|e| {
            format!(
                "x64: cross-module inline import_idx {} callee admission failed: {e}",
                spec.import_idx
            )
        })?;
        let exp_idx = spec.export_func_idx as usize;
        if exp_idx < callee_module.imports.len() || exp_idx >= callee_module.func_type_idx.len() {
            return Err(format!(
                "x64: cross-module inline import_idx {} export_func_idx {} does not reference a defined function (imports={}, total={})",
                spec.import_idx,
                spec.export_func_idx,
                callee_module.imports.len(),
                callee_module.func_type_idx.len()
            ));
        }
        let callee_sig = &callee_module.module_types[callee_module.func_type_idx[exp_idx] as usize];
        if callee_sig != import_sig {
            return Err(format!(
                "x64: cross-module inline import_idx {} signature mismatch (import={import_sig:?}, callee={callee_sig:?})",
                spec.import_idx
            ));
        }
        let mut callee_ir = crate::x64::ir::lower_wasm_to_ir_with_budget_and_scratch(
            validated.decoded(),
            &callee_module,
            exp_idx,
            true,
            budget,
            &mut opt_scratch,
        )?;
        super::prune_early_block_params(&mut callee_ir, budget)?;
        verify_pure_cross_module_leaf_ir(&callee_ir)?;
        out.insert(spec.import_idx, callee_ir);
    }
    Ok(out)
}

/// Inlines verified cross-module pure leaf imports directly into `caller` (both regular
/// `Op::Call` and tail `Term::ReturnCall` sites).
pub fn inline_cross_module_leaves_in_func(
    caller: &mut IrFunc,
    cross_inlines: &std::collections::BTreeMap<u32, IrFunc>,
    budget: Option<&CompileBudget>,
) -> Res<usize> {
    inline_verified_leaves(caller, cross_inlines, budget)
}

// The producer of this map verifies the leaves for the calling context.
// Only callers within one module may provide bodies containing memory accesses.
pub(in crate::x64) fn inline_verified_leaves(
    caller: &mut IrFunc,
    leaves: &std::collections::BTreeMap<u32, IrFunc>,
    budget: Option<&CompileBudget>,
) -> Res<usize> {
    if leaves.is_empty() {
        return Ok(0);
    }
    let mut inlined = 0usize;
    let mut added = 0usize;
    let mut steps = 0usize;
    let mut bi = 0usize;
    while bi < caller.blocks.len() {
        let mut ii = 0usize;
        let mut split_block = false;
        while ii < caller.blocks[bi].insts.len() {
            steps += 1;
            if let Some(bg) = budget
                && (steps & 1023) == 0
            {
                bg.check_deadline()?;
            }
            let Op::Call { func, args, rets } = caller.blocks[bi].insts[ii].op else {
                ii += 1;
                continue;
            };
            let Some(callee) = leaves.get(&func) else {
                ii += 1;
                continue;
            };
            let c_insts = count_insts(callee).max(1);
            if added + c_insts > INLINE_MAX_CONST_DIV_ADDED_PER_CALLER
                || !caller_can_inline_br_tables(caller, callee)
                || caller.blocks.len() + callee.blocks.len() + 1
                    > INLINE_MAX_CONST_DIV_CALLER_BLOCKS
                || caller.val_tys.len() + callee.val_tys.len() > INLINE_MAX_CONST_DIV_CALLER_VALS
            {
                ii += 1;
                continue;
            }
            clone_callee_into_caller(
                caller,
                callee,
                bi,
                InlineCallSite::Call { inst_idx: ii, rets },
                args,
            )?;
            added += c_insts;
            inlined += 1;
            split_block = true;
            break;
        }
        if !split_block
            && let Term::ReturnCall { func, args } = caller.blocks[bi].term
            && let Some(callee) = leaves.get(&func)
        {
            let c_insts = count_insts(callee).max(1);
            if added + c_insts <= INLINE_MAX_CONST_DIV_ADDED_PER_CALLER
                && caller.result_tys == callee.result_tys
                && caller_can_inline_br_tables(caller, callee)
                && caller.blocks.len() + callee.blocks.len() <= INLINE_MAX_CONST_DIV_CALLER_BLOCKS
                && caller.val_tys.len() + callee.val_tys.len() <= INLINE_MAX_CONST_DIV_CALLER_VALS
            {
                clone_callee_into_caller(caller, callee, bi, InlineCallSite::TailCall, args)?;
                added += c_insts;
                inlined += 1;
            }
        }
        bi += 1;
    }
    Ok(inlined)
}
