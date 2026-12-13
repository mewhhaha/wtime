//! Dynamic preheader-guarded counted-loop BCE analysis against runtime `Op::MemSize << 16`.

use super::super::{CfgDom, HashMap, HashSet, Res, fx_map, fx_set};
use super::dynamic_emit::{DynEmitCtx, DynLoopPlan, try_emit_dynamic_versioned_loop};
use crate::x64::ir::{
    BlockId, CmpBranchKind, CmpOp, IntBinOp, IrFunc, Op, Term, Ty, Val, ValRange,
};
use crate::x64::module::{CompileBudget, X64Module};

#[derive(Clone, Copy)]
pub(super) enum LimitSpec {
    Val(Val),
    Const(u32),
}

#[derive(Clone, Copy)]
pub(super) enum DynProvenOp {
    LoadStore,
    MemCopy { dst: bool, src: bool },
    MemFill,
    BoundsCheck,
}

/// Dynamic preheader-guarded counted-loop BCE versioning against runtime `Op::MemSize << 16`.
///
/// Runs right after `rotate_counted_loops` so both originally bottom-tested loops (`body.len() == 1`,
/// e.g. `rustc` `do { ... } while (i < limit)`) and rotated/multi-block counted loops are
/// handled uniformly. Supports:
/// - Preheaders ending in `Term::Jump`, `Term::CmpBranch`, or `Term::BranchIf` (inserting a
///   lightweight dispatch block on the unique `pre -> hdr` edge).
/// - Loop-invariant non-zero array base pointers (`base + scale * idx + add`) and constant-stride
///   co-inductive pointer header params (`p_init`, `p += m * step` per iteration).
/// - Runtime 64-bit bounds checks against `Op::MemSize << 16` (exact up to full 4 GiB `memory32`,
///   consolidating bases that share `(scale, tail)` via `max_u32` into one check).
/// - Exact preservation of the original checked loop on the slow path whenever any guard fails.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DynBound {
    Const(u64),
    Affine {
        base: Option<Val>,
        scale: u64,
        add: u64,
    },
}

pub(in crate::x64::opt) fn version_dynamic_counted_loops(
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

    let has_unchecked_mem = |body: &[u32]| -> bool {
        body.iter().any(|&b| {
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

    let loops: Vec<_> = dom
        .natural_loops()
        .iter()
        .filter(|lp| {
            lp.header != 0
                && lp.body.len() <= DYN_VER_MAX_BLOCKS
                && lp
                    .body
                    .iter()
                    .map(|&b| ir.blocks[b as usize].insts.len())
                    .sum::<usize>()
                    <= DYN_VER_MAX_INSTS
                && has_unchecked_mem(&lp.body)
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

        // Collect all backedges `(src_bb, args)` into `hdr`.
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
                        LimitSpec::Val(lv) => is_inv_i32(lv, def_block),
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
                                let step_opt = const_step_of(idx_next, cand_idx, def_inst);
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
                            LimitSpec::Val(lv) => is_inv_i32(lv, def_block),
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
                                    .then(|| const_step_of(sl[pos], cand_idx, def_inst))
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
                        .then(|| const_step_of(sl[pi], hp, def_inst))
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
                        if let Some(c) = const_of(p_init, def_inst) {
                            bounds.insert(
                                hp,
                                DynBound::Affine {
                                    base: None,
                                    scale: m,
                                    add: c,
                                },
                            );
                            co_ind_vals.insert(hp);
                        } else if is_inv_i32(p_init, def_block) {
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
        let mut proven_ops: HashMap<(u32, usize), DynProvenOp> = fx_map();
        let mut depends_on_co_ind: HashSet<Val> = co_ind_vals.clone();
        let mut used_co_ind = false;
        // Key: `(base, scale)` -> `max_tail = max(add + end_off)`.
        let mut req_by_base_scale: HashMap<(Option<Val>, u64), u64> = fx_map();

        let get_dyn_bound = |v: Val, bmap: &HashMap<Val, DynBound>| -> Option<DynBound> {
            if let Some(&b) = bmap.get(&v) {
                return Some(b);
            }
            const_of(v, def_inst).map(DynBound::Const)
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

        for &bb_id in body {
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
                                None if is_inv_i32(x, def_block) => Some(DynBound::Affine {
                                    base: Some(x),
                                    scale: 0,
                                    add: k,
                                }),
                                None => None,
                            };
                            (b, co)
                        }
                        Op::I32Bin(IntBinOp::Add, x, y) => {
                            if let Some(k) = const_of(y, def_inst)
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
                            } else if let Some(k) = const_of(x, def_inst)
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
                                && is_inv_i32(x, def_block)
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
                                && is_inv_i32(y, def_block)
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
                            const_of(y, def_inst)
                                .or_else(|| const_of(x, def_inst))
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
        let mut req_list: Vec<(u64, u64, u32)> = req_by_base_scale
            .into_iter()
            .map(|((b, sc), tail)| (sc, tail, b.map_or(0, |v| v.0 + 1)))
            .collect();
        crate::x64::sort::sort_u64_u64_u32(&mut req_list);
        for (scale, tail, base_tag) in req_list {
            let base_opt = (base_tag != 0).then(|| Val(base_tag - 1));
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

        let emitted = try_emit_dynamic_versioned_loop(
            DynLoopPlan {
                hdr,
                body,
                body_set,
                pre,
                entry_args,
                entry_args_vec: &entry_args_vec,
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
                bounds: &bounds,
                proven_ops: &proven_ops,
                grouped,
            },
            DynEmitCtx {
                ir,
                dom,
                mem_page_size_log2: module.memory_page_size_log2,
                budget,
                def_block,
                def_inst,
                ver_steps: &mut ver_steps,
                non_wrap_scaled,
                versioned_body_blocks: &mut versioned_body_blocks,
                versioned_pres: &mut versioned_pres,
                versioned_exits: &mut versioned_exits,
            },
        )?;
        if !emitted {
            continue;
        }
        versioned_count += 1;
        versioned_any = true;
    }

    Ok(versioned_any)
}
