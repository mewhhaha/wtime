//! Static preheader-guarded counted-loop BCE analysis against `mem_min_bytes`.

use super::super::{CfgDom, HashMap, HashSet, Res, fx_map, fx_set};
use super::checked_emit::{CheckedEmitCtx, CheckedLoopPlan, try_emit_checked_versioned_loop};
use crate::x64::ir::{CmpBranchKind, CmpOp, IntBinOp, IrFunc, Op, Term, Ty, Val, ValRange};
use crate::x64::module::{CompileBudget, MAX_BLOCKS_PER_FN, X64Module};

#[derive(Clone, Copy)]
pub(super) enum ProvenMemOp {
    LoadStore,
    MemCopy { dst: bool, src: bool },
    MemFill,
    BoundsCheck,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum LoopBound {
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
pub(in crate::x64::opt) fn version_checked_counted_loops(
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
    let mem_min_bytes = module.mem_min_bytes(0);
    if mem_min_bytes == 0 {
        return Ok(false);
    }

    let loops: Vec<_> = dom
        .natural_loops()
        .iter()
        .filter(|lp| {
            lp.header != 0
                && (2..=LOOP_VER_MAX_BLOCKS).contains(&lp.body.len())
                && lp
                    .body
                    .iter()
                    .map(|&b| ir.blocks[b as usize].insts.len())
                    .sum::<usize>()
                    <= LOOP_VER_MAX_INSTS
        })
        .collect();
    if loops.is_empty() {
        return Ok(false);
    }

    let mut def_tables: Option<(Vec<u32>, Vec<Option<Op>>)> = None;
    let mut versioned_any = false;
    let mut versioned_count = 0usize;
    let mut versioned_body_blocks: HashSet<u32> = fx_set();
    let mut versioned_pres: HashSet<u32> = fx_set();
    let mut versioned_exits: HashSet<u32> = fx_set();
    let mut ver_steps = 0usize;

    for lp in loops {
        let (hdr, body, body_set) = (lp.header, &lp.body, &lp.members);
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
        for &bb_id in body {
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
                    || ins.op.is_cont_op()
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

        let (def_block, def_inst) = def_tables.get_or_insert_with(|| {
            let mut db = vec![u32::MAX; ir.val_tys.len()];
            let mut di: Vec<Option<Op>> = vec![None; ir.val_tys.len()];
            for (bi, bb) in ir.blocks.iter().enumerate() {
                for &p in &bb.params {
                    db[p.0 as usize] = bi as u32;
                }
                for inst in &bb.insts {
                    if let Some(r) = inst.res {
                        db[r.0 as usize] = bi as u32;
                        di[r.0 as usize] = Some(inst.op);
                    }
                    match inst.op {
                        Op::Call { rets, .. } | Op::CallIndirect { rets, .. } => {
                            for &rv in ir.pool_slice(rets) {
                                db[rv.0 as usize] = bi as u32;
                            }
                        }
                        _ => {}
                    }
                }
            }
            (db, di)
        });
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
                                const_of(y, def_inst)
                                    .and_then(|c| (1..=65_536).contains(&c).then_some(c as u32))
                            }
                            Some(Op::I32Bin(IntBinOp::Add, x, y)) if y == cand_idx => {
                                const_of(x, def_inst)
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
                for &bb_id in body {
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
                    if x == limit && const_of(y, def_inst) == Some(1) =>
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
                    if a0 == x && const_of(b0, def_inst) == Some(1) =>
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
            const_of(v, def_inst).map(LoopBound::Const)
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
        for &bb_id in body {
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
        for &bb_id in body {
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
                    let entry_known_lt = const_of(ev, def_inst) == Some(0) || is_limit_minus_1(ev);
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
                CmpBranchKind::I32(CmpOp::Eq) if const_of(cb, def_inst) == Some(0) => {
                    Some((ca, true))
                }
                CmpBranchKind::I32(CmpOp::Eq) if const_of(ca, def_inst) == Some(0) => {
                    Some((cb, true))
                }
                CmpBranchKind::I32(CmpOp::Ne) if const_of(cb, def_inst) == Some(0) => {
                    Some((ca, false))
                }
                CmpBranchKind::I32(CmpOp::Ne) if const_of(ca, def_inst) == Some(0) => {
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

            for &bb_id in body {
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
                                let pair = if let Some(k) = const_of(y, def_inst)
                                    && k <= i32::MAX as u64
                                {
                                    Some((x, k))
                                } else if let Some(k) = const_of(x, def_inst)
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
                            Op::I32Bin(IntBinOp::And, x, y) => const_of(y, def_inst)
                                .or_else(|| const_of(x, def_inst))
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
                if const_of(ev, def_inst) != Some(0) && !is_limit_minus_1(ev) {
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

        let emitted = try_emit_checked_versioned_loop(
            CheckedLoopPlan {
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
                bb_lt_limit: &bb_lt_limit,
                bounds: &bounds,
                fold_add: &fold_add,
                proven_ops: &proven_ops,
            },
            CheckedEmitCtx {
                ir,
                dom,
                budget,
                def_block,
                def_inst,
                ver_steps: &mut ver_steps,
                non_wrap_scaled,
                versioned_body_blocks: &mut versioned_body_blocks,
                versioned_pres: &mut versioned_pres,
                versioned_exits: &mut versioned_exits,
                versioned_slow_addrs,
            },
        )?;
        if !emitted {
            continue;
        }
        versioned_count += 1;
        versioned_any = true;
        if body.len() >= 3 {
            *versioned_diamond = true;
        }
    }

    Ok(versioned_any)
}
