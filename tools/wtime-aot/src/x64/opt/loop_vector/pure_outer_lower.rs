//! Virtual-register micro-program lowering (`OuterSimdLoopDesc`) and CFG rewrite for pure outer loops.

use super::super::cfg::{rewrite_op_uses_with, rewrite_term_uses_with};
use super::super::{CfgDom, HashMap, HashSet, Res, fx_map};
use super::pure_outer::{EndPx, InnerCheck, const_f32, const_i32, resolve_copy};
use crate::x64::ir::{
    Block, BlockId, CmpBranchKind, CmpOp, Inst, IntBinOp, IrFunc, MAX_OUTER_SIMD_VREGS, Op,
    OuterSimdLoopDesc, OuterSimdStep, Term, Ty, Val, ValRange,
};
use crate::x64::module::{MAX_BLOCKS_PER_FN, MAX_IR_VALS_PER_FN, MAX_VAL_POOL_PER_FN};

pub(super) struct PureOuterMatch {
    pub(super) outer_hdr: u32,
    pub(super) outer_pre: u32,
    pub(super) outer_latch: u32,
    pub(super) outer_exit: BlockId,
    pub(super) outer_exit_args_vec: Vec<Val>,
    pub(super) pre_args: ValRange,
    pub(super) pre_args_vec: Vec<Val>,
    pub(super) start_px: Val,
    pub(super) end_px: EndPx,
    pub(super) init_total: Val,
    pub(super) total_next: Val,
    pub(super) outside_uses_total_next: bool,
    pub(super) stay_on_then: bool,
    pub(super) uses_unsigned_cvt: bool,
    pub(super) owned_bbs: HashSet<u32>,
    pub(super) inner_hdr: u32,
    pub(super) inner_init_args: ValRange,
    pub(super) inner_back_args: ValRange,
    pub(super) chain: Vec<u32>,
    pub(super) checks: Vec<InnerCheck>,
    pub(super) deltas: Vec<i32>,
    pub(super) state_positions: Vec<usize>,
    pub(super) base_it: i32,
    pub(super) inner_trips: u32,
}

pub(super) struct PureOuterLowerCtx<'a> {
    pub(super) ir: &'a mut IrFunc,
    pub(super) dom: &'a CfgDom,
    pub(super) def_block: &'a mut Vec<u32>,
    pub(super) def_op: &'a mut Vec<Option<Op>>,
    pub(super) touched: &'a mut HashSet<u32>,
}

pub(super) fn try_lower_pure_outer_loop(
    matched: PureOuterMatch,
    ctx: PureOuterLowerCtx<'_>,
) -> Res<bool> {
    let PureOuterMatch {
        outer_hdr,
        outer_pre,
        outer_latch,
        outer_exit,
        outer_exit_args_vec,
        pre_args,
        pre_args_vec,
        start_px,
        end_px,
        init_total,
        total_next,
        outside_uses_total_next,
        stay_on_then,
        uses_unsigned_cvt,
        owned_bbs,
        inner_hdr,
        inner_init_args,
        inner_back_args,
        chain,
        checks,
        deltas,
        state_positions,
        base_it,
        inner_trips,
    } = matched;
    let PureOuterLowerCtx {
        ir,
        dom,
        def_block,
        def_op,
        touched,
    } = ctx;
    let inner_params = &ir.blocks[inner_hdr as usize].params;
    let inner_init_sl = ir.pool_slice(inner_init_args);
    let inner_back_sl = ir.pool_slice(inner_back_args);
    // 5. Build `OuterSimdLoopDesc` with exact virtual register allocation (`0..MAX_OUTER_SIMD_VREGS`).
    let mut f32_args: Vec<Val> = Vec::new();
    let mut const_f32s: Vec<u32> = Vec::new();
    let mut intern_const = |bits: u32| -> Option<u8> {
        if let Some(p) = const_f32s.iter().position(|&b| b == bits) {
            return u8::try_from(p).ok();
        }
        let idx = u8::try_from(const_f32s.len()).ok()?;
        const_f32s.push(bits);
        Some(idx)
    };

    // Scan all F32 values referenced by `outer_hdr` and `chain`.
    let mut outer_f32_used_in_chain: Vec<Val> = Vec::new();
    let mut chain_consts: Vec<u32> = Vec::new();
    let mut scan_ok = true;
    let record_f32_ref = |raw_v: Val,
                          in_chain: bool,
                          f32_args: &mut Vec<Val>,
                          outer_used: &mut Vec<Val>,
                          ch_consts: &mut Vec<u32>|
     -> bool {
        let v = resolve_copy(raw_v, def_op);
        if ir.val_tys[v.0 as usize] != Ty::F32 {
            return false;
        }
        if let Some(bits) = const_f32(v, def_op) {
            if in_chain && !ch_consts.contains(&bits) {
                ch_consts.push(bits);
            }
            return true;
        }
        let db = def_block[v.0 as usize];
        if db == u32::MAX {
            return false;
        }
        if !owned_bbs.contains(&db) {
            if !dom.dominates(db, outer_pre) {
                return false;
            }
            if !f32_args.contains(&v) {
                f32_args.push(v);
            }
            return true;
        }
        if db == outer_hdr {
            if in_chain && !outer_used.contains(&v) {
                outer_used.push(v);
            }
            return true;
        }
        in_chain && chain.contains(&db)
    };

    for inst in &ir.blocks[outer_hdr as usize].insts {
        match inst.op {
            Op::F32Bin(_, a, b) => {
                if !record_f32_ref(
                    a,
                    false,
                    &mut f32_args,
                    &mut outer_f32_used_in_chain,
                    &mut chain_consts,
                ) || !record_f32_ref(
                    b,
                    false,
                    &mut f32_args,
                    &mut outer_f32_used_in_chain,
                    &mut chain_consts,
                ) {
                    scan_ok = false;
                    break;
                }
            }
            Op::F32Un(_, a)
                if !record_f32_ref(
                    a,
                    false,
                    &mut f32_args,
                    &mut outer_f32_used_in_chain,
                    &mut chain_consts,
                ) =>
            {
                scan_ok = false;
                break;
            }
            _ => {}
        }
    }
    for &sp in &state_positions {
        if !record_f32_ref(
            inner_init_sl[sp],
            false,
            &mut f32_args,
            &mut outer_f32_used_in_chain,
            &mut chain_consts,
        ) {
            scan_ok = false;
        }
    }
    for &cb in &chain {
        for inst in &ir.blocks[cb as usize].insts {
            match inst.op {
                Op::F32Bin(_, a, b) => {
                    if !record_f32_ref(
                        a,
                        true,
                        &mut f32_args,
                        &mut outer_f32_used_in_chain,
                        &mut chain_consts,
                    ) || !record_f32_ref(
                        b,
                        true,
                        &mut f32_args,
                        &mut outer_f32_used_in_chain,
                        &mut chain_consts,
                    ) {
                        scan_ok = false;
                        break;
                    }
                }
                Op::F32Un(_, a)
                    if !record_f32_ref(
                        a,
                        true,
                        &mut f32_args,
                        &mut outer_f32_used_in_chain,
                        &mut chain_consts,
                    ) =>
                {
                    scan_ok = false;
                    break;
                }
                _ => {}
            }
        }
    }
    for chk in &checks {
        if !record_f32_ref(
            chk.a,
            true,
            &mut f32_args,
            &mut outer_f32_used_in_chain,
            &mut chain_consts,
        ) || !record_f32_ref(
            chk.b,
            true,
            &mut f32_args,
            &mut outer_f32_used_in_chain,
            &mut chain_consts,
        ) {
            scan_ok = false;
        }
    }
    for &sp in &state_positions {
        if !record_f32_ref(
            inner_back_sl[sp],
            true,
            &mut f32_args,
            &mut outer_f32_used_in_chain,
            &mut chain_consts,
        ) {
            scan_ok = false;
        }
    }
    if !scan_ok {
        return Ok(false);
    }

    // Assign pinned vregs:
    //   0..n_f32_args                : runtime f32_args
    //   + chain_consts               : one-time init_steps BcastConst
    //   + outer_f32_used_in_chain    : computed in pre_steps, live across inner loop
    //   + state_positions            : inner loop FP state params
    let mut val_vreg: HashMap<Val, u8> = fx_map();
    let mut const_pinned: HashMap<u32, u8> = fx_map();
    let mut next_pin: u8 = 0;
    let mut init_steps: Vec<OuterSimdStep> = Vec::new();

    for &fv in &f32_args {
        if next_pin >= MAX_OUTER_SIMD_VREGS {
            scan_ok = false;
            break;
        }
        val_vreg.insert(fv, next_pin);
        next_pin += 1;
    }
    for &bits in &chain_consts {
        if next_pin >= MAX_OUTER_SIMD_VREGS {
            scan_ok = false;
            break;
        }
        let Some(cidx) = intern_const(bits) else {
            scan_ok = false;
            break;
        };
        init_steps.push(OuterSimdStep::BcastConst {
            dst: next_pin,
            const_idx: cidx,
        });
        const_pinned.insert(bits, next_pin);
        next_pin += 1;
    }
    let mut outer_pinned_set: HashMap<Val, u8> = fx_map();
    for &ov in &outer_f32_used_in_chain {
        if next_pin >= MAX_OUTER_SIMD_VREGS {
            scan_ok = false;
            break;
        }
        outer_pinned_set.insert(ov, next_pin);
        val_vreg.insert(ov, next_pin);
        next_pin += 1;
    }
    let mut state_vregs: Vec<u8> = Vec::with_capacity(state_positions.len());
    for &sp in &state_positions {
        if next_pin >= MAX_OUTER_SIMD_VREGS {
            scan_ok = false;
            break;
        }
        let sv = inner_params[sp];
        val_vreg.insert(sv, next_pin);
        state_vregs.push(next_pin);
        next_pin += 1;
    }
    let n_pinned = next_pin;
    if !scan_ok || n_pinned >= MAX_OUTER_SIMD_VREGS {
        return Ok(false);
    }
    let mut max_vreg: u8 = n_pinned.saturating_sub(1);

    // Compile `pre_steps` (outer_hdr F32 ops + inner state initialization).
    let outer_insts: Vec<Inst> = ir.blocks[outer_hdr as usize].insts.clone();
    let mut pre_last_use: HashMap<Val, usize> = fx_map();
    for (idx, inst) in outer_insts.iter().enumerate() {
        match inst.op {
            Op::F32Bin(_, a, b) => {
                pre_last_use.insert(resolve_copy(a, def_op), idx);
                pre_last_use.insert(resolve_copy(b, def_op), idx);
            }
            Op::F32Un(_, a) => {
                pre_last_use.insert(resolve_copy(a, def_op), idx);
            }
            _ => {}
        }
    }
    for &ov in &outer_f32_used_in_chain {
        pre_last_use.insert(ov, usize::MAX);
    }
    for &sp in &state_positions {
        pre_last_use.insert(resolve_copy(inner_init_sl[sp], def_op), usize::MAX);
    }

    let mut pre_steps: Vec<OuterSimdStep> = Vec::new();
    let mut pre_vreg: HashMap<Val, u8> = val_vreg.clone();
    let mut in_use: u16 = (1u16 << n_pinned) - 1;
    let alloc_temp = |in_use: &mut u16, max_vreg: &mut u8| -> Option<u8> {
        for r in n_pinned..MAX_OUTER_SIMD_VREGS {
            if (*in_use & (1u16 << r)) == 0 {
                *in_use |= 1u16 << r;
                *max_vreg = (*max_vreg).max(r);
                return Some(r);
            }
        }
        None
    };
    let mut pre_ok = true;
    for (idx, inst) in outer_insts.iter().enumerate() {
        let Some(r) = inst.res else { continue };
        if ir.val_tys[r.0 as usize] != Ty::F32 || matches!(inst.op, Op::ConstF32(_) | Op::Copy(_)) {
            continue;
        }
        if !pre_last_use.contains_key(&r) {
            continue;
        }
        // Helper to obtain vreg for an operand in `pre_steps`, materializing unpinned ConstF32 into a temp.
        let mut ephem_temps: Vec<u8> = Vec::new();
        let mut get_pre_op = |raw_v: Val,
                              in_use: &mut u16,
                              max_vreg: &mut u8,
                              pre_steps: &mut Vec<OuterSimdStep>,
                              ephem: &mut Vec<u8>|
         -> Option<u8> {
            let v = resolve_copy(raw_v, def_op);
            if let Some(&vr) = pre_vreg.get(&v) {
                return Some(vr);
            }
            if let Some(bits) = const_f32(v, def_op) {
                if let Some(&vr) = const_pinned.get(&bits) {
                    return Some(vr);
                }
                let cidx = intern_const(bits)?;
                let t = alloc_temp(in_use, max_vreg)?;
                pre_steps.push(OuterSimdStep::BcastConst {
                    dst: t,
                    const_idx: cidx,
                });
                ephem.push(t);
                return Some(t);
            }
            None
        };

        let step_built: Option<OuterSimdStep> = match inst.op {
            Op::F32ConvertI32U(_) | Op::F32ConvertI32S(_) => {
                let signed = matches!(inst.op, Op::F32ConvertI32S(_));
                let dst = if let Some(&p) = outer_pinned_set.get(&r) {
                    p
                } else if let Some(t) = alloc_temp(&mut in_use, &mut max_vreg) {
                    pre_vreg.insert(r, t);
                    t
                } else {
                    pre_ok = false;
                    break;
                };
                Some(OuterSimdStep::CvtPxToF32 { dst, signed })
            }
            Op::F32Bin(bop, a, b) => {
                let (Some(lv), Some(rv)) = (
                    get_pre_op(
                        a,
                        &mut in_use,
                        &mut max_vreg,
                        &mut pre_steps,
                        &mut ephem_temps,
                    ),
                    get_pre_op(
                        b,
                        &mut in_use,
                        &mut max_vreg,
                        &mut pre_steps,
                        &mut ephem_temps,
                    ),
                ) else {
                    pre_ok = false;
                    break;
                };
                // Release dying temps so `dst` can reuse them in-place!
                for &et in &ephem_temps {
                    in_use &= !(1u16 << et);
                }
                for raw_op in [a, b] {
                    let ov = resolve_copy(raw_op, def_op);
                    if pre_last_use.get(&ov) == Some(&idx)
                        && let Some(&vr) = pre_vreg.get(&ov)
                        && vr >= n_pinned
                    {
                        in_use &= !(1u16 << vr);
                    }
                }
                let dst = if let Some(&p) = outer_pinned_set.get(&r) {
                    p
                } else if let Some(t) = alloc_temp(&mut in_use, &mut max_vreg) {
                    pre_vreg.insert(r, t);
                    t
                } else {
                    pre_ok = false;
                    break;
                };
                Some(OuterSimdStep::F32Bin {
                    op: bop,
                    dst,
                    lhs: lv,
                    rhs: rv,
                })
            }
            Op::F32Un(uop, a) => {
                let Some(sv) = get_pre_op(
                    a,
                    &mut in_use,
                    &mut max_vreg,
                    &mut pre_steps,
                    &mut ephem_temps,
                ) else {
                    pre_ok = false;
                    break;
                };
                for &et in &ephem_temps {
                    in_use &= !(1u16 << et);
                }
                let ov = resolve_copy(a, def_op);
                if pre_last_use.get(&ov) == Some(&idx)
                    && let Some(&vr) = pre_vreg.get(&ov)
                    && vr >= n_pinned
                {
                    in_use &= !(1u16 << vr);
                }
                let dst = if let Some(&p) = outer_pinned_set.get(&r) {
                    p
                } else if let Some(t) = alloc_temp(&mut in_use, &mut max_vreg) {
                    pre_vreg.insert(r, t);
                    t
                } else {
                    pre_ok = false;
                    break;
                };
                Some(OuterSimdStep::F32Un {
                    op: uop,
                    dst,
                    src: sv,
                })
            }
            _ => None,
        };
        if let Some(st) = step_built {
            pre_steps.push(st);
        }
    }
    if !pre_ok {
        return Ok(false);
    }
    // Initialize inner state vregs at end of `pre_steps`.
    for (mi, &sp) in state_positions.iter().enumerate() {
        let iv = resolve_copy(inner_init_sl[sp], def_op);
        let dst = state_vregs[mi];
        if let Some(bits) = const_f32(iv, def_op) {
            if let Some(&src) = const_pinned.get(&bits) {
                pre_steps.push(OuterSimdStep::Move { dst, src });
            } else if let Some(cidx) = intern_const(bits) {
                pre_steps.push(OuterSimdStep::BcastConst {
                    dst,
                    const_idx: cidx,
                });
            } else {
                pre_ok = false;
                break;
            }
        } else if let Some(&src) = pre_vreg.get(&iv) {
            if src != dst {
                pre_steps.push(OuterSimdStep::Move { dst, src });
            }
        } else {
            pre_ok = false;
            break;
        }
    }
    if !pre_ok {
        return Ok(false);
    }

    // Compile `inner_steps` + `backedge_copies`.
    enum InnerItem {
        Inst(Inst),
        Break {
            cop: CmpOp,
            break_on_true: bool,
            a: Val,
            b: Val,
            delta: i32,
        },
    }
    let mut items: Vec<InnerItem> = Vec::new();
    for (ci, &cb) in chain.iter().enumerate() {
        for &ins in &ir.blocks[cb as usize].insts {
            if let Some(r) = ins.res
                && ir.val_tys[r.0 as usize] == Ty::F32
                && matches!(ins.op, Op::F32Bin(..) | Op::F32Un(..))
            {
                items.push(InnerItem::Inst(ins));
            }
        }
        if ci < checks.len() {
            let chk = &checks[ci];
            items.push(InnerItem::Break {
                cop: chk.cop,
                break_on_true: chk.break_on_true,
                a: chk.a,
                b: chk.b,
                delta: deltas[ci],
            });
        }
    }
    let mut inner_last_use: HashMap<Val, usize> = fx_map();
    for (idx, item) in items.iter().enumerate() {
        match *item {
            InnerItem::Inst(ins) => match ins.op {
                Op::F32Bin(_, a, b) => {
                    inner_last_use.insert(resolve_copy(a, def_op), idx);
                    inner_last_use.insert(resolve_copy(b, def_op), idx);
                }
                Op::F32Un(_, a) => {
                    inner_last_use.insert(resolve_copy(a, def_op), idx);
                }
                _ => {}
            },
            InnerItem::Break { a, b, .. } => {
                inner_last_use.insert(resolve_copy(a, def_op), idx);
                inner_last_use.insert(resolve_copy(b, def_op), idx);
            }
        }
    }
    for &sp in &state_positions {
        inner_last_use.insert(resolve_copy(inner_back_sl[sp], def_op), usize::MAX);
    }

    let mut inner_vreg: HashMap<Val, u8> = val_vreg;
    let mut inner_steps: Vec<OuterSimdStep> = Vec::new();
    in_use = (1u16 << n_pinned) - 1;
    let get_in_vreg = |raw_v: Val, inner_vreg: &HashMap<Val, u8>| -> Option<u8> {
        let v = resolve_copy(raw_v, def_op);
        if let Some(&vr) = inner_vreg.get(&v) {
            return Some(vr);
        }
        if let Some(bits) = const_f32(v, def_op) {
            return const_pinned.get(&bits).copied();
        }
        None
    };
    let mut inner_ok = true;
    for (idx, item) in items.iter().enumerate() {
        match *item {
            InnerItem::Inst(ins) => {
                let r = ins.res.unwrap();
                if !inner_last_use.contains_key(&r) {
                    continue;
                }
                match ins.op {
                    Op::F32Bin(bop, a, b) => {
                        let (Some(lv), Some(rv)) =
                            (get_in_vreg(a, &inner_vreg), get_in_vreg(b, &inner_vreg))
                        else {
                            inner_ok = false;
                            break;
                        };
                        for raw_op in [a, b] {
                            let ov = resolve_copy(raw_op, def_op);
                            if inner_last_use.get(&ov) == Some(&idx)
                                && let Some(&vr) = inner_vreg.get(&ov)
                                && vr >= n_pinned
                            {
                                in_use &= !(1u16 << vr);
                            }
                        }
                        let Some(dst) = alloc_temp(&mut in_use, &mut max_vreg) else {
                            inner_ok = false;
                            break;
                        };
                        inner_vreg.insert(r, dst);
                        inner_steps.push(OuterSimdStep::F32Bin {
                            op: bop,
                            dst,
                            lhs: lv,
                            rhs: rv,
                        });
                    }
                    Op::F32Un(uop, a) => {
                        let Some(sv) = get_in_vreg(a, &inner_vreg) else {
                            inner_ok = false;
                            break;
                        };
                        let ov = resolve_copy(a, def_op);
                        if inner_last_use.get(&ov) == Some(&idx)
                            && let Some(&vr) = inner_vreg.get(&ov)
                            && vr >= n_pinned
                        {
                            in_use &= !(1u16 << vr);
                        }
                        let Some(dst) = alloc_temp(&mut in_use, &mut max_vreg) else {
                            inner_ok = false;
                            break;
                        };
                        inner_vreg.insert(r, dst);
                        inner_steps.push(OuterSimdStep::F32Un {
                            op: uop,
                            dst,
                            src: sv,
                        });
                    }
                    _ => {}
                }
            }
            InnerItem::Break {
                cop,
                break_on_true,
                a,
                b,
                delta,
            } => {
                let (Some(lv), Some(rv)) =
                    (get_in_vreg(a, &inner_vreg), get_in_vreg(b, &inner_vreg))
                else {
                    inner_ok = false;
                    break;
                };
                inner_steps.push(OuterSimdStep::BreakIf {
                    cop,
                    break_on_true,
                    lhs: lv,
                    rhs: rv,
                    delta_after: delta,
                });
                for raw_op in [a, b] {
                    let ov = resolve_copy(raw_op, def_op);
                    if inner_last_use.get(&ov) == Some(&idx)
                        && let Some(&vr) = inner_vreg.get(&ov)
                        && vr >= n_pinned
                    {
                        in_use &= !(1u16 << vr);
                    }
                }
            }
        }
    }
    if !inner_ok {
        return Ok(false);
    }
    let mut backedge_copies: Vec<(u8, u8)> = Vec::with_capacity(state_positions.len());
    for (mi, &sp) in state_positions.iter().enumerate() {
        let Some(src) = get_in_vreg(inner_back_sl[sp], &inner_vreg) else {
            inner_ok = false;
            break;
        };
        backedge_copies.push((state_vregs[mi], src));
    }
    let n_vregs = (max_vreg + 1).max(n_pinned);
    if !inner_ok || n_vregs > MAX_OUTER_SIMD_VREGS {
        return Ok(false);
    }

    // 6. Rewrite CFG: static constant safe bounds replace directly; dynamic bounds get a guard.
    let static_safe = match (const_i32(start_px, def_op), end_px) {
        (Some(cs), EndPx::Const(ce)) => {
            let su = cs as u32;
            let eu = ce as u32;
            su < eu && eu - su >= 4 && (!uses_unsigned_cvt || eu <= i32::MAX as u32)
        }
        _ => false,
    };
    if !static_safe && outside_uses_total_next && dom.preds(outer_exit.0) != [outer_latch] {
        // Dynamic-bound fast+slow split can only materialize an exit block param for
        // `total_next` when `outer_latch` is `outer_exit`'s sole predecessor.
        return Ok(false);
    }
    if ir.blocks.len() + 4 > MAX_BLOCKS_PER_FN
        || ir.val_tys.len() + 8 > MAX_IR_VALS_PER_FN
        || ir.val_pool.len() + f32_args.len() + outer_exit_args_vec.len() * 2 + 10
            > MAX_VAL_POOL_PER_FN
    {
        return Ok(false);
    }

    let desc_idx = ir.outer_simd_loops.len() as u32;
    ir.outer_simd_loops.push(OuterSimdLoopDesc {
        n_f32_args: f32_args.len() as u8,
        n_vregs,
        const_f32s,
        base_it,
        inner_trips,
        init_steps,
        pre_steps,
        inner_steps,
        backedge_copies,
    });

    let mut push_val = |ir: &mut IrFunc, ty: Ty, bb: u32, op: Option<Op>| -> Val {
        let v = ir.push_val(ty);
        def_block.push(bb);
        def_op.push(op);
        v
    };

    if static_safe {
        let EndPx::Const(ce) = end_px else {
            unreachable!()
        };
        let end_v = push_val(ir, Ty::I32, outer_pre, Some(Op::ConstI32(ce)));
        let mut simd_args_vec = Vec::with_capacity(2 + f32_args.len());
        simd_args_vec.push(start_px);
        simd_args_vec.push(end_v);
        simd_args_vec.extend_from_slice(&f32_args);
        let simd_args = ir.push_pool(&simd_args_vec)?;
        let simd_op = Op::SimdOuterLoop {
            desc_idx,
            args: simd_args,
        };
        let vec_sum = push_val(ir, Ty::I32, outer_pre, Some(simd_op));
        let add_op = Op::I32Bin(IntBinOp::Add, init_total, vec_sum);
        let total_final = push_val(ir, Ty::I32, outer_pre, Some(add_op));
        ir.blocks[outer_pre as usize].insts.push(Inst {
            res: Some(end_v),
            op: Op::ConstI32(ce),
        });
        ir.blocks[outer_pre as usize].insts.push(Inst {
            res: Some(vec_sum),
            op: simd_op,
        });
        ir.blocks[outer_pre as usize].insts.push(Inst {
            res: Some(total_final),
            op: add_op,
        });
        let mapped_exit_vec: Vec<Val> = outer_exit_args_vec
            .iter()
            .map(|&v| if v == total_next { total_final } else { v })
            .collect();
        let mapped_exit = ir.push_pool(&mapped_exit_vec)?;
        ir.blocks[outer_pre as usize].term = Term::Jump {
            target: outer_exit,
            args: mapped_exit,
        };

        if outside_uses_total_next {
            let mut pool = std::mem::take(&mut ir.val_pool);
            let subst_total = |v: &mut Val| {
                if *v == total_next {
                    *v = total_final;
                }
            };
            for (bi, bb) in ir.blocks.iter_mut().enumerate() {
                if owned_bbs.contains(&(bi as u32)) {
                    continue;
                }
                for ins in &mut bb.insts {
                    rewrite_op_uses_with(&mut ins.op, &mut pool, subst_total);
                    if let Some(r) = ins.res {
                        def_op[r.0 as usize] = Some(ins.op);
                    }
                }
                rewrite_term_uses_with(&mut bb.term, &mut pool, &ir.br_tables, subst_total);
            }
            ir.val_pool = pool;
        }
        for &b in &owned_bbs {
            ir.blocks[b as usize].params.clear();
            ir.blocks[b as usize].insts.clear();
            ir.blocks[b as usize].term = Term::Unreachable;
            ir.blocks[b as usize].is_loop_header = false;
        }
    } else {
        // Dynamic bounds: guard `start_px <u end_px` (and `end_px <=u i32::MAX` if unsigned cvt),
        // keeping the exact original scalar loop on the slow path!
        let fast_bb = BlockId(ir.blocks.len() as u32);
        let mut fast_insts: Vec<Inst> = Vec::new();
        let end_v = match end_px {
            EndPx::Val(ev) => ev,
            EndPx::Const(ce) => {
                let v = push_val(ir, Ty::I32, outer_pre, Some(Op::ConstI32(ce)));
                ir.blocks[outer_pre as usize].insts.push(Inst {
                    res: Some(v),
                    op: Op::ConstI32(ce),
                });
                v
            }
        };
        let mut simd_args_vec = Vec::with_capacity(2 + f32_args.len());
        simd_args_vec.push(start_px);
        simd_args_vec.push(end_v);
        simd_args_vec.extend_from_slice(&f32_args);
        let simd_args = ir.push_pool(&simd_args_vec)?;
        let simd_op = Op::SimdOuterLoop {
            desc_idx,
            args: simd_args,
        };
        let vec_sum = push_val(ir, Ty::I32, fast_bb.0, Some(simd_op));
        let add_op = Op::I32Bin(IntBinOp::Add, init_total, vec_sum);
        let total_final = push_val(ir, Ty::I32, fast_bb.0, Some(add_op));
        fast_insts.push(Inst {
            res: Some(vec_sum),
            op: simd_op,
        });
        fast_insts.push(Inst {
            res: Some(total_final),
            op: add_op,
        });
        let exit_param_opt =
            outside_uses_total_next.then(|| push_val(ir, Ty::I32, outer_exit.0, None));
        let mut mapped_exit_vec: Vec<Val> = outer_exit_args_vec
            .iter()
            .map(|&v| if v == total_next { total_final } else { v })
            .collect();
        if let Some(exit_param) = exit_param_opt {
            touched.insert(outer_exit.0);
            ir.blocks[outer_exit.0 as usize].params.push(exit_param);
            mapped_exit_vec.push(total_final);
            let mut slow_exit_vec = outer_exit_args_vec.clone();
            slow_exit_vec.push(total_next);
            let slow_exit_range = ir.push_pool(&slow_exit_vec)?;
            if let Term::CmpBranch {
                then_args,
                else_args,
                ..
            } = &mut ir.blocks[outer_latch as usize].term
            {
                if stay_on_then {
                    *else_args = slow_exit_range;
                } else {
                    *then_args = slow_exit_range;
                }
            }
            let mut pool = std::mem::take(&mut ir.val_pool);
            let subst_total = |v: &mut Val| {
                if *v == total_next {
                    *v = exit_param;
                }
            };
            for (bi, bb) in ir.blocks.iter_mut().enumerate() {
                if owned_bbs.contains(&(bi as u32)) {
                    continue;
                }
                for ins in &mut bb.insts {
                    rewrite_op_uses_with(&mut ins.op, &mut pool, subst_total);
                    if let Some(r) = ins.res {
                        def_op[r.0 as usize] = Some(ins.op);
                    }
                }
                rewrite_term_uses_with(&mut bb.term, &mut pool, &ir.br_tables, subst_total);
            }
            ir.val_pool = pool;
        }
        let mapped_exit = ir.push_pool(&mapped_exit_vec)?;
        ir.blocks.push(Block {
            params: Vec::new(),
            insts: fast_insts,
            term: Term::Jump {
                target: outer_exit,
                args: mapped_exit,
            },
            is_loop_header: false,
            preds: 1,
        });
        if uses_unsigned_cvt {
            let guard2_bb = BlockId(ir.blocks.len() as u32);
            let slow_args2 = ir.push_pool(&pre_args_vec)?;
            ir.blocks.push(Block {
                params: Vec::new(),
                insts: Vec::new(),
                term: Term::CmpBranch {
                    kind: CmpBranchKind::I32Imm(CmpOp::LeU, i32::MAX),
                    a: end_v,
                    b: end_v,
                    then_bb: fast_bb,
                    then_args: ValRange::EMPTY,
                    else_bb: BlockId(outer_hdr),
                    else_args: slow_args2,
                },
                is_loop_header: false,
                preds: 1,
            });
            ir.blocks[outer_pre as usize].term = Term::CmpBranch {
                kind: CmpBranchKind::I32(CmpOp::LtU),
                a: start_px,
                b: end_v,
                then_bb: guard2_bb,
                then_args: ValRange::EMPTY,
                else_bb: BlockId(outer_hdr),
                else_args: pre_args,
            };
        } else {
            ir.blocks[outer_pre as usize].term = Term::CmpBranch {
                kind: CmpBranchKind::I32(CmpOp::LtU),
                a: start_px,
                b: end_v,
                then_bb: fast_bb,
                then_args: ValRange::EMPTY,
                else_bb: BlockId(outer_hdr),
                else_args: pre_args,
            };
        }
    }

    touched.insert(outer_pre);
    for b in owned_bbs {
        touched.insert(b);
    }

    Ok(true)
}
