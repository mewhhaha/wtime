//! Branch edge facts, pure-op non-wrap bound propagation, and join block-param bound refinement.

use super::super::CfgDom;
use super::state::GvnState;
use crate::x64::ir::{
    BlockId, CmpBranchKind, CmpOp, IntBinOp, IrFunc, Op, Term, Ty, Val, ValRange,
};

#[derive(Clone, Copy)]
pub(super) enum EdgeFact {
    None,
    Bound(Val, u64),
    LtU(Val, Val),
    LeU(Val, Val),
    NonZero(Val),
    MinU(Val, u32),
    RefTest(Val, bool, crate::x64::ir::GcHeapTarget, bool),
}

pub(super) fn apply_edge_fact(edge_fact: EdgeFact, val_tys: &[Ty], st: &mut GvnState<'_>) {
    // Apply branch-refined range & non-zero facts when this block is uniquely dominated by one branch edge.
    match edge_fact {
        EdgeFact::None => {}
        EdgeFact::Bound(v, b) => st.tighten_bound(v, b),
        EdgeFact::LtU(x, y) => {
            st.mark_non_zero(y);
            st.push_rel_fact(x, y, true);
            if val_tys[x.0 as usize] == Ty::I32 {
                if let Some(by) = st.non_wrap_bound[y.0 as usize]
                    && by > 0
                {
                    st.tighten_bound(x, by - 1);
                }
                if let Some(cy) = st.checked_max[y.0 as usize] {
                    st.record_checked(x, cy.saturating_add(1));
                }
            }
        }
        EdgeFact::LeU(x, y) => {
            st.push_rel_fact(x, y, false);
            if val_tys[x.0 as usize] == Ty::I32 {
                if let Some(by) = st.non_wrap_bound[y.0 as usize] {
                    st.tighten_bound(x, by);
                }
                if let Some(cy) = st.checked_max[y.0 as usize] {
                    st.record_checked(x, cy);
                }
            }
        }
        EdgeFact::NonZero(v) => st.mark_non_zero(v),
        EdgeFact::MinU(v, lb) => {
            if lb >= 1 {
                st.mark_non_zero(v);
            }
            st.raise_min_u(v, lb);
        }
        EdgeFact::RefTest(v, nullable, heap, is_true) => {
            if is_true && !nullable {
                st.mark_non_zero(v);
            }
            st.push_gc_type_fact(v, nullable, heap, is_true);
        }
    }
}

pub(super) fn record_pure_op_bounds(op: Op, res: Val, st: &mut GvnState<'_>) {
    let bit_mask_u64 = |v: u64| -> u64 {
        if v == 0 {
            0
        } else {
            u64::MAX >> v.leading_zeros()
        }
    };
    match op {
        Op::ConstI32(c) => {
            st.insert_const32(res, c);
            st.tighten_bound(res, u64::from(c as u32));
            if c != 0 {
                st.mark_non_zero(res);
            }
        }
        Op::ConstI64(c) => {
            st.insert_const64(res, c);
            st.tighten_bound(res, c as u64);
            if c != 0 {
                st.mark_non_zero(res);
            }
        }
        Op::I32BinImm(IntBinOp::Or, base, m) => {
            if m != 0 {
                st.mark_non_zero(res);
            }
            if let Some(b) = st.non_wrap_bound[base.0 as usize] {
                let mu = u64::from(m as u32);
                let hi = b.saturating_add(mu).min(bit_mask_u64(b | mu));
                if hi <= u64::from(u32::MAX) {
                    st.tighten_bound(res, hi);
                }
            }
        }
        Op::I64BinImm(IntBinOp::Or, base, m) => {
            if m != 0 {
                st.mark_non_zero(res);
            }
            if let Some(b) = st.non_wrap_bound[base.0 as usize] {
                let mu = m as i64 as u64;
                let hi = b.saturating_add(mu).min(bit_mask_u64(b | mu));
                st.tighten_bound(res, hi);
            }
        }
        Op::I32BinImm(IntBinOp::Xor, base, m) => {
            if let Some(b) = st.non_wrap_bound[base.0 as usize] {
                let mu = u64::from(m as u32);
                let hi = b.saturating_add(mu).min(bit_mask_u64(b | mu));
                if hi <= u64::from(u32::MAX) {
                    st.tighten_bound(res, hi);
                }
            }
        }
        Op::I32BinImm(IntBinOp::Add, base, k) if k > 0 => {
            st.insert_add_const(res, base, k as u32);
            if let Some(b) = st.non_wrap_bound[base.0 as usize]
                && b.saturating_add(u64::from(k as u32)) <= u32::MAX as u64
            {
                st.tighten_bound(res, b + u64::from(k as u32));
                st.mark_non_zero(res);
            }
        }
        Op::I64BinImm(IntBinOp::Add, base, k) if k > 0 => {
            if let Some(b) = st.non_wrap_bound[base.0 as usize]
                && let Some(hi) = b.checked_add(k as u64)
            {
                st.tighten_bound(res, hi);
                st.mark_non_zero(res);
            }
        }
        Op::I32BinImm(IntBinOp::Mul, base, k) => {
            let ku = u64::from(k as u32);
            if ku == 0 {
                st.tighten_bound(res, 0);
            } else if let Some(b) = st.non_wrap_bound[base.0 as usize]
                && let Some(hi) = b.checked_mul(ku)
                && hi <= u64::from(u32::MAX)
            {
                st.tighten_bound(res, hi);
            }
        }
        Op::I64BinImm(IntBinOp::Mul, base, k) if k >= 0 => {
            let ku = k as u64;
            if ku == 0 {
                st.tighten_bound(res, 0);
            } else if let Some(b) = st.non_wrap_bound[base.0 as usize]
                && let Some(hi) = b.checked_mul(ku)
            {
                st.tighten_bound(res, hi);
            }
        }
        Op::I32BinImm(IntBinOp::And, base, m) => {
            let mu = u64::from(m as u32);
            let b = st.non_wrap_bound[base.0 as usize].map_or(mu, |x| x.min(mu));
            st.tighten_bound(res, b);
        }
        Op::I64BinImm(IntBinOp::And, base, m) => {
            let mu = m as i64 as u64;
            let b = st.non_wrap_bound[base.0 as usize].map_or(mu, |x| x.min(mu));
            st.tighten_bound(res, b);
        }
        Op::I32BinImm(IntBinOp::ShrU, base, sh) if (1..32).contains(&sh) => {
            let sh_u = sh as u32;
            let hi = st.non_wrap_bound[base.0 as usize]
                .map_or(u64::from(u32::MAX >> sh_u), |b| b >> sh_u);
            st.tighten_bound(res, hi);
        }
        Op::I64BinImm(IntBinOp::ShrU, base, sh) if (1..64).contains(&sh) => {
            let sh_u = sh as u32;
            let hi = st.non_wrap_bound[base.0 as usize].map_or(u64::MAX >> sh_u, |b| b >> sh_u);
            st.tighten_bound(res, hi);
        }
        Op::I32BinImm(IntBinOp::Shl, base, sh) if (1..32).contains(&sh) => {
            if let Some(b) = st.non_wrap_bound[base.0 as usize]
                && b <= u64::from(u32::MAX >> (sh as u32))
            {
                st.tighten_bound(res, b << (sh as u32));
            }
        }
        Op::I64BinImm(IntBinOp::Shl, base, sh) if (1..64).contains(&sh) => {
            if let Some(b) = st.non_wrap_bound[base.0 as usize]
                && b <= (u64::MAX >> (sh as u32))
            {
                st.tighten_bound(res, b << (sh as u32));
            }
        }
        Op::I32BinImm(IntBinOp::RemU, _, d) if d != 0 => {
            st.tighten_bound(res, u64::from((d as u32) - 1));
        }
        Op::I64BinImm(IntBinOp::RemU, _, d) if d != 0 => {
            st.tighten_bound(res, (d as i64 as u64) - 1);
        }
        Op::I32Bin(IntBinOp::And, a, b) => {
            let hi = match (
                st.non_wrap_bound[a.0 as usize],
                st.non_wrap_bound[b.0 as usize],
            ) {
                (Some(ba), Some(bb)) => Some(ba.min(bb)),
                (Some(ba), None) => Some(ba),
                (None, Some(bb)) => Some(bb),
                (None, None) => None,
            };
            if let Some(h) = hi {
                st.tighten_bound(res, h);
            }
        }
        Op::I64Bin(IntBinOp::And, a, b) => {
            let hi = match (
                st.non_wrap_bound[a.0 as usize],
                st.non_wrap_bound[b.0 as usize],
            ) {
                (Some(ba), Some(bb)) => Some(ba.min(bb)),
                (Some(ba), None) => Some(ba),
                (None, Some(bb)) => Some(bb),
                (None, None) => None,
            };
            if let Some(h) = hi {
                st.tighten_bound(res, h);
            }
        }
        Op::I32Bin(IntBinOp::Add, a, b) => {
            if let (Some(ba), Some(bb)) = (
                st.non_wrap_bound[a.0 as usize],
                st.non_wrap_bound[b.0 as usize],
            ) && let Some(hi) = ba.checked_add(bb)
                && hi <= u64::from(u32::MAX)
            {
                st.tighten_bound(res, hi);
            }
        }
        Op::I64Bin(IntBinOp::Add, a, b) => {
            if let (Some(ba), Some(bb)) = (
                st.non_wrap_bound[a.0 as usize],
                st.non_wrap_bound[b.0 as usize],
            ) && let Some(hi) = ba.checked_add(bb)
            {
                st.tighten_bound(res, hi);
            }
        }
        Op::I32Bin(IntBinOp::Mul, a, b) => {
            if let (Some(ba), Some(bb)) = (
                st.non_wrap_bound[a.0 as usize],
                st.non_wrap_bound[b.0 as usize],
            ) && let Some(hi) = ba.checked_mul(bb)
                && hi <= u64::from(u32::MAX)
            {
                st.tighten_bound(res, hi);
            }
        }
        Op::I64Bin(IntBinOp::Mul, a, b) => {
            if let (Some(ba), Some(bb)) = (
                st.non_wrap_bound[a.0 as usize],
                st.non_wrap_bound[b.0 as usize],
            ) && let Some(hi) = ba.checked_mul(bb)
            {
                st.tighten_bound(res, hi);
            }
        }
        Op::I32Bin(IntBinOp::Or | IntBinOp::Xor, a, b) => {
            if let (Some(ba), Some(bb)) = (
                st.non_wrap_bound[a.0 as usize],
                st.non_wrap_bound[b.0 as usize],
            ) {
                let hi = ba.saturating_add(bb).min(bit_mask_u64(ba | bb));
                if hi <= u64::from(u32::MAX) {
                    st.tighten_bound(res, hi);
                }
            }
        }
        Op::I32Bin(IntBinOp::ShrU, a, _) | Op::I64Bin(IntBinOp::ShrU, a, _) => {
            if let Some(ba) = st.non_wrap_bound[a.0 as usize] {
                st.tighten_bound(res, ba);
            }
        }
        Op::I32Bin(IntBinOp::RemU | IntBinOp::RemUNz, _, d)
        | Op::I64Bin(IntBinOp::RemU | IntBinOp::RemUNz, _, d) => {
            if let Some(bd) = st.non_wrap_bound[d.0 as usize]
                && bd > 0
            {
                st.tighten_bound(res, bd - 1);
            }
        }
        Op::I32Bin(IntBinOp::DivU | IntBinOp::DivUNz, a, _)
        | Op::I64Bin(IntBinOp::DivU | IntBinOp::DivUNz, a, _) => {
            if let Some(ba) = st.non_wrap_bound[a.0 as usize] {
                st.tighten_bound(res, ba);
            }
        }
        Op::I32Cmp(..)
        | Op::I64Cmp(..)
        | Op::F32Cmp(..)
        | Op::F64Cmp(..)
        | Op::I32Eqz(_)
        | Op::I64Eqz(_) => {
            st.tighten_bound(res, 1);
        }
        Op::I32Clz(_) | Op::I32Ctz(_) | Op::I32Popcnt(_) => {
            st.tighten_bound(res, 32);
        }
        Op::I64Clz(_) | Op::I64Ctz(_) | Op::I64Popcnt(_) => {
            st.tighten_bound(res, 64);
        }
        Op::I64ExtendI32U(a) => {
            st.tighten_bound(
                res,
                st.non_wrap_bound[a.0 as usize].unwrap_or(u64::from(u32::MAX)),
            );
        }
        Op::AddScaled {
            base,
            idx,
            shift,
            disp,
            is64,
        } if disp >= 0 && shift < 64 => {
            if let (Some(bb), Some(bi)) = (
                st.non_wrap_bound[base.0 as usize],
                st.non_wrap_bound[idx.0 as usize],
            ) && let Some(scaled) = bi.checked_mul(1u64 << shift)
                && let Some(s1) = bb.checked_add(scaled)
                && let Some(hi) = s1.checked_add(disp as u64)
                && (is64 || hi <= u64::from(u32::MAX))
            {
                st.tighten_bound(res, hi);
            }
        }
        Op::Select { a, b, .. } => {
            if let (Some(ba), Some(bb)) = (
                st.non_wrap_bound[a.0 as usize],
                st.non_wrap_bound[b.0 as usize],
            ) {
                st.tighten_bound(res, ba.max(bb));
            }
        }
        Op::CmpSelect { kind, a, b, tv, fv } => {
            // Detect unsigned upper-bounded clamps on BOTH register-register
            // (`I32`/`I64`) and register-immediate (`I32Imm`/`I64Imm`) selects:
            // e.g. `x <u k ? x : k`, `x <u k ? x : 0`, `x >=u k ? (k-1) : x`.
            let tv_b = st.non_wrap_bound[tv.0 as usize];
            let fv_b = st.non_wrap_bound[fv.0 as usize];
            let refined_tv = match kind {
                CmpBranchKind::I32Imm(CmpOp::LtU, imm) if tv == a => {
                    let lim = u64::from(imm as u32).saturating_sub(1);
                    Some(tv_b.map_or(lim, |x| x.min(lim)))
                }
                CmpBranchKind::I32Imm(CmpOp::LeU, imm) if tv == a => {
                    let lim = u64::from(imm as u32);
                    Some(tv_b.map_or(lim, |x| x.min(lim)))
                }
                CmpBranchKind::I64Imm(CmpOp::LtU, imm) if tv == a => {
                    let lim = (imm as i64 as u64).saturating_sub(1);
                    Some(tv_b.map_or(lim, |x| x.min(lim)))
                }
                CmpBranchKind::I64Imm(CmpOp::LeU, imm) if tv == a => {
                    let lim = imm as i64 as u64;
                    Some(tv_b.map_or(lim, |x| x.min(lim)))
                }
                CmpBranchKind::I32(CmpOp::LtU) | CmpBranchKind::I64(CmpOp::LtU) if tv == a => {
                    match (tv_b, st.non_wrap_bound[b.0 as usize]) {
                        (Some(x), Some(y)) => Some(x.min(y.saturating_sub(1))),
                        (None, Some(y)) => Some(y.saturating_sub(1)),
                        (Some(x), None) => Some(x),
                        (None, None) => None,
                    }
                }
                CmpBranchKind::I32(CmpOp::LeU) | CmpBranchKind::I64(CmpOp::LeU) if tv == a => {
                    match (tv_b, st.non_wrap_bound[b.0 as usize]) {
                        (Some(x), Some(y)) => Some(x.min(y)),
                        (None, Some(y)) => Some(y),
                        (Some(x), None) => Some(x),
                        (None, None) => None,
                    }
                }
                CmpBranchKind::I32(CmpOp::GtU) | CmpBranchKind::I64(CmpOp::GtU) if tv == b => {
                    match (tv_b, st.non_wrap_bound[a.0 as usize]) {
                        (Some(x), Some(y)) => Some(x.min(y.saturating_sub(1))),
                        (None, Some(y)) => Some(y.saturating_sub(1)),
                        (Some(x), None) => Some(x),
                        (None, None) => None,
                    }
                }
                CmpBranchKind::I32(CmpOp::GeU) | CmpBranchKind::I64(CmpOp::GeU) if tv == b => {
                    match (tv_b, st.non_wrap_bound[a.0 as usize]) {
                        (Some(x), Some(y)) => Some(x.min(y)),
                        (None, Some(y)) => Some(y),
                        (Some(x), None) => Some(x),
                        (None, None) => None,
                    }
                }
                _ => tv_b,
            };
            let refined_fv = match kind {
                CmpBranchKind::I32Imm(CmpOp::GeU, imm) if fv == a => {
                    let lim = u64::from(imm as u32).saturating_sub(1);
                    Some(fv_b.map_or(lim, |x| x.min(lim)))
                }
                CmpBranchKind::I32Imm(CmpOp::GtU, imm) if fv == a => {
                    let lim = u64::from(imm as u32);
                    Some(fv_b.map_or(lim, |x| x.min(lim)))
                }
                CmpBranchKind::I64Imm(CmpOp::GeU, imm) if fv == a => {
                    let lim = (imm as i64 as u64).saturating_sub(1);
                    Some(fv_b.map_or(lim, |x| x.min(lim)))
                }
                CmpBranchKind::I64Imm(CmpOp::GtU, imm) if fv == a => {
                    let lim = imm as i64 as u64;
                    Some(fv_b.map_or(lim, |x| x.min(lim)))
                }
                CmpBranchKind::I32(CmpOp::GeU) | CmpBranchKind::I64(CmpOp::GeU) if fv == a => {
                    match (fv_b, st.non_wrap_bound[b.0 as usize]) {
                        (Some(x), Some(y)) => Some(x.min(y.saturating_sub(1))),
                        (None, Some(y)) => Some(y.saturating_sub(1)),
                        (Some(x), None) => Some(x),
                        (None, None) => None,
                    }
                }
                CmpBranchKind::I32(CmpOp::GtU) | CmpBranchKind::I64(CmpOp::GtU) if fv == a => {
                    match (fv_b, st.non_wrap_bound[b.0 as usize]) {
                        (Some(x), Some(y)) => Some(x.min(y)),
                        (None, Some(y)) => Some(y),
                        (Some(x), None) => Some(x),
                        (None, None) => None,
                    }
                }
                CmpBranchKind::I32(CmpOp::LeU) | CmpBranchKind::I64(CmpOp::LeU) if fv == b => {
                    match (fv_b, st.non_wrap_bound[a.0 as usize]) {
                        (Some(x), Some(y)) => Some(x.min(y.saturating_sub(1))),
                        (None, Some(y)) => Some(y.saturating_sub(1)),
                        (Some(x), None) => Some(x),
                        (None, None) => None,
                    }
                }
                CmpBranchKind::I32(CmpOp::LtU) | CmpBranchKind::I64(CmpOp::LtU) if fv == b => {
                    match (fv_b, st.non_wrap_bound[a.0 as usize]) {
                        (Some(x), Some(y)) => Some(x.min(y)),
                        (None, Some(y)) => Some(y),
                        (Some(x), None) => Some(x),
                        (None, None) => None,
                    }
                }
                _ => fv_b,
            };
            if let (Some(ba), Some(bb)) = (refined_tv, refined_fv) {
                st.tighten_bound(res, ba.max(bb));
            }
        }
        _ => {}
    }
}

pub(super) fn compute_child_edge_fact(
    bid: u32,
    child: u32,
    term_snap: Term,
    uses_gc: bool,
    dom: &CfgDom,
    st: &GvnState<'_>,
) -> EdgeFact {
    let mut ef = EdgeFact::None;
    let cpreds = dom.preds(child);
    if cpreds.len() == 1 && cpreds[0] == bid {
        match term_snap {
            Term::CmpBranch {
                kind,
                a,
                b,
                then_bb,
                else_bb,
                ..
            } if then_bb != else_bb => {
                let on_then = child == then_bb.0;
                let on_else = child == else_bb.0;
                if on_then || on_else {
                    match kind {
                        CmpBranchKind::I32Imm(cop, imm) => {
                            let eff = if on_then { cop } else { cop.invert_int() };
                            let ku = imm as u32;
                            if uses_gc && imm == 0 && matches!(eff, CmpOp::Eq | CmpOp::Ne) {
                                let (eff_cond, inverted) = match st.def_op[a.0 as usize] {
                                    Some(Op::I32Eqz(inner)) => (inner, true),
                                    _ => (a, false),
                                };
                                let truth = matches!(eff, CmpOp::Ne) ^ inverted;
                                match st.def_op[eff_cond.0 as usize] {
                                    Some(Op::RefTest {
                                        val,
                                        nullable,
                                        heap,
                                    }) => {
                                        ef = EdgeFact::RefTest(val, nullable, heap, truth);
                                    }
                                    Some(Op::RefTestDescEq {
                                        val,
                                        nullable,
                                        heap,
                                        ..
                                    }) if truth => {
                                        ef = EdgeFact::RefTest(val, nullable, heap, true);
                                    }
                                    Some(Op::I64Eqz(val)) if !truth => {
                                        ef = EdgeFact::NonZero(val);
                                    }
                                    _ => {}
                                }
                            }
                            if matches!(ef, EdgeFact::None) {
                                match eff {
                                    CmpOp::LtU if ku > 0 => {
                                        ef = EdgeFact::Bound(a, u64::from(ku - 1));
                                    }
                                    CmpOp::LeU => {
                                        ef = EdgeFact::Bound(a, u64::from(ku));
                                    }
                                    CmpOp::Ne if imm == 0 => {
                                        ef = EdgeFact::NonZero(a);
                                    }
                                    CmpOp::GtU => {
                                        if let Some(lb) = ku.checked_add(1) {
                                            ef = EdgeFact::MinU(a, lb);
                                        } else {
                                            ef = EdgeFact::NonZero(a);
                                        }
                                    }
                                    CmpOp::GeU if ku >= 1 => {
                                        ef = EdgeFact::MinU(a, ku);
                                    }
                                    CmpOp::GtS if imm >= 0 => {
                                        if let Some(lb) = ku.checked_add(1) {
                                            ef = EdgeFact::MinU(a, lb);
                                        } else {
                                            ef = EdgeFact::NonZero(a);
                                        }
                                    }
                                    CmpOp::GeS if imm >= 1 => {
                                        ef = EdgeFact::MinU(a, ku);
                                    }
                                    CmpOp::LtS if imm <= 0 => {
                                        ef = EdgeFact::NonZero(a);
                                    }
                                    _ => {}
                                }
                            }
                        }
                        CmpBranchKind::I32(cop) => {
                            let eff = if on_then { cop } else { cop.invert_int() };
                            let non_neg = |v: Val| {
                                st.non_wrap_bound[v.0 as usize]
                                    .is_some_and(|ub| ub <= i32::MAX as u64)
                            };
                            match eff {
                                CmpOp::LtU => ef = EdgeFact::LtU(a, b),
                                CmpOp::GtU => ef = EdgeFact::LtU(b, a),
                                CmpOp::LeU => ef = EdgeFact::LeU(a, b),
                                CmpOp::GeU => ef = EdgeFact::LeU(b, a),
                                CmpOp::LtS if non_neg(a) => {
                                    ef = EdgeFact::LtU(a, b);
                                }
                                CmpOp::GtS if non_neg(b) => {
                                    ef = EdgeFact::LtU(b, a);
                                }
                                CmpOp::LeS if non_neg(a) => {
                                    ef = EdgeFact::LeU(a, b);
                                }
                                CmpOp::GeS if non_neg(b) => {
                                    ef = EdgeFact::LeU(b, a);
                                }
                                _ => {}
                            }
                        }
                        CmpBranchKind::I64Imm(cop, imm) => {
                            let eff = if on_then { cop } else { cop.invert_int() };
                            match eff {
                                CmpOp::Ne if imm == 0 => ef = EdgeFact::NonZero(a),
                                CmpOp::GtU => ef = EdgeFact::NonZero(a),
                                CmpOp::GeU if imm != 0 => ef = EdgeFact::NonZero(a),
                                CmpOp::GtS if imm >= 0 => ef = EdgeFact::NonZero(a),
                                CmpOp::LtS if imm <= 0 => ef = EdgeFact::NonZero(a),
                                _ => {}
                            }
                        }
                        CmpBranchKind::I64(cop) => {
                            let eff = if on_then { cop } else { cop.invert_int() };
                            match eff {
                                CmpOp::LtU => ef = EdgeFact::LtU(a, b),
                                CmpOp::GtU => ef = EdgeFact::LtU(b, a),
                                CmpOp::LeU => ef = EdgeFact::LeU(a, b),
                                CmpOp::GeU => ef = EdgeFact::LeU(b, a),
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                }
            }
            Term::BranchIf {
                cond,
                then_bb,
                else_bb,
                ..
            } if uses_gc && then_bb != else_bb => {
                let on_then = child == then_bb.0;
                let on_else = child == else_bb.0;
                if on_then || on_else {
                    let (eff_cond, inverted) = match st.def_op[cond.0 as usize] {
                        Some(Op::I32Eqz(inner)) => (inner, true),
                        _ => (cond, false),
                    };
                    let truth = on_then ^ inverted;
                    match st.def_op[eff_cond.0 as usize] {
                        Some(Op::RefTest {
                            val,
                            nullable,
                            heap,
                        }) => {
                            ef = EdgeFact::RefTest(val, nullable, heap, truth);
                        }
                        Some(Op::RefTestDescEq {
                            val,
                            nullable,
                            heap,
                            ..
                        }) if truth => {
                            ef = EdgeFact::RefTest(val, nullable, heap, true);
                        }
                        Some(Op::I64Eqz(val)) if !truth => {
                            ef = EdgeFact::NonZero(val);
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    ef
}

/// Returns `x` if `v` is defined by an unsigned minimum `CmpSelect` clamping `x` (`min_u(x, _) <=u x`).
fn unwrap_min_u_src(v: Val, def_op: &[Option<Op>], const32: &[Option<i32>]) -> Option<Val> {
    let op = def_op.get(v.0 as usize).copied().flatten()?;
    let Op::CmpSelect { kind, a, b, tv, fv } = op else {
        return None;
    };
    let const_u32 = |val: Val| -> Option<u32> {
        const32
            .get(val.0 as usize)
            .copied()
            .flatten()
            .or_else(|| match def_op.get(val.0 as usize).copied().flatten() {
                Some(Op::ConstI32(c)) => Some(c),
                _ => None,
            })
            .map(|c| c as u32)
    };
    match kind {
        CmpBranchKind::I32Imm(CmpOp::LtU | CmpOp::LeU, imm)
            if tv == a && const_u32(fv).is_some_and(|c| c <= (imm as u32)) =>
        {
            Some(a)
        }
        CmpBranchKind::I32Imm(CmpOp::GtU | CmpOp::GeU, imm)
            if fv == a && const_u32(tv).is_some_and(|c| c <= (imm as u32)) =>
        {
            Some(a)
        }
        CmpBranchKind::I32(CmpOp::LtU | CmpOp::LeU) if tv == a && fv == b => Some(a),
        CmpBranchKind::I32(CmpOp::GtU | CmpOp::GeU) if tv == b && fv == a => Some(a),
        _ => None,
    }
}

/// Extracts `(CmpBranchKind, a, b)` from a `Term::CmpBranch` or a `Term::BranchIf` fed by an
/// `I32Cmp`/`I32CmpImm` instruction (looking up `def_op` or walking `cur_bb`'s dominator chain).
fn extract_term_i32_cmp(
    cur_bb: u32,
    ir: &IrFunc,
    dom: &CfgDom,
    def_op: &[Option<Op>],
) -> Option<(CmpBranchKind, Val, Val, BlockId, BlockId)> {
    let pred_bb = &ir.blocks[cur_bb as usize];
    match pred_bb.term {
        Term::CmpBranch {
            kind: kind @ (CmpBranchKind::I32(_) | CmpBranchKind::I32Imm(..)),
            a,
            b,
            then_bb,
            else_bb,
            ..
        } if then_bb != else_bb => Some((kind, a, b, then_bb, else_bb)),
        Term::BranchIf {
            cond,
            then_bb,
            else_bb,
            ..
        } if then_bb != else_bb => {
            let op = def_op.get(cond.0 as usize).copied().flatten().or_else(|| {
                let mut b = cur_bb;
                for _ in 0..16 {
                    if let Some(found) = ir.blocks[b as usize]
                        .insts
                        .iter()
                        .rev()
                        .find(|ins| ins.res == Some(cond))
                        .map(|ins| ins.op)
                    {
                        return Some(found);
                    }
                    let parent = dom.idom[b as usize];
                    if parent == b || parent == u32::MAX {
                        break;
                    }
                    b = parent;
                }
                None
            })?;
            match op {
                Op::I32Cmp(cop, a, b) => Some((CmpBranchKind::I32(cop), a, b, then_bb, else_bb)),
                Op::I32CmpImm(cop, a, imm) => {
                    Some((CmpBranchKind::I32Imm(cop, imm), a, a, then_bb, else_bb))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Proves non-circular `u32` upper bounds on `Ty::I32` block parameters of join / loop-header
/// block `bid` by intersecting bounds proven across ALL non-self incoming edges.
///
/// Soundness: during dominator-tree DFS entry into `bid`, `st.non_wrap_bound` and `st.const32`
/// ONLY contain facts for values strictly dominating `bid`. On backedges, bounds are extracted
/// solely from explicit dominating-limit comparisons (`arg <u lim` where `lim` strictly dominates
/// `bid` and has a known upper bound) or immediate bounds (`arg <u C` / `arg <=u C`).
pub(super) fn refine_join_param_bounds(
    bid: u32,
    ir: &IrFunc,
    pool: &[Val],
    dom: &CfgDom,
    st: &mut GvnState<'_>,
) {
    let bb = &ir.blocks[bid as usize];
    if bb.params.is_empty() || bb.params.len() > 16 {
        return;
    }
    let preds = dom.preds(bid);
    if preds.len() < 2 || preds.len() > 8 {
        return;
    }
    // Collect every distinct incoming edge `(pred, args, target_matches_then_opt)`.
    let mut incoming: Vec<(u32, ValRange)> = Vec::with_capacity(preds.len());
    for &p in preds {
        let pb = &ir.blocks[p as usize];
        match pb.term {
            Term::Jump { target, args } if target.0 == bid => {
                incoming.push((p, args));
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
                if then_bb.0 == bid {
                    incoming.push((p, then_args));
                }
                if else_bb.0 == bid {
                    incoming.push((p, else_args));
                }
            }
            _ => return,
        }
    }
    if incoming.is_empty() || incoming.len() > 8 {
        return;
    }

    let edge_bound_for = |pred: u32, arg: Val, st: &GvnState<'_>| -> Option<u64> {
        let mut best: Option<u64> = None;
        let mut tighten = |b: u64| {
            best = Some(best.map_or(b, |old| old.min(b)));
        };
        if let Some(b) = st.non_wrap_bound[arg.0 as usize] {
            tighten(b);
        }
        if let Some(c) = st.const32[arg.0 as usize] {
            tighten(u64::from(c as u32));
        } else {
            // Check if `arg` is defined by `ConstI32` inside `pred` itself.
            for ins in &ir.blocks[pred as usize].insts {
                if ins.res == Some(arg) {
                    if let Op::ConstI32(c) = ins.op {
                        tighten(u64::from(c as u32));
                    }
                    break;
                }
            }
        }
        // `arg <=u min_src` when `arg = min_u(min_src, C)` (always true for unsigned u32).
        let min_src = unwrap_min_u_src(arg, &st.def_op, &st.const32);
        if let Some(ms) = min_src
            && let Some(b) = st.non_wrap_bound[ms.0 as usize]
        {
            tighten(b);
        }
        // Walk up to 4 single-predecessor branch edges ending at `(pred -> bid)`.
        let mut child = bid;
        let mut cur = pred;
        for _hop in 0..4 {
            if let Some((kind, a, b, then_bb, else_bb)) =
                extract_term_i32_cmp(cur, ir, dom, &st.def_op)
            {
                let on_then = then_bb.0 == child;
                let on_else = else_bb.0 == child;
                if on_then ^ on_else {
                    let matches_arg = |v: Val| v == arg || min_src == Some(v);
                    match kind {
                        CmpBranchKind::I32Imm(cop, imm) if matches_arg(a) => {
                            let eff = if on_then { cop } else { cop.invert_int() };
                            let ku = u64::from(imm as u32);
                            match eff {
                                CmpOp::LtU if ku > 0 => tighten(ku - 1),
                                CmpOp::LeU => tighten(ku),
                                _ => {}
                            }
                        }
                        CmpBranchKind::I32(cop) => {
                            let eff = if on_then { cop } else { cop.invert_int() };
                            let check_lim =
                                |lim: Val, strict: bool, tighten: &mut dyn FnMut(u64)| {
                                    if bb.params.contains(&lim) {
                                        return;
                                    }
                                    if let Some(bl) = st.non_wrap_bound[lim.0 as usize] {
                                        if strict {
                                            if bl > 0 {
                                                tighten(bl - 1);
                                            }
                                        } else {
                                            tighten(bl);
                                        }
                                    }
                                };
                            match eff {
                                CmpOp::LtU if matches_arg(a) => check_lim(b, true, &mut tighten),
                                CmpOp::GtU if matches_arg(b) => check_lim(a, true, &mut tighten),
                                CmpOp::LeU if matches_arg(a) => check_lim(b, false, &mut tighten),
                                CmpOp::GeU if matches_arg(b) => check_lim(a, false, &mut tighten),
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                }
            }
            if cur == bid {
                break;
            }
            let cpreds = dom.preds(cur);
            if cpreds.len() != 1 || cpreds[0] == cur {
                break;
            }
            child = cur;
            cur = cpreds[0];
        }
        best
    };

    for (p_idx, &p) in bb.params.iter().enumerate() {
        if ir.val_tys[p.0 as usize] != Ty::I32 {
            continue;
        }
        let mut joined: Option<u64> = None;
        let mut all_bounded = true;
        for &(pred, args) in &incoming {
            let arg = pool[args.start as usize + p_idx];
            if arg == p {
                continue;
            }
            if let Some(eb) = edge_bound_for(pred, arg, st) {
                joined = Some(joined.map_or(eb, |old| old.max(eb)));
                continue;
            }
            // Inductive non-negative signed counter (`p` enters `>= 0` and backedge passes
            // `p + 1` along a path guarded by `p <s _`, so `0 <= p <= i32::MAX - 1` => `p + 1 <= i32::MAX`).
            let is_p_plus_1 = ir.blocks[pred as usize].insts.iter().any(|ins| {
                ins.res == Some(arg)
                    && matches!(ins.op, Op::I32BinImm(IntBinOp::Add, x, 1) if x == p)
            });
            let mut guarded_lt_s = false;
            if is_p_plus_1 {
                let mut child = bid;
                let mut cur = pred;
                for _hop in 0..4 {
                    if let Some((CmpBranchKind::I32(cop), a, b, then_bb, else_bb)) =
                        extract_term_i32_cmp(cur, ir, dom, &st.def_op)
                    {
                        let on_then = then_bb.0 == child;
                        let on_else = else_bb.0 == child;
                        if on_then ^ on_else {
                            let eff = if on_then { cop } else { cop.invert_int() };
                            if matches!(eff, CmpOp::LtS if a == p)
                                || matches!(eff, CmpOp::GtS if b == p)
                            {
                                guarded_lt_s = true;
                                break;
                            }
                        }
                    }
                    if cur == bid {
                        break;
                    }
                    let cpreds = dom.preds(cur);
                    if cpreds.len() != 1 || cpreds[0] == cur {
                        break;
                    }
                    child = cur;
                    cur = cpreds[0];
                }
            }
            if guarded_lt_s {
                joined = Some(joined.map_or(i32::MAX as u64, |old| old.max(i32::MAX as u64)));
                continue;
            }
            all_bounded = false;
            break;
        }
        if all_bounded
            && let Some(bound) = joined
            && bound <= u64::from(u32::MAX)
        {
            st.tighten_bound(p, bound);
        }
    }
}
