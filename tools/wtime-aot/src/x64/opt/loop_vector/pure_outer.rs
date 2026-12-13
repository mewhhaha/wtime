//! Outer-loop SIMD matching and verification for pure nested `f32` escape-time loops.

use super::super::{CfgDom, HashSet, Res, fx_set};
use super::pure_outer_lower::{PureOuterLowerCtx, PureOuterMatch, try_lower_pure_outer_loop};
use crate::x64::ir::{
    BlockId, CmpBranchKind, CmpOp, FloatBinOp, FloatUnOp, IntBinOp, IrFunc, Op, Term, Ty, Val,
    ValRange,
};

#[derive(Clone, Copy)]
pub(super) enum EndPx {
    Const(i32),
    Val(Val),
}

pub(super) struct InnerCheck {
    pub(super) cop: CmpOp,
    pub(super) break_on_true: bool,
    pub(super) a: Val,
    pub(super) b: Val,
    pub(super) off: i32,
}

pub(super) fn resolve_copy(mut v: Val, def_op: &[Option<Op>]) -> Val {
    for _ in 0..8 {
        if let Some(Op::Copy(src)) = def_op.get(v.0 as usize).copied().flatten() {
            v = src;
        } else {
            break;
        }
    }
    v
}

pub(super) fn const_i32(v: Val, def_op: &[Option<Op>]) -> Option<i32> {
    let rv = resolve_copy(v, def_op);
    match def_op.get(rv.0 as usize).copied().flatten() {
        Some(Op::ConstI32(c)) => Some(c),
        _ => None,
    }
}

pub(super) fn const_f32(v: Val, def_op: &[Option<Op>]) -> Option<u32> {
    let rv = resolve_copy(v, def_op);
    match def_op.get(rv.0 as usize).copied().flatten() {
        Some(Op::ConstF32(b)) => Some(b),
        _ => None,
    }
}

/// Outer-loop SIMD vectorization for pure nested `f32` loops with early-exit FP breaks and
/// associative wrapping `i32` sum reductions (`Op::SimdOuterLoop`).
///
/// Recognizes a counted outer loop (`px` stepping by `+1` over `[start_px, end_px)` with a
/// wrapping `i32` sum accumulator `total += res_it`) containing a pure, memory-free, trap-free
/// counted `f32` inner loop with `1..=4` sequential early-exit FP checks breaking with
/// `it + off_j` (e.g. Mandelbrot/Julia escape-time loops, Newton/root-finding iteration counts).
///
/// Compiles the loop body into an ISA-independent virtual-register micro-program
/// (`OuterSimdLoopDesc`, `<= 12` vregs) lowered to 16-wide AVX-512 (`zmm` + `k1`), 8-wide AVX2
/// (`ymm`), 4-wide SSE2 (`xmm`), and 4-wide AArch64 NEON with exact IEEE-754 arithmetic (NO FMA)
/// and exact Wasm NaN comparison semantics. Dynamic bounds are runtime-guarded (`start_px <u end_px`
/// and `end_px <=u i32::MAX` when unsigned `px -> f32` conversion is used) with unmodified scalar
/// fallback on edge cases.
pub(in crate::x64::opt) fn vectorize_pure_outer_loops(ir: &mut IrFunc, dom: &CfgDom) -> Res<bool> {
    if ir.blocks.len() < 3
        || dom.rpo.is_empty()
        || !ir
            .blocks
            .iter()
            .skip(1)
            .any(|b| b.is_loop_header && b.params.len() == 2)
    {
        return Ok(false);
    }

    let mut def_tables: Option<(Vec<u32>, Vec<Option<Op>>)> = None;

    let mut changed = false;
    let mut touched: HashSet<u32> = fx_set();
    let orig_n_blocks = ir.blocks.len() as u32;

    for outer_hdr in 1..orig_n_blocks {
        if touched.contains(&outer_hdr)
            || !ir.blocks[outer_hdr as usize].is_loop_header
            || ir.blocks[outer_hdr as usize].params.len() != 2
        {
            continue;
        }
        let p0 = ir.blocks[outer_hdr as usize].params[0];
        let p1 = ir.blocks[outer_hdr as usize].params[1];
        if ir.val_tys[p0.0 as usize] != Ty::I32 || ir.val_tys[p1.0 as usize] != Ty::I32 {
            continue;
        }

        // Unique dominating outside pred `outer_pre` (`Jump`) and unique backedge `outer_latch`.
        let mut pre_opt = None;
        let mut latch_opt = None;
        let mut preds_ok = true;
        for &p in dom.preds(outer_hdr) {
            if dom.dominates(outer_hdr, p) {
                if latch_opt.is_some() {
                    preds_ok = false;
                    break;
                }
                latch_opt = Some(p);
            } else {
                if pre_opt.is_some() {
                    preds_ok = false;
                    break;
                }
                pre_opt = Some(p);
            }
        }
        let (Some(outer_pre), Some(outer_latch)) = (pre_opt, latch_opt) else {
            continue;
        };
        if !preds_ok
            || touched.contains(&outer_pre)
            || touched.contains(&outer_latch)
            || outer_latch == outer_hdr
            || !dom.dominates(outer_pre, outer_hdr)
        {
            continue;
        }
        let Term::Jump {
            target: pre_tgt,
            args: pre_args,
        } = ir.blocks[outer_pre as usize].term
        else {
            continue;
        };
        if pre_tgt.0 != outer_hdr || pre_args.len != 2 {
            continue;
        }
        let pre_args_vec: Vec<Val> = ir.pool_slice(pre_args).to_vec();

        // Match `outer_latch(res_it)`: `total_next = res_it + total_p`, optional `px_next = px_p + 1`,
        // `CmpBranch` backedge to `outer_hdr` vs exit to `outer_exit`.
        if ir.blocks[outer_latch as usize].params.len() != 1 {
            continue;
        }
        let res_it_p = ir.blocks[outer_latch as usize].params[0];
        if ir.val_tys[res_it_p.0 as usize] != Ty::I32 {
            continue;
        }
        let (def_block, def_op) = def_tables.get_or_insert_with(|| {
            let n_vals = ir.val_tys.len();
            let mut db: Vec<u32> = vec![u32::MAX; n_vals];
            let mut dop: Vec<Option<Op>> = vec![None; n_vals];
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
                        dop[r.0 as usize] = Some(inst.op);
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
            (db, dop)
        });
        let mut total_pos_opt: Option<(usize, Val)> = None; // (pos in outer_hdr.params, total_next)
        let mut latch_px_next: Option<(usize, Val)> = None;
        let mut latch_ok = true;
        for inst in &ir.blocks[outer_latch as usize].insts {
            match (inst.res, inst.op) {
                (Some(r), Op::I32Bin(IntBinOp::Add, a, b)) if total_pos_opt.is_none() => {
                    let ra = resolve_copy(a, def_op);
                    let rb = resolve_copy(b, def_op);
                    if (ra == res_it_p && rb == p0) || (rb == res_it_p && ra == p0) {
                        total_pos_opt = Some((0, r));
                    } else if (ra == res_it_p && rb == p1) || (rb == res_it_p && ra == p1) {
                        total_pos_opt = Some((1, r));
                    } else {
                        latch_ok = false;
                        break;
                    }
                }
                (Some(r), Op::I32BinImm(IntBinOp::Add, a, 1)) if latch_px_next.is_none() => {
                    let ra = resolve_copy(a, def_op);
                    if ra == p0 {
                        latch_px_next = Some((0, r));
                    } else if ra == p1 {
                        latch_px_next = Some((1, r));
                    } else {
                        latch_ok = false;
                        break;
                    }
                }
                (Some(r), Op::I32Bin(IntBinOp::Add, a, b)) if latch_px_next.is_none() => {
                    let ra = resolve_copy(a, def_op);
                    let rb = resolve_copy(b, def_op);
                    if (ra == p0 && const_i32(rb, def_op) == Some(1))
                        || (rb == p0 && const_i32(ra, def_op) == Some(1))
                    {
                        latch_px_next = Some((0, r));
                    } else if (ra == p1 && const_i32(rb, def_op) == Some(1))
                        || (rb == p1 && const_i32(ra, def_op) == Some(1))
                    {
                        latch_px_next = Some((1, r));
                    } else {
                        latch_ok = false;
                        break;
                    }
                }
                (Some(_), Op::ConstI32(_)) => {}
                _ => {
                    latch_ok = false;
                    break;
                }
            }
        }
        let (true, Some((total_pos, total_next))) = (latch_ok, total_pos_opt) else {
            continue;
        };
        let px_pos = 1 - total_pos;
        let px_p = ir.blocks[outer_hdr as usize].params[px_pos];
        let init_total = pre_args_vec[total_pos];
        let start_px = pre_args_vec[px_pos];

        // Find `px_next = px_p + 1` either in `outer_latch` or in `outer_hdr`.
        let mut px_next_opt: Option<Val> =
            latch_px_next.and_then(|(pos, v)| (pos == px_pos).then_some(v));
        let mut uses_unsigned_cvt = false;
        let mut outer_hdr_ok = true;
        for inst in &ir.blocks[outer_hdr as usize].insts {
            match (inst.res, inst.op) {
                (Some(r), Op::I32BinImm(IntBinOp::Add, a, 1))
                    if resolve_copy(a, def_op) == px_p =>
                {
                    px_next_opt = Some(r);
                }
                (Some(r), Op::I32Bin(IntBinOp::Add, a, b))
                    if (resolve_copy(a, def_op) == px_p && const_i32(b, def_op) == Some(1))
                        || (resolve_copy(b, def_op) == px_p && const_i32(a, def_op) == Some(1)) =>
                {
                    px_next_opt = Some(r);
                }
                (Some(_), Op::F32ConvertI32U(a)) if resolve_copy(a, def_op) == px_p => {
                    uses_unsigned_cvt = true;
                }
                (Some(_), Op::F32ConvertI32S(a)) if resolve_copy(a, def_op) == px_p => {}
                (
                    Some(_),
                    Op::F32Bin(
                        FloatBinOp::Add | FloatBinOp::Sub | FloatBinOp::Mul | FloatBinOp::Div,
                        ..,
                    )
                    | Op::F32Un(FloatUnOp::Neg | FloatUnOp::Abs | FloatUnOp::Sqrt, _)
                    | Op::ConstF32(_)
                    | Op::ConstI32(_)
                    | Op::Copy(_),
                ) => {}
                _ => {
                    outer_hdr_ok = false;
                    break;
                }
            }
        }
        let (true, Some(px_next)) = (outer_hdr_ok, px_next_opt) else {
            continue;
        };

        // Match `outer_latch.term`: `CmpBranch` testing `px_next != / <u end_px` -> `outer_hdr` vs `outer_exit`.
        let Term::CmpBranch {
            kind: lkind,
            a: la,
            b: lb,
            then_bb: ltb,
            then_args: lta,
            else_bb: leb,
            else_args: lea,
        } = ir.blocks[outer_latch as usize].term
        else {
            continue;
        };
        let (stay_on_then, back_args, outer_exit, outer_exit_args) =
            if ltb.0 == outer_hdr && leb.0 != outer_hdr {
                (true, lta, leb, lea)
            } else if leb.0 == outer_hdr && ltb.0 != outer_hdr {
                (false, lea, ltb, lta)
            } else {
                continue;
            };
        if outer_exit.0 == 0 || back_args.len != 2 {
            continue;
        }
        let back_sl = ir.pool_slice(back_args);
        if resolve_copy(back_sl[total_pos], def_op) != total_next
            || resolve_copy(back_sl[px_pos], def_op) != px_next
        {
            continue;
        }
        let end_px_opt: Option<(CmpOp, EndPx)> = match lkind {
            CmpBranchKind::I32Imm(cop, imm) if resolve_copy(la, def_op) == px_next => {
                let sc = if stay_on_then { cop } else { cop.invert_int() };
                Some((sc, EndPx::Const(imm)))
            }
            CmpBranchKind::I32(cop) => {
                let sc = if stay_on_then { cop } else { cop.invert_int() };
                let rla = resolve_copy(la, def_op);
                let rlb = resolve_copy(lb, def_op);
                if rla == px_next {
                    Some((
                        sc,
                        const_i32(rlb, def_op).map_or(EndPx::Val(rlb), EndPx::Const),
                    ))
                } else if rlb == px_next {
                    Some((
                        sc.swap(),
                        const_i32(rla, def_op).map_or(EndPx::Val(rla), EndPx::Const),
                    ))
                } else {
                    None
                }
            }
            _ => None,
        };
        let Some((outer_stay_cop, end_px)) = end_px_opt else {
            continue;
        };
        if !matches!(outer_stay_cop, CmpOp::Ne | CmpOp::LtU) {
            continue;
        }
        if let EndPx::Val(ev) = end_px {
            let db = def_block[ev.0 as usize];
            if db == u32::MAX || !dom.dominates(db, outer_pre) {
                continue;
            }
        }

        // 2. Match `outer_hdr.term`: `Jump -> inner_hdr(inner_init_args)`.
        let Term::Jump {
            target: inner_hdr_id,
            args: inner_init_args,
        } = ir.blocks[outer_hdr as usize].term
        else {
            continue;
        };
        let inner_hdr = inner_hdr_id.0;
        if inner_hdr == outer_hdr
            || inner_hdr == outer_latch
            || inner_hdr == outer_exit.0
            || touched.contains(&inner_hdr)
            || !ir.blocks[inner_hdr as usize].is_loop_header
            || dom.preds(inner_hdr).len() != 2
            || !dom.preds(inner_hdr).contains(&outer_hdr)
        {
            continue;
        }
        let inner_params = &ir.blocks[inner_hdr as usize].params;
        if inner_params.len() < 2
            || inner_params.len() > 5
            || inner_init_args.len as usize != inner_params.len()
        {
            continue;
        }
        let inner_init_sl = ir.pool_slice(inner_init_args);
        let mut it_pos_opt: Option<usize> = None;
        let mut state_positions: Vec<usize> = Vec::new();
        let mut inner_params_ok = true;
        for (pi, &ip) in inner_params.iter().enumerate() {
            match ir.val_tys[ip.0 as usize] {
                Ty::I32 if it_pos_opt.is_none() => it_pos_opt = Some(pi),
                Ty::F32 => state_positions.push(pi),
                _ => {
                    inner_params_ok = false;
                    break;
                }
            }
        }
        let (true, Some(it_pos)) = (inner_params_ok, it_pos_opt) else {
            continue;
        };
        if state_positions.is_empty() {
            continue;
        }
        let it_p = inner_params[it_pos];
        let Some(c_init_it) = const_i32(inner_init_sl[it_pos], def_op) else {
            continue;
        };

        // 3. Trace linear inner loop chain `chain = [b0=inner_hdr, ..., inner_latch]` (`1..=4` blocks)
        //    collecting early-exit `F32` checks and optional break trampoline blocks.
        let mut chain: Vec<u32> = Vec::new();
        let mut checks: Vec<InnerCheck> = Vec::new();
        let mut break_tramps: Vec<u32> = Vec::new();
        let mut it_next_opt: Option<(Val, i32)> = None;
        let mut inner_latch_info: Option<(u32, ValRange, Val, i32, CmpOp)> = None; // (latch_bb, back_args, nat_out, max_it, stay_cop)

        let match_break_arm =
            |cur_b: u32, tgt: BlockId, targs: ValRange| -> Option<(Option<u32>, i32)> {
                let off_of_val = |v: Val, allowed_bb: u32| -> Option<i32> {
                    let rv = resolve_copy(v, def_op);
                    if rv == it_p {
                        return Some(0);
                    }
                    if def_block[rv.0 as usize] == allowed_bb {
                        match def_op[rv.0 as usize] {
                            Some(Op::I32BinImm(IntBinOp::Add, a, k))
                                if resolve_copy(a, def_op) == it_p =>
                            {
                                return Some(k);
                            }
                            Some(Op::I32Bin(IntBinOp::Add, a, b)) => {
                                let ra = resolve_copy(a, def_op);
                                let rb = resolve_copy(b, def_op);
                                if ra == it_p {
                                    return const_i32(rb, def_op);
                                }
                                if rb == it_p {
                                    return const_i32(ra, def_op);
                                }
                            }
                            _ => {}
                        }
                    }
                    None
                };
                if tgt.0 == outer_latch && targs.len == 1 {
                    let v = ir.pool_slice(targs)[0];
                    return off_of_val(v, cur_b).map(|k| (None, k));
                }
                if targs.len == 0
                    && tgt.0 != 0
                    && tgt.0 != outer_hdr
                    && tgt.0 != inner_hdr
                    && tgt.0 != outer_latch
                    && !touched.contains(&tgt.0)
                    && dom.preds(tgt.0) == [cur_b]
                    && ir.blocks[tgt.0 as usize].params.is_empty()
                {
                    let mut tramp_ok = true;
                    for ins in &ir.blocks[tgt.0 as usize].insts {
                        match (ins.res, ins.op) {
                            (Some(_), Op::I32BinImm(IntBinOp::Add, a, _))
                                if resolve_copy(a, def_op) == it_p => {}
                            (Some(_), Op::ConstI32(_)) => {}
                            _ => {
                                tramp_ok = false;
                                break;
                            }
                        }
                    }
                    if tramp_ok
                        && let Term::Jump {
                            target: jt,
                            args: ja,
                        } = ir.blocks[tgt.0 as usize].term
                        && jt.0 == outer_latch
                        && ja.len == 1
                    {
                        let v = ir.pool_slice(ja)[0];
                        return off_of_val(v, tgt.0).map(|k| (Some(tgt.0), k));
                    }
                }
                None
            };

        let mut cur_b = inner_hdr;
        let mut chain_ok = true;
        for _step_b in 0..5 {
            if chain.contains(&cur_b) || touched.contains(&cur_b) {
                chain_ok = false;
                break;
            }
            chain.push(cur_b);
            for inst in &ir.blocks[cur_b as usize].insts {
                match (inst.res, inst.op) {
                    (
                        Some(_),
                        Op::F32Bin(
                            FloatBinOp::Add | FloatBinOp::Sub | FloatBinOp::Mul | FloatBinOp::Div,
                            ..,
                        )
                        | Op::F32Un(FloatUnOp::Neg | FloatUnOp::Abs | FloatUnOp::Sqrt, _)
                        | Op::ConstF32(_)
                        | Op::ConstI32(_)
                        | Op::Copy(_),
                    ) => {}
                    (Some(r), Op::I32BinImm(IntBinOp::Add, a, k))
                        if resolve_copy(a, def_op) == it_p && (1..=16).contains(&k) =>
                    {
                        it_next_opt = Some((r, k));
                    }
                    _ => {
                        chain_ok = false;
                        break;
                    }
                }
            }
            if !chain_ok {
                break;
            }

            match ir.blocks[cur_b as usize].term {
                Term::CmpBranch {
                    kind: CmpBranchKind::F32(cop),
                    a,
                    b,
                    then_bb,
                    then_args,
                    else_bb,
                    else_args,
                } if checks.len() < 4 => {
                    let tb = match_break_arm(cur_b, then_bb, then_args);
                    let eb = match_break_arm(cur_b, else_bb, else_args);
                    match (tb, eb) {
                        (Some((tr, off)), None) if else_args.len == 0 => {
                            if let Some(tbb) = tr {
                                break_tramps.push(tbb);
                            }
                            checks.push(InnerCheck {
                                cop,
                                break_on_true: true,
                                a: resolve_copy(a, def_op),
                                b: resolve_copy(b, def_op),
                                off,
                            });
                            let nxt = else_bb.0;
                            if dom.preds(nxt) != [cur_b]
                                || !ir.blocks[nxt as usize].params.is_empty()
                            {
                                chain_ok = false;
                                break;
                            }
                            cur_b = nxt;
                        }
                        (None, Some((tr, off))) if then_args.len == 0 => {
                            if let Some(tbb) = tr {
                                break_tramps.push(tbb);
                            }
                            checks.push(InnerCheck {
                                cop,
                                break_on_true: false,
                                a: resolve_copy(a, def_op),
                                b: resolve_copy(b, def_op),
                                off,
                            });
                            let nxt = then_bb.0;
                            if dom.preds(nxt) != [cur_b]
                                || !ir.blocks[nxt as usize].params.is_empty()
                            {
                                chain_ok = false;
                                break;
                            }
                            cur_b = nxt;
                        }
                        _ => {
                            chain_ok = false;
                            break;
                        }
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
                    let Some((it_next, _)) = it_next_opt else {
                        chain_ok = false;
                        break;
                    };
                    let match_nat_exit =
                        |tgt: BlockId, targs: ValRange| -> Option<(Option<u32>, Val)> {
                            if tgt.0 == outer_latch && targs.len == 1 {
                                return Some((None, ir.pool_slice(targs)[0]));
                            }
                            if targs.len == 0
                                && tgt.0 != 0
                                && tgt.0 != outer_hdr
                                && tgt.0 != inner_hdr
                                && tgt.0 != outer_latch
                                && !touched.contains(&tgt.0)
                                && dom.preds(tgt.0) == [cur_b]
                                && ir.blocks[tgt.0 as usize].params.is_empty()
                                && ir.blocks[tgt.0 as usize]
                                    .insts
                                    .iter()
                                    .all(|ins| matches!(ins.op, Op::ConstI32(_) | Op::Copy(_)))
                                && let Term::Jump {
                                    target: jt,
                                    args: ja,
                                } = ir.blocks[tgt.0 as usize].term
                                && jt.0 == outer_latch
                                && ja.len == 1
                            {
                                return Some((Some(tgt.0), ir.pool_slice(ja)[0]));
                            }
                            None
                        };
                    let (back_on_then, back_args, nat_tramp, nat_out_val) = if then_bb.0
                        == inner_hdr
                        && let Some((tr, nv)) = match_nat_exit(else_bb, else_args)
                    {
                        (true, then_args, tr, nv)
                    } else if else_bb.0 == inner_hdr
                        && let Some((tr, nv)) = match_nat_exit(then_bb, then_args)
                    {
                        (false, else_args, tr, nv)
                    } else {
                        chain_ok = false;
                        break;
                    };
                    if let Some(tbb) = nat_tramp {
                        break_tramps.push(tbb);
                    }
                    let cmp_info = match kind {
                        CmpBranchKind::I32Imm(cop, imm) if resolve_copy(a, def_op) == it_next => {
                            let sc = if back_on_then { cop } else { cop.invert_int() };
                            Some((sc, imm))
                        }
                        CmpBranchKind::I32(cop) => {
                            let sc = if back_on_then { cop } else { cop.invert_int() };
                            let ra = resolve_copy(a, def_op);
                            let rb = resolve_copy(b, def_op);
                            if ra == it_next {
                                const_i32(rb, def_op).map(|m| (sc, m))
                            } else if rb == it_next {
                                const_i32(ra, def_op).map(|m| (sc.swap(), m))
                            } else {
                                None
                            }
                        }
                        _ => None,
                    };
                    let Some((sc, max_it)) = cmp_info else {
                        chain_ok = false;
                        break;
                    };
                    inner_latch_info = Some((cur_b, back_args, nat_out_val, max_it, sc));
                    break;
                }
                _ => {
                    chain_ok = false;
                    break;
                }
            }
        }
        let (
            true,
            Some((it_next, step_it)),
            Some((inner_latch, inner_back_args, nat_out, max_it, inner_stay_cop)),
        ) = (chain_ok, it_next_opt, inner_latch_info)
        else {
            continue;
        };
        if checks.is_empty()
            || !dom.preds(inner_hdr).contains(&inner_latch)
            || inner_back_args.len as usize != inner_params.len()
        {
            continue;
        }
        let inner_back_sl = ir.pool_slice(inner_back_args);
        if resolve_copy(inner_back_sl[it_pos], def_op) != it_next {
            continue;
        }

        // Compute exact inner trip count & verify `base_it` + `delta_after` matches every break + natural exit.
        let iu = c_init_it as u32;
        let mu = max_it as u32;
        let su = step_it as u32;
        let trips_opt: Option<u32> = match inner_stay_cop {
            CmpOp::Ne if iu < mu && (mu - iu).is_multiple_of(su) => Some((mu - iu) / su),
            CmpOp::LtU if iu < mu => {
                let t = (mu - iu - 1) / su + 1;
                (u64::from(iu) + u64::from(t) * u64::from(su) <= u64::from(u32::MAX)).then_some(t)
            }
            CmpOp::LtS if c_init_it < max_it => {
                let diff = (i64::from(max_it) - i64::from(c_init_it)) as u64;
                let t = (diff - 1) / u64::from(su) + 1;
                (i64::from(c_init_it) + (t as i64) * i64::from(step_it) <= i64::from(i32::MAX))
                    .then_some(t as u32)
            }
            _ => None,
        };
        let Some(inner_trips) = trips_opt else {
            continue;
        };
        if inner_trips == 0 || inner_trips > 1_000_000 {
            continue;
        }
        let base_it = c_init_it.wrapping_add(checks[0].off);
        let mut deltas: Vec<i32> = Vec::with_capacity(checks.len());
        for j in 0..checks.len() - 1 {
            deltas.push(checks[j + 1].off.wrapping_sub(checks[j].off));
        }
        deltas.push(step_it.wrapping_sub(checks[checks.len() - 1].off.wrapping_sub(checks[0].off)));
        let expected_nat = base_it.wrapping_add((inner_trips as i32).wrapping_mul(step_it));
        let actual_nat_opt = if resolve_copy(nat_out, def_op) == it_next {
            Some(c_init_it.wrapping_add((inner_trips as i32).wrapping_mul(step_it)))
        } else {
            const_i32(nat_out, def_op)
        };
        if actual_nat_opt != Some(expected_nat) {
            continue;
        }

        // 4. Verify closed loop ownership and zero escaping values (other than `total_next`).
        let mut owned_bbs: HashSet<u32> = fx_set();
        owned_bbs.insert(outer_hdr);
        owned_bbs.insert(outer_latch);
        for &b in &chain {
            owned_bbs.insert(b);
        }
        for &b in &break_tramps {
            owned_bbs.insert(b);
        }
        if owned_bbs.contains(&outer_exit.0) || owned_bbs.contains(&outer_pre) {
            continue;
        }
        let all_internal_preds_ok = owned_bbs
            .iter()
            .all(|&b| b == outer_hdr || dom.preds(b).iter().all(|p| owned_bbs.contains(p)));
        if !all_internal_preds_ok {
            continue;
        }
        let outer_exit_args_vec: Vec<Val> = ir.pool_slice(outer_exit_args).to_vec();
        let mut outside_uses_total_next = false;
        let mut bad_escape = false;
        // Check raw `v` (not copy-resolved) so an escaping `Op::Copy` defined inside `owned_bbs`
        // is properly rejected instead of leaving a dangling/non-dominating SSA use after rewrite.
        for &v in &outer_exit_args_vec {
            if v == total_next {
                continue;
            }
            let db = def_block[v.0 as usize];
            if db == u32::MAX || owned_bbs.contains(&db) {
                bad_escape = true;
                break;
            }
        }
        if !bad_escape {
            for (bi, bb) in ir.blocks.iter().enumerate() {
                if owned_bbs.contains(&(bi as u32)) {
                    continue;
                }
                for inst in &bb.insts {
                    inst.op.for_each_use(&ir.val_pool, |v| {
                        if v == total_next {
                            outside_uses_total_next = true;
                        } else if (v.0 as usize) < def_block.len()
                            && owned_bbs.contains(&def_block[v.0 as usize])
                        {
                            bad_escape = true;
                        }
                    });
                }
                bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                    if v == total_next {
                        outside_uses_total_next = true;
                    } else if (v.0 as usize) < def_block.len()
                        && owned_bbs.contains(&def_block[v.0 as usize])
                    {
                        bad_escape = true;
                    }
                });
                if bad_escape {
                    break;
                }
            }
        }
        if bad_escape {
            continue;
        }

        let lowered = try_lower_pure_outer_loop(
            PureOuterMatch {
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
            },
            PureOuterLowerCtx {
                ir,
                dom,
                def_block,
                def_op,
                touched: &mut touched,
            },
        )?;
        if !lowered {
            continue;
        }
        changed = true;
    }

    Ok(changed)
}
