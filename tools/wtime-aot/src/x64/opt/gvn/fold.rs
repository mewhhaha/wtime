//! Constant folding, algebraic simplification, schoolbook `mul_hi_u` recognition, and branch folding.

use super::state::{GcExactType, GvnState};
use crate::x64::ir::{
    CmpBranchKind, CmpOp, Inst, IntBinOp, LoadKind, Op, SimdLaneKind, SimdSplatKind, Term, Val,
};

/// Evaluates a pure non-trapping 32-bit binary op on known constants.
fn fold_i32_bin_const(op: IntBinOp, ca: i32, cb: i32) -> Option<i32> {
    match op {
        IntBinOp::Add => Some(ca.wrapping_add(cb)),
        IntBinOp::Sub => Some(ca.wrapping_sub(cb)),
        IntBinOp::Mul => Some(ca.wrapping_mul(cb)),
        IntBinOp::DivS if cb != 0 && !(ca == i32::MIN && cb == -1) => Some(ca.wrapping_div(cb)),
        IntBinOp::DivU | IntBinOp::DivUNz if cb != 0 => Some(((ca as u32) / (cb as u32)) as i32),
        IntBinOp::RemS if cb != 0 => Some(if ca == i32::MIN && cb == -1 {
            0
        } else {
            ca.wrapping_rem(cb)
        }),
        IntBinOp::RemU | IntBinOp::RemUNz if cb != 0 => Some(((ca as u32) % (cb as u32)) as i32),
        IntBinOp::And => Some(ca & cb),
        IntBinOp::Or => Some(ca | cb),
        IntBinOp::Xor => Some(ca ^ cb),
        IntBinOp::Shl => Some(ca.wrapping_shl(cb as u32)),
        IntBinOp::ShrS => Some(ca.wrapping_shr(cb as u32)),
        IntBinOp::ShrU => Some(((ca as u32).wrapping_shr(cb as u32)) as i32),
        IntBinOp::Rotl => Some((ca as u32).rotate_left((cb as u32) & 31) as i32),
        IntBinOp::Rotr => Some((ca as u32).rotate_right((cb as u32) & 31) as i32),
        _ => None,
    }
}

fn fold_i32_cmp_const(op: CmpOp, ca: i32, cb: i32) -> bool {
    match op {
        CmpOp::Eq => ca == cb,
        CmpOp::Ne => ca != cb,
        CmpOp::LtS => ca < cb,
        CmpOp::LtU => (ca as u32) < (cb as u32),
        CmpOp::GtS => ca > cb,
        CmpOp::GtU => (ca as u32) > (cb as u32),
        CmpOp::LeS => ca <= cb,
        CmpOp::LeU => (ca as u32) <= (cb as u32),
        CmpOp::GeS => ca >= cb,
        CmpOp::GeU => (ca as u32) >= (cb as u32),
    }
}

/// Evaluates a pure non-trapping 64-bit binary op on known constants.
fn fold_i64_bin_const(op: IntBinOp, ca: i64, cb: i64) -> Option<i64> {
    match op {
        IntBinOp::Add => Some(ca.wrapping_add(cb)),
        IntBinOp::Sub => Some(ca.wrapping_sub(cb)),
        IntBinOp::Mul => Some(ca.wrapping_mul(cb)),
        IntBinOp::DivS if cb != 0 && !(ca == i64::MIN && cb == -1) => Some(ca.wrapping_div(cb)),
        IntBinOp::DivU | IntBinOp::DivUNz if cb != 0 => Some(((ca as u64) / (cb as u64)) as i64),
        IntBinOp::RemS if cb != 0 => Some(if ca == i64::MIN && cb == -1 {
            0
        } else {
            ca.wrapping_rem(cb)
        }),
        IntBinOp::RemU | IntBinOp::RemUNz if cb != 0 => Some(((ca as u64) % (cb as u64)) as i64),
        IntBinOp::And => Some(ca & cb),
        IntBinOp::Or => Some(ca | cb),
        IntBinOp::Xor => Some(ca ^ cb),
        IntBinOp::Shl => Some(ca.wrapping_shl(cb as u32)),
        IntBinOp::ShrS => Some(ca.wrapping_shr(cb as u32)),
        IntBinOp::ShrU => Some(((ca as u64).wrapping_shr(cb as u32)) as i64),
        IntBinOp::Rotl => Some((ca as u64).rotate_left((cb as u32) & 63) as i64),
        IntBinOp::Rotr => Some((ca as u64).rotate_right((cb as u32) & 63) as i64),
        _ => None,
    }
}

fn fold_i64_cmp_const(op: CmpOp, ca: i64, cb: i64) -> bool {
    match op {
        CmpOp::Eq => ca == cb,
        CmpOp::Ne => ca != cb,
        CmpOp::LtS => ca < cb,
        CmpOp::LtU => (ca as u64) < (cb as u64),
        CmpOp::GtS => ca > cb,
        CmpOp::GtU => (ca as u64) > (cb as u64),
        CmpOp::LeS => ca <= cb,
        CmpOp::LeU => (ca as u64) <= (cb as u64),
        CmpOp::GeS => ca >= cb,
        CmpOp::GeU => (ca as u64) >= (cb as u64),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SchoolbookMulHi {
    Vals(Val, Val),
    ValConst(Val, u64),
}

/// Recognizes schoolbook 64x64->128 unsigned high-word multiplication (`mul_hi_u(a, b)`)
/// split into 32-bit halves (`a_lo = a & 0xffffffff`, `a_hi = a >>u 32`, `b_lo`, `b_hi`):
///
/// 1. Full 4-term form (runtime `(a, b)`, squaring `a == b`, or 64-bit constant `b`):
///    `(((a_lo*b_lo)>>32 + (p1 & mask) + (p2 & mask)) >> 32) + (p1>>32) + (p2>>32) + (a_hi*b_hi)`
///    where `{p1, p2} = {a_lo*b_hi, a_hi*b_lo}`.
/// 2. Collapsed 2-term form (`b_hi == 0`, e.g. small constant `b <= 0xffffffff` or zero-extended `u32`):
///    `(((a_lo*b_lo)>>32 + (p2 & mask)) >> 32) + (p2>>32)` where `p2 = a_hi*b_lo`.
///
/// Exact for all 64-bit unsigned inputs because intermediate sums never overflow `u64`.
fn try_fold_schoolbook_mul_hi_u(st: &GvnState, lhs: Val, rhs: Val) -> Option<SchoolbookMulHi> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Factor {
        Val(Val),
        Const(u64),
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Orig64 {
        Val(Val),
        Const(u64),
    }

    let factor_of = |v: Val| -> Factor {
        match st.get_const64(v) {
            Some(c) => Factor::Const(c as u64),
            None => Factor::Val(v),
        }
    };
    let extract_shr32 = |v: Val| -> Option<Val> {
        match st.def_op[v.0 as usize] {
            Some(Op::I64BinImm(IntBinOp::ShrU, x, 32)) => Some(x),
            Some(Op::I64Bin(IntBinOp::ShrU, x, sh)) if st.get_const64(sh) == Some(32) => Some(x),
            _ => None,
        }
    };
    let extract_low32 = |v: Val| -> Option<Val> {
        match st.def_op[v.0 as usize] {
            Some(Op::I64Bin(IntBinOp::And, x, y)) => {
                if st.get_const64(y) == Some(0xffff_ffff) {
                    Some(x)
                } else if st.get_const64(x) == Some(0xffff_ffff) {
                    Some(y)
                } else {
                    None
                }
            }
            Some(Op::I64ExtendI32U(w)) => match st.def_op[w.0 as usize] {
                Some(Op::I32WrapI64(orig)) => Some(orig),
                _ => None,
            },
            _ => None,
        }
    };
    let extract_mul_pair = |v: Val| -> Option<(Factor, Factor)> {
        match st.def_op[v.0 as usize] {
            Some(Op::I64Bin(IntBinOp::Mul, x, y)) => Some((factor_of(x), factor_of(y))),
            Some(Op::I64BinImm(IntBinOp::Mul, x, imm)) if imm >= 0 => {
                Some((factor_of(x), Factor::Const(imm as u64)))
            }
            Some(Op::I64BinImm(IntBinOp::Shl, x, sh)) if (1..=31).contains(&sh) => {
                Some((factor_of(x), Factor::Const(1u64 << (sh as u32))))
            }
            _ => None,
        }
    };
    let pair_matches = |p: (Factor, Factor), f1: Factor, f2: Factor| -> bool {
        (p.0 == f1 && p.1 == f2) || (p.0 == f2 && p.1 == f1)
    };
    let match_lo_hi_origin = |lo_f: Factor, hi_f: Factor| -> Option<Orig64> {
        match (lo_f, hi_f) {
            (Factor::Val(lo_v), Factor::Val(hi_v)) => {
                let o1 = extract_low32(lo_v)?;
                let o2 = extract_shr32(hi_v)?;
                (o1 == o2).then_some(Orig64::Val(o1))
            }
            (Factor::Const(lo_c), Factor::Const(hi_c))
                if lo_c <= 0xffff_ffff && hi_c <= 0xffff_ffff =>
            {
                Some(Orig64::Const((hi_c << 32) | lo_c))
            }
            _ => None,
        }
    };
    let flatten_add = |a: Val, b: Val, max_leaves: usize| -> Option<([Val; 4], usize)> {
        let mut leaves = [Val(0); 4];
        let mut len = 0usize;
        let mut stack = [Val(0); 8];
        let mut sp = 0usize;
        stack[sp] = b;
        sp += 1;
        stack[sp] = a;
        sp += 1;
        while sp > 0 {
            sp -= 1;
            let cur = stack[sp];
            match st.def_op[cur.0 as usize] {
                Some(Op::I64Bin(IntBinOp::Add, x, y)) => {
                    if len + sp + 2 > max_leaves || sp + 2 > stack.len() {
                        return None;
                    }
                    stack[sp] = y;
                    sp += 1;
                    stack[sp] = x;
                    sp += 1;
                }
                Some(Op::I64BinImm(IntBinOp::Shl, x, 1)) => {
                    if len + sp + 2 > max_leaves || sp + 2 > stack.len() {
                        return None;
                    }
                    stack[sp] = x;
                    sp += 1;
                    stack[sp] = x;
                    sp += 1;
                }
                _ => {
                    if len >= max_leaves {
                        return None;
                    }
                    leaves[len] = cur;
                    len += 1;
                }
            }
        }
        Some((leaves, len))
    };

    let (top, top_len) = flatten_add(lhs, rhs, 4)?;
    if top_len == 4 {
        // Form 1: 1 high-high product (`p3 = a_hi * b_hi`) + 3 `>>u 32` terms (`mid`, `p1`, `p2`).
        let mut p3_idx = None;
        let mut shr_vals = [Val(0); 3];
        let mut shr_len = 0usize;
        for (i, &lv) in top.iter().enumerate() {
            if let Some(u) = extract_shr32(lv) {
                if shr_len >= 3 {
                    return None;
                }
                shr_vals[shr_len] = u;
                shr_len += 1;
            } else if p3_idx.is_none() {
                p3_idx = Some(i);
            } else {
                return None;
            }
        }
        if shr_len != 3 {
            return None;
        }
        let p3_pair = extract_mul_pair(top[p3_idx?])?;
        // Among `shr_vals[0..3]`, identify `mid` (`Add` of 3 leaves) and `{p1, p2}` (two `Mul`s).
        for mi in 0..3 {
            let mid_v = shr_vals[mi];
            let Some(Op::I64Bin(IntBinOp::Add, ma, mb)) = st.def_op[mid_v.0 as usize] else {
                continue;
            };
            let p1 = shr_vals[(mi + 1) % 3];
            let p2 = shr_vals[(mi + 2) % 3];
            let (Some(p1_pair), Some(p2_pair)) = (extract_mul_pair(p1), extract_mul_pair(p2))
            else {
                continue;
            };
            let Some((ml, 3)) = flatten_add(ma, mb, 3) else {
                continue;
            };
            // `mid` leaves must be `{p0 >> 32, p1 & mask, p2 & mask}`.
            let mut p0_opt = None;
            let mut m_lows = [Val(0); 2];
            let mut m_low_len = 0usize;
            for &mv in &ml[..3] {
                if let Some(u) = extract_shr32(mv) {
                    if p0_opt.is_some() {
                        p0_opt = None;
                        break;
                    }
                    p0_opt = Some(u);
                } else if let Some(u) = extract_low32(mv) {
                    if m_low_len >= 2 {
                        m_low_len = 3;
                        break;
                    }
                    m_lows[m_low_len] = u;
                    m_low_len += 1;
                } else {
                    m_low_len = 3;
                    break;
                }
            }
            if m_low_len != 2 {
                continue;
            }
            let Some(p0) = p0_opt else {
                continue;
            };
            if !((m_lows[0] == p1 && m_lows[1] == p2) || (m_lows[0] == p2 && m_lows[1] == p1)) {
                continue;
            }
            let Some(p0_pair) = extract_mul_pair(p0) else {
                continue;
            };
            let (ah, bh) = p3_pair;
            for (a_lo, b_lo) in [(p0_pair.0, p0_pair.1), (p0_pair.1, p0_pair.0)] {
                let (Some(a_orig), Some(b_orig)) =
                    (match_lo_hi_origin(a_lo, ah), match_lo_hi_origin(b_lo, bh))
                else {
                    continue;
                };
                let cross_ok = (pair_matches(p1_pair, a_lo, bh) && pair_matches(p2_pair, ah, b_lo))
                    || (pair_matches(p1_pair, ah, b_lo) && pair_matches(p2_pair, a_lo, bh));
                if !cross_ok {
                    continue;
                }
                return match (a_orig, b_orig) {
                    (Orig64::Val(av), Orig64::Val(bv)) => Some(SchoolbookMulHi::Vals(av, bv)),
                    (Orig64::Val(av), Orig64::Const(bc)) => Some(SchoolbookMulHi::ValConst(av, bc)),
                    (Orig64::Const(ac), Orig64::Val(bv)) => Some(SchoolbookMulHi::ValConst(bv, ac)),
                    (Orig64::Const(_), Orig64::Const(_)) => None,
                };
            }
        }
        None
    } else if top_len == 2 {
        // Form 2 (`b_hi == 0`): `(mid >>u 32) + (p2 >>u 32)` where `mid = (p0 >>u 32) + (p2 & mask)`.
        let u0 = extract_shr32(top[0])?;
        let u1 = extract_shr32(top[1])?;
        for (mid_v, p2) in [(u0, u1), (u1, u0)] {
            let Some(Op::I64Bin(IntBinOp::Add, ma, mb)) = st.def_op[mid_v.0 as usize] else {
                continue;
            };
            let Some(p2_pair) = extract_mul_pair(p2) else {
                continue;
            };
            let Some((ml, 2)) = flatten_add(ma, mb, 2) else {
                continue;
            };
            let p0 = if let (Some(u), Some(lo)) = (extract_shr32(ml[0]), extract_low32(ml[1]))
                && lo == p2
            {
                u
            } else if let (Some(u), Some(lo)) = (extract_shr32(ml[1]), extract_low32(ml[0]))
                && lo == p2
            {
                u
            } else {
                continue;
            };
            let Some(p0_pair) = extract_mul_pair(p0) else {
                continue;
            };
            for (a_lo, b_lo) in [(p0_pair.0, p0_pair.1), (p0_pair.1, p0_pair.0)] {
                for (a_hi, b_lo2) in [(p2_pair.0, p2_pair.1), (p2_pair.1, p2_pair.0)] {
                    if b_lo != b_lo2 {
                        continue;
                    }
                    let Some(Orig64::Val(av)) = match_lo_hi_origin(a_lo, a_hi) else {
                        continue;
                    };
                    match b_lo {
                        Factor::Const(bc) if bc <= 0xffff_ffff => {
                            return Some(SchoolbookMulHi::ValConst(av, bc));
                        }
                        Factor::Val(bv)
                            if extract_low32(bv).is_some()
                                || st.non_wrap_bound[bv.0 as usize]
                                    .is_some_and(|hi| hi <= u64::from(u32::MAX)) =>
                        {
                            return Some(SchoolbookMulHi::Vals(av, bv));
                        }
                        _ => {}
                    }
                }
            }
        }
        None
    } else {
        None
    }
}

/// Post-inlining `const32`/`const64` constant folding, single-const strength reduction
/// (`I32Bin`/`I64Bin` -> `*BinImm`), select folding, and SIMD extend/lane fusion.
/// Returns `true` when the instruction was eliminated via `st.set_subst` and should be skipped.
pub(super) fn fold_pure_inst(
    inst: &mut Inst,
    res: Val,
    bid: u32,
    st: &mut GvnState<'_>,
    ir_mutated: &mut bool,
    reduced_div_rem: &mut bool,
    deferred_const_mul_hi: &mut Vec<(u32, Val, Val, i64)>,
) -> bool {
    match inst.op {
        Op::I32Eqz(a) => {
            if let Some(ca) = st.const32[a.0 as usize] {
                inst.op = Op::ConstI32(i32::from(ca == 0));
                *ir_mutated = true;
            }
        }
        Op::I64Eqz(a) => {
            if let Some(ca) = st.get_const64(a) {
                inst.op = Op::ConstI32(i32::from(ca == 0));
                *ir_mutated = true;
            }
        }
        Op::I32WrapI64(a) => {
            if let Some(ca) = st.get_const64(a) {
                inst.op = Op::ConstI32(ca as i32);
                *ir_mutated = true;
            } else {
                // Unwrap `(zext32(x) | (hi << 32))` and `wrap(ext32(x))` -> `x`.
                let mut cur = a;
                if let Some(Op::I64Bin(IntBinOp::Or | IntBinOp::Xor | IntBinOp::Add, x, y)) =
                    st.def_op[cur.0 as usize]
                {
                    if st.get_const64(y).is_some_and(|c| (c as u32) == 0) {
                        cur = x;
                        inst.op = Op::I32WrapI64(cur);
                        *ir_mutated = true;
                    } else if st.get_const64(x).is_some_and(|c| (c as u32) == 0) {
                        cur = y;
                        inst.op = Op::I32WrapI64(cur);
                        *ir_mutated = true;
                    }
                }
                if let Some(Op::I64ExtendI32U(x) | Op::I64ExtendI32S(x)) = st.def_op[cur.0 as usize]
                {
                    st.set_subst(res, x);
                    *ir_mutated = true;
                    return true;
                }
            }
        }
        Op::I64ExtendI32S(a) => {
            if let Some(ca) = st.const32[a.0 as usize] {
                inst.op = Op::ConstI64(i64::from(ca));
                *ir_mutated = true;
            }
        }
        Op::I64ExtendI32U(a) => {
            if let Some(ca) = st.const32[a.0 as usize] {
                inst.op = Op::ConstI64(i64::from(ca as u32));
                *ir_mutated = true;
            }
        }
        Op::I32BinImm(bop, a, imm) => {
            if let Some(ca) = st.const32[a.0 as usize]
                && let Some(v) = fold_i32_bin_const(bop, ca, imm)
            {
                inst.op = Op::ConstI32(v);
                *ir_mutated = true;
            } else if bop == IntBinOp::And {
                match st.def_op[a.0 as usize] {
                    Some(Op::I32BinImm(IntBinOp::And, x, m1)) => {
                        let m = m1 & imm;
                        if m == m1 {
                            st.set_subst(res, a);
                            *ir_mutated = true;
                            return true;
                        }
                        inst.op = Op::I32BinImm(IntBinOp::And, x, m);
                        *ir_mutated = true;
                    }
                    Some(Op::Load {
                        kind: LoadKind::I32Load8U,
                        ..
                    }) if (imm & 0xff) == 0xff => {
                        st.set_subst(res, a);
                        *ir_mutated = true;
                        return true;
                    }
                    Some(Op::Load {
                        kind: LoadKind::I32Load16U,
                        ..
                    }) if (imm & 0xffff) == 0xffff => {
                        st.set_subst(res, a);
                        *ir_mutated = true;
                        return true;
                    }
                    _ => {}
                }
            }
        }
        Op::I64BinImm(bop, a, imm) => {
            if let Some(ca) = st.get_const64(a) {
                let cb = if matches!(bop, IntBinOp::DivU | IntBinOp::RemU) {
                    u64::from(imm as u32) as i64
                } else {
                    i64::from(imm)
                };
                if let Some(v) = fold_i64_bin_const(bop, ca, cb) {
                    inst.op = Op::ConstI64(v);
                    *ir_mutated = true;
                }
            } else if bop == IntBinOp::And {
                if let Some(Op::I64BinImm(IntBinOp::And, x, m1)) = st.def_op[a.0 as usize] {
                    let m = m1 & imm;
                    if m == m1 {
                        st.set_subst(res, a);
                        *ir_mutated = true;
                        return true;
                    }
                    inst.op = Op::I64BinImm(IntBinOp::And, x, m);
                    *ir_mutated = true;
                }
            } else if bop == IntBinOp::ShrU
                && ((imm as u32) & 63) >= 32
                && let Some(Op::I64Bin(IntBinOp::Or | IntBinOp::Xor, x, y)) =
                    st.def_op[a.0 as usize]
            {
                let sh = (imm as u32) & 63;
                if matches!(st.def_op[x.0 as usize], Some(Op::I64ExtendI32U(_)))
                    && let Some(c) = st.get_const64(y)
                {
                    inst.op = Op::ConstI64(((c as u64) >> sh) as i64);
                    *ir_mutated = true;
                } else if matches!(st.def_op[y.0 as usize], Some(Op::I64ExtendI32U(_)))
                    && let Some(c) = st.get_const64(x)
                {
                    inst.op = Op::ConstI64(((c as u64) >> sh) as i64);
                    *ir_mutated = true;
                }
            }
        }
        Op::I32Bin(bop, mut a, mut b) => {
            if let (Some(ca), Some(cb)) = (st.const32[a.0 as usize], st.const32[b.0 as usize])
                && let Some(v) = fold_i32_bin_const(bop, ca, cb)
            {
                inst.op = Op::ConstI32(v);
                *ir_mutated = true;
            } else {
                if matches!(
                    bop,
                    IntBinOp::Add | IntBinOp::Mul | IntBinOp::And | IntBinOp::Or | IntBinOp::Xor
                ) && st.const32[a.0 as usize].is_some()
                    && st.const32[b.0 as usize].is_none()
                {
                    std::mem::swap(&mut a, &mut b);
                }
                if let Some(cb) = st.const32[b.0 as usize] {
                    match bop {
                        IntBinOp::Add | IntBinOp::Sub | IntBinOp::Or | IntBinOp::Xor if cb == 0 => {
                            st.set_subst(res, a);
                            *ir_mutated = true;
                            return true;
                        }
                        IntBinOp::And if cb == -1 => {
                            st.set_subst(res, a);
                            *ir_mutated = true;
                            return true;
                        }
                        IntBinOp::And | IntBinOp::Mul if cb == 0 => {
                            inst.op = Op::ConstI32(0);
                            *ir_mutated = true;
                        }
                        IntBinOp::Mul | IntBinOp::DivS | IntBinOp::DivU | IntBinOp::DivUNz
                            if cb == 1 =>
                        {
                            if matches!(bop, IntBinOp::DivS | IntBinOp::DivU | IntBinOp::DivUNz) {
                                *reduced_div_rem = true;
                            }
                            st.set_subst(res, a);
                            *ir_mutated = true;
                            return true;
                        }
                        IntBinOp::RemS if cb == 1 || cb == -1 => {
                            inst.op = Op::ConstI32(0);
                            *ir_mutated = true;
                            *reduced_div_rem = true;
                        }
                        IntBinOp::RemU | IntBinOp::RemUNz if cb == 1 => {
                            inst.op = Op::ConstI32(0);
                            *ir_mutated = true;
                            *reduced_div_rem = true;
                        }
                        IntBinOp::Mul if (cb as u32).is_power_of_two() => {
                            inst.op = Op::I32BinImm(
                                IntBinOp::Shl,
                                a,
                                (cb as u32).trailing_zeros() as i32,
                            );
                            *ir_mutated = true;
                        }
                        IntBinOp::DivU | IntBinOp::DivUNz if (cb as u32).is_power_of_two() => {
                            inst.op = Op::I32BinImm(
                                IntBinOp::ShrU,
                                a,
                                (cb as u32).trailing_zeros() as i32,
                            );
                            *ir_mutated = true;
                            *reduced_div_rem = true;
                        }
                        IntBinOp::RemU | IntBinOp::RemUNz if (cb as u32).is_power_of_two() => {
                            inst.op = Op::I32BinImm(IntBinOp::And, a, ((cb as u32) - 1) as i32);
                            *ir_mutated = true;
                            *reduced_div_rem = true;
                        }
                        IntBinOp::DivU | IntBinOp::DivUNz if cb != 0 => {
                            inst.op = Op::I32BinImm(IntBinOp::DivU, a, cb);
                            *ir_mutated = true;
                            *reduced_div_rem = true;
                        }
                        IntBinOp::RemU | IntBinOp::RemUNz if cb != 0 => {
                            inst.op = Op::I32BinImm(IntBinOp::RemU, a, cb);
                            *ir_mutated = true;
                            *reduced_div_rem = true;
                        }
                        IntBinOp::DivS | IntBinOp::RemS if cb != 0 && cb != -1 => {
                            inst.op = Op::I32BinImm(bop, a, cb);
                            *ir_mutated = true;
                            *reduced_div_rem = true;
                        }
                        IntBinOp::Shl
                        | IntBinOp::ShrS
                        | IntBinOp::ShrU
                        | IntBinOp::Rotl
                        | IntBinOp::Rotr => {
                            let sh = (cb as u32) & 31;
                            if sh == 0 {
                                st.set_subst(res, a);
                                *ir_mutated = true;
                                return true;
                            }
                            inst.op = Op::I32BinImm(bop, a, sh as i32);
                            *ir_mutated = true;
                        }
                        IntBinOp::Add
                        | IntBinOp::Sub
                        | IntBinOp::Mul
                        | IntBinOp::And
                        | IntBinOp::Or
                        | IntBinOp::Xor => {
                            inst.op = Op::I32BinImm(bop, a, cb);
                            *ir_mutated = true;
                        }
                        _ => {}
                    }
                } else if matches!(
                    bop,
                    IntBinOp::Shl
                        | IntBinOp::ShrS
                        | IntBinOp::ShrU
                        | IntBinOp::Rotl
                        | IntBinOp::Rotr
                ) && let Some(Op::I32BinImm(IntBinOp::And, c, m)) =
                    st.def_op[b.0 as usize]
                    && (m & 31) == 31
                {
                    inst.op = Op::I32Bin(bop, a, c);
                    *ir_mutated = true;
                } else if matches!(bop, IntBinOp::DivU | IntBinOp::RemU)
                    && st.non_zero[b.0 as usize]
                {
                    let nz_op = if bop == IntBinOp::DivU {
                        IntBinOp::DivUNz
                    } else {
                        IntBinOp::RemUNz
                    };
                    inst.op = Op::I32Bin(nz_op, a, b);
                    *ir_mutated = true;
                }
            }
        }
        Op::I64Bin(bop, mut a, mut b) => {
            let ca_opt = st.get_const64(a);
            let cb_opt = st.get_const64(b);
            if let (Some(ca), Some(cb)) = (ca_opt, cb_opt)
                && let Some(v) = fold_i64_bin_const(bop, ca, cb)
            {
                inst.op = Op::ConstI64(v);
                *ir_mutated = true;
            } else {
                let eff_cb = if matches!(
                    bop,
                    IntBinOp::Add | IntBinOp::Mul | IntBinOp::And | IntBinOp::Or | IntBinOp::Xor
                ) && ca_opt.is_some()
                    && cb_opt.is_none()
                {
                    std::mem::swap(&mut a, &mut b);
                    ca_opt
                } else {
                    cb_opt
                };
                if let Some(cb) = eff_cb {
                    match bop {
                        IntBinOp::Add | IntBinOp::Sub | IntBinOp::Or | IntBinOp::Xor if cb == 0 => {
                            st.set_subst(res, a);
                            *ir_mutated = true;
                            return true;
                        }
                        IntBinOp::And if cb == -1 => {
                            st.set_subst(res, a);
                            *ir_mutated = true;
                            return true;
                        }
                        IntBinOp::And | IntBinOp::Mul if cb == 0 => {
                            inst.op = Op::ConstI64(0);
                            *ir_mutated = true;
                        }
                        IntBinOp::Mul | IntBinOp::DivS | IntBinOp::DivU | IntBinOp::DivUNz
                            if cb == 1 =>
                        {
                            if matches!(bop, IntBinOp::DivS | IntBinOp::DivU | IntBinOp::DivUNz) {
                                *reduced_div_rem = true;
                            }
                            st.set_subst(res, a);
                            *ir_mutated = true;
                            return true;
                        }
                        IntBinOp::RemS if cb == 1 || cb == -1 => {
                            inst.op = Op::ConstI64(0);
                            *ir_mutated = true;
                            *reduced_div_rem = true;
                        }
                        IntBinOp::RemU | IntBinOp::RemUNz if cb == 1 => {
                            inst.op = Op::ConstI64(0);
                            *ir_mutated = true;
                            *reduced_div_rem = true;
                        }
                        IntBinOp::Mul if (cb as u64).is_power_of_two() => {
                            inst.op = Op::I64BinImm(
                                IntBinOp::Shl,
                                a,
                                (cb as u64).trailing_zeros() as i32,
                            );
                            *ir_mutated = true;
                        }
                        IntBinOp::DivU | IntBinOp::DivUNz if (cb as u64).is_power_of_two() => {
                            inst.op = Op::I64BinImm(
                                IntBinOp::ShrU,
                                a,
                                (cb as u64).trailing_zeros() as i32,
                            );
                            *ir_mutated = true;
                            *reduced_div_rem = true;
                        }
                        IntBinOp::RemU | IntBinOp::RemUNz
                            if (cb as u64).is_power_of_two()
                                && ((cb as u64) - 1) <= i32::MAX as u64 =>
                        {
                            inst.op = Op::I64BinImm(IntBinOp::And, a, ((cb as u64) - 1) as i32);
                            *ir_mutated = true;
                            *reduced_div_rem = true;
                        }
                        IntBinOp::DivU | IntBinOp::DivUNz if cb >= 2 && cb <= i32::MAX as i64 => {
                            inst.op = Op::I64BinImm(IntBinOp::DivU, a, cb as i32);
                            *ir_mutated = true;
                            *reduced_div_rem = true;
                        }
                        IntBinOp::RemU | IntBinOp::RemUNz if cb >= 2 && cb <= i32::MAX as i64 => {
                            inst.op = Op::I64BinImm(IntBinOp::RemU, a, cb as i32);
                            *ir_mutated = true;
                            *reduced_div_rem = true;
                        }
                        IntBinOp::DivS | IntBinOp::RemS
                            if cb != 0 && cb != -1 && i32::try_from(cb).is_ok() =>
                        {
                            inst.op = Op::I64BinImm(bop, a, cb as i32);
                            *ir_mutated = true;
                            *reduced_div_rem = true;
                        }
                        IntBinOp::Shl
                        | IntBinOp::ShrS
                        | IntBinOp::ShrU
                        | IntBinOp::Rotl
                        | IntBinOp::Rotr => {
                            let sh = (cb as u32) & 63;
                            if sh == 0 {
                                st.set_subst(res, a);
                                *ir_mutated = true;
                                return true;
                            }
                            inst.op = Op::I64BinImm(bop, a, sh as i32);
                            *ir_mutated = true;
                        }
                        IntBinOp::Add
                        | IntBinOp::Sub
                        | IntBinOp::Mul
                        | IntBinOp::And
                        | IntBinOp::Or
                        | IntBinOp::Xor
                            if i32::try_from(cb).is_ok() =>
                        {
                            inst.op = Op::I64BinImm(bop, a, cb as i32);
                            *ir_mutated = true;
                        }
                        _ => {}
                    }
                } else if matches!(
                    bop,
                    IntBinOp::Shl
                        | IntBinOp::ShrS
                        | IntBinOp::ShrU
                        | IntBinOp::Rotl
                        | IntBinOp::Rotr
                ) && let Some(Op::I64BinImm(IntBinOp::And, c, m)) =
                    st.def_op[b.0 as usize]
                    && (m & 63) == 63
                {
                    inst.op = Op::I64Bin(bop, a, c);
                    *ir_mutated = true;
                } else if matches!(bop, IntBinOp::DivU | IntBinOp::RemU)
                    && st.non_zero[b.0 as usize]
                {
                    let nz_op = if bop == IntBinOp::DivU {
                        IntBinOp::DivUNz
                    } else {
                        IntBinOp::RemUNz
                    };
                    inst.op = Op::I64Bin(nz_op, a, b);
                    *ir_mutated = true;
                } else if bop == IntBinOp::Add
                    && let Some(mh) = try_fold_schoolbook_mul_hi_u(st, a, b)
                {
                    match mh {
                        SchoolbookMulHi::Vals(ma, mb) => {
                            inst.op = Op::I64Bin(IntBinOp::MulHiU, ma, mb);
                            *ir_mutated = true;
                        }
                        SchoolbookMulHi::ValConst(ma, bc) => {
                            deferred_const_mul_hi.push((bid, res, ma, bc as i64));
                        }
                    }
                }
            }
        }
        Op::I32CmpImm(cop, a, imm) => {
            if let Some(ca) = st.const32[a.0 as usize] {
                inst.op = Op::ConstI32(i32::from(fold_i32_cmp_const(cop, ca, imm)));
                *ir_mutated = true;
            } else if let Some(bval) =
                fold_taut_i32_cmp_imm(cop, imm).or_else(|| st.eval_bound_i32(cop, a, imm))
            {
                inst.op = Op::ConstI32(i32::from(bval));
                *ir_mutated = true;
            }
        }
        Op::I32Cmp(mut cop, mut a, mut b) => {
            if let (Some(ca), Some(cb)) = (st.const32[a.0 as usize], st.const32[b.0 as usize]) {
                inst.op = Op::ConstI32(i32::from(fold_i32_cmp_const(cop, ca, cb)));
                *ir_mutated = true;
            } else if a == b {
                inst.op = Op::ConstI32(i32::from(fold_taut_cmp_same(cop)));
                *ir_mutated = true;
            } else if let Some(bval) = st.eval_rel_u(cop, a, b) {
                inst.op = Op::ConstI32(i32::from(bval));
                *ir_mutated = true;
            } else {
                if st.const32[a.0 as usize].is_some() && st.const32[b.0 as usize].is_none() {
                    std::mem::swap(&mut a, &mut b);
                    cop = cop.swap();
                }
                if let Some(cb) = st.const32[b.0 as usize] {
                    if let Some(bval) =
                        fold_taut_i32_cmp_imm(cop, cb).or_else(|| st.eval_bound_i32(cop, a, cb))
                    {
                        inst.op = Op::ConstI32(i32::from(bval));
                    } else {
                        inst.op = Op::I32CmpImm(cop, a, cb);
                    }
                    *ir_mutated = true;
                }
            }
        }
        Op::I64CmpImm(cop, a, imm) => {
            if let Some(ca) = st.get_const64(a) {
                inst.op = Op::ConstI32(i32::from(fold_i64_cmp_const(cop, ca, i64::from(imm))));
                *ir_mutated = true;
            } else if let Some(bval) = fold_taut_i64_cmp_imm(cop, i64::from(imm))
                .or_else(|| fold_i64_cmp_zero_fact(st, cop, a, i64::from(imm)))
            {
                inst.op = Op::ConstI32(i32::from(bval));
                *ir_mutated = true;
            }
        }
        Op::I64Cmp(mut cop, mut a, mut b) => {
            let ca_opt = st.get_const64(a);
            let cb_opt = st.get_const64(b);
            if let (Some(ca), Some(cb)) = (ca_opt, cb_opt) {
                inst.op = Op::ConstI32(i32::from(fold_i64_cmp_const(cop, ca, cb)));
                *ir_mutated = true;
            } else if a == b {
                inst.op = Op::ConstI32(i32::from(fold_taut_cmp_same(cop)));
                *ir_mutated = true;
            } else if let Some(bval) = st.eval_rel_u(cop, a, b) {
                inst.op = Op::ConstI32(i32::from(bval));
                *ir_mutated = true;
            } else {
                let eff_cb = if ca_opt.is_some() && cb_opt.is_none() {
                    std::mem::swap(&mut a, &mut b);
                    cop = cop.swap();
                    ca_opt
                } else {
                    cb_opt
                };
                if let Some(cb) = eff_cb {
                    if let Some(bval) = fold_taut_i64_cmp_imm(cop, cb)
                        .or_else(|| fold_i64_cmp_zero_fact(st, cop, a, cb))
                    {
                        inst.op = Op::ConstI32(i32::from(bval));
                        *ir_mutated = true;
                    } else if let Ok(imm32) = i32::try_from(cb) {
                        inst.op = Op::I64CmpImm(cop, a, imm32);
                        *ir_mutated = true;
                    }
                }
            }
        }
        Op::Select { cond, a, b } => {
            if let Some(c) = st.const32[cond.0 as usize] {
                st.set_subst(res, if c != 0 { a } else { b });
                return true;
            } else if a == b {
                st.set_subst(res, a);
                return true;
            } else if st.non_wrap_bound[cond.0 as usize].is_some_and(|hi| hi <= 1) {
                if st.const32[a.0 as usize] == Some(1) && st.const32[b.0 as usize] == Some(0) {
                    st.set_subst(res, cond);
                    *ir_mutated = true;
                    return true;
                } else if st.get_const64(a) == Some(1) && st.get_const64(b) == Some(0) {
                    inst.op = Op::I64ExtendI32U(cond);
                    *ir_mutated = true;
                }
            }
        }
        Op::CmpSelect { kind, a, b, tv, fv } => {
            let known = match kind {
                CmpBranchKind::I32(cop) => st.const32[a.0 as usize]
                    .zip(st.const32[b.0 as usize])
                    .map(|(ca, cb)| fold_i32_cmp_const(cop, ca, cb)),
                CmpBranchKind::I32Imm(cop, imm) => {
                    st.const32[a.0 as usize].map(|ca| fold_i32_cmp_const(cop, ca, imm))
                }
                CmpBranchKind::I64(cop) => st
                    .get_const64(a)
                    .zip(st.get_const64(b))
                    .map(|(ca, cb)| fold_i64_cmp_const(cop, ca, cb)),
                CmpBranchKind::I64Imm(cop, imm) => st
                    .get_const64(a)
                    .map(|ca| fold_i64_cmp_const(cop, ca, i64::from(imm)))
                    .or_else(|| fold_i64_cmp_zero_fact(st, cop, a, i64::from(imm))),
                _ => None,
            };
            if let Some(take_tv) = known {
                st.set_subst(res, if take_tv { tv } else { fv });
                return true;
            } else if tv == fv {
                st.set_subst(res, tv);
                return true;
            } else if st.const32[tv.0 as usize] == Some(1) && st.const32[fv.0 as usize] == Some(0) {
                inst.op = match kind {
                    CmpBranchKind::I32(cop) => Op::I32Cmp(cop, a, b),
                    CmpBranchKind::I32Imm(cop, imm) => Op::I32CmpImm(cop, a, imm),
                    CmpBranchKind::I64(cop) => Op::I64Cmp(cop, a, b),
                    CmpBranchKind::I64Imm(cop, imm) => Op::I64CmpImm(cop, a, imm),
                    CmpBranchKind::F32(cop) => Op::F32Cmp(cop, a, b),
                    CmpBranchKind::F64(cop) => Op::F64Cmp(cop, a, b),
                };
                *ir_mutated = true;
            } else if st.const32[tv.0 as usize] == Some(0) && st.const32[fv.0 as usize] == Some(1) {
                match kind {
                    CmpBranchKind::I32(cop) => {
                        inst.op = Op::I32Cmp(cop.invert_int(), a, b);
                        *ir_mutated = true;
                    }
                    CmpBranchKind::I32Imm(cop, imm) => {
                        inst.op = Op::I32CmpImm(cop.invert_int(), a, imm);
                        *ir_mutated = true;
                    }
                    CmpBranchKind::I64(cop) => {
                        inst.op = Op::I64Cmp(cop.invert_int(), a, b);
                        *ir_mutated = true;
                    }
                    CmpBranchKind::I64Imm(cop, imm) => {
                        inst.op = Op::I64CmpImm(cop.invert_int(), a, imm);
                        *ir_mutated = true;
                    }
                    _ => {}
                }
            }
        }
        Op::V128Un { op: 0xfda9, a } => {
            // `i32x4.extend_low_i16x8_u(i16x8.extend_low_i8x16_u(x))` ->
            // single `pmovzxbd` / `vpmovzxbd` (`V128_UN_I32X4_EXTEND_LOW_I8X16_U`).
            if let Some(Op::V128Un { op: 0xfd89, a: src }) = st.def_op[a.0 as usize] {
                inst.op = Op::V128Un {
                    op: crate::x64::ir::V128_UN_I32X4_EXTEND_LOW_I8X16_U,
                    a: src,
                };
                *ir_mutated = true;
            }
        }
        Op::V128ReplaceLane {
            kind: SimdLaneKind::I32x4,
            v: v2,
            x: x3,
            lane: 3,
        } => {
            // Fuse 4-lane byte-extract + i32x4 rebuild
            // (`splat/replace0` + `replace 1,2,3` of `extract_lane_u(src, 0..3)`)
            // into single `V128_UN_I32X4_EXTEND_LOW_I8X16_U` (`vpmovzxbd`).
            if let Some(Op::V128ReplaceLane {
                kind: SimdLaneKind::I32x4,
                v: v1,
                x: x2,
                lane: 2,
            }) = st.def_op[v2.0 as usize]
                && let Some(Op::V128ReplaceLane {
                    kind: SimdLaneKind::I32x4,
                    v: v0,
                    x: x1,
                    lane: 1,
                }) = st.def_op[v1.0 as usize]
            {
                let x0_opt = match st.def_op[v0.0 as usize] {
                    Some(Op::V128Splat {
                        kind: SimdSplatKind::I32x4,
                        val,
                    }) => Some(val),
                    Some(Op::V128ReplaceLane {
                        kind: SimdLaneKind::I32x4,
                        x,
                        lane: 0,
                        ..
                    }) => Some(x),
                    _ => None,
                };
                if let Some(x0) = x0_opt
                    && let (
                        Some(Op::V128ExtractLane {
                            kind: SimdLaneKind::I8x16U,
                            v: s0,
                            lane: 0,
                        }),
                        Some(Op::V128ExtractLane {
                            kind: SimdLaneKind::I8x16U,
                            v: s1,
                            lane: 1,
                        }),
                        Some(Op::V128ExtractLane {
                            kind: SimdLaneKind::I8x16U,
                            v: s2,
                            lane: 2,
                        }),
                        Some(Op::V128ExtractLane {
                            kind: SimdLaneKind::I8x16U,
                            v: s3,
                            lane: 3,
                        }),
                    ) = (
                        st.def_op[x0.0 as usize],
                        st.def_op[x1.0 as usize],
                        st.def_op[x2.0 as usize],
                        st.def_op[x3.0 as usize],
                    )
                    && s0 == s1
                    && s0 == s2
                    && s0 == s3
                {
                    inst.op = Op::V128Un {
                        op: crate::x64::ir::V128_UN_I32X4_EXTEND_LOW_I8X16_U,
                        a: s0,
                    };
                    *ir_mutated = true;
                }
            }
        }
        Op::RefEq(a, b) => {
            if a == b {
                inst.op = Op::ConstI32(1);
                *ir_mutated = true;
            } else {
                let ea = st.gc_exact_types[a.0 as usize];
                let eb = st.gc_exact_types[b.0 as usize];
                let known = match (ea, eb) {
                    (Some(GcExactType::Null), Some(GcExactType::Null)) => Some(1),
                    (
                        Some(GcExactType::Null),
                        Some(GcExactType::I31 | GcExactType::Concrete(_)),
                    )
                    | (
                        Some(GcExactType::I31 | GcExactType::Concrete(_)),
                        Some(GcExactType::Null),
                    ) => Some(0),
                    (Some(GcExactType::Null), _) if st.non_zero[b.0 as usize] => Some(0),
                    (_, Some(GcExactType::Null)) if st.non_zero[a.0 as usize] => Some(0),
                    (Some(GcExactType::I31), Some(GcExactType::Concrete(_)))
                    | (Some(GcExactType::Concrete(_)), Some(GcExactType::I31)) => Some(0),
                    (Some(GcExactType::Concrete(c1)), Some(GcExactType::Concrete(c2)))
                        if c1 != c2 =>
                    {
                        Some(0)
                    }
                    _ => None,
                };
                if let Some(c) = known {
                    inst.op = Op::ConstI32(c);
                    *ir_mutated = true;
                }
            }
        }
        _ => {}
    }

    false
}

pub(super) fn fold_branch_term(term: &mut Term, st: &GvnState<'_>) -> bool {
    let mut folded = false;
    // Constant-fold newly known conditional branches after inlining/GVN.
    match *term {
        Term::BranchIf {
            cond,
            then_bb,
            then_args,
            else_bb,
            else_args,
        } => {
            if let Some(c) = st.const32[cond.0 as usize] {
                *term = if c != 0 {
                    Term::Jump {
                        target: then_bb,
                        args: then_args,
                    }
                } else {
                    Term::Jump {
                        target: else_bb,
                        args: else_args,
                    }
                };
                folded = true;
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
            let known = match kind {
                CmpBranchKind::I32(cop) => st.const32[a.0 as usize]
                    .zip(st.const32[b.0 as usize])
                    .map(|(ca, cb)| fold_i32_cmp_const(cop, ca, cb))
                    .or_else(|| (a == b).then(|| fold_taut_cmp_same(cop)))
                    .or_else(|| st.eval_rel_u(cop, a, b))
                    .or_else(|| {
                        st.const32[b.0 as usize].and_then(|cb| {
                            fold_taut_i32_cmp_imm(cop, cb).or_else(|| st.eval_bound_i32(cop, a, cb))
                        })
                    })
                    .or_else(|| {
                        st.const32[a.0 as usize].and_then(|ca| {
                            let sc = cop.swap();
                            fold_taut_i32_cmp_imm(sc, ca).or_else(|| st.eval_bound_i32(sc, b, ca))
                        })
                    }),
                CmpBranchKind::I32Imm(cop, imm) => st.const32[a.0 as usize]
                    .map(|ca| fold_i32_cmp_const(cop, ca, imm))
                    .or_else(|| fold_taut_i32_cmp_imm(cop, imm))
                    .or_else(|| st.eval_bound_i32(cop, a, imm)),
                CmpBranchKind::I64(cop) => st
                    .get_const64(a)
                    .zip(st.get_const64(b))
                    .map(|(ca, cb)| fold_i64_cmp_const(cop, ca, cb))
                    .or_else(|| (a == b).then(|| fold_taut_cmp_same(cop)))
                    .or_else(|| st.eval_rel_u(cop, a, b))
                    .or_else(|| {
                        st.get_const64(b).and_then(|cb| {
                            fold_taut_i64_cmp_imm(cop, cb)
                                .or_else(|| fold_i64_cmp_zero_fact(st, cop, a, cb))
                        })
                    })
                    .or_else(|| {
                        st.get_const64(a).and_then(|ca| {
                            let sc = cop.swap();
                            fold_taut_i64_cmp_imm(sc, ca)
                                .or_else(|| fold_i64_cmp_zero_fact(st, sc, b, ca))
                        })
                    }),
                CmpBranchKind::I64Imm(cop, imm) => st
                    .get_const64(a)
                    .map(|ca| fold_i64_cmp_const(cop, ca, i64::from(imm)))
                    .or_else(|| fold_taut_i64_cmp_imm(cop, i64::from(imm)))
                    .or_else(|| fold_i64_cmp_zero_fact(st, cop, a, i64::from(imm))),
                _ => None,
            };
            if let Some(take_then) = known {
                *term = if take_then {
                    Term::Jump {
                        target: then_bb,
                        args: then_args,
                    }
                } else {
                    Term::Jump {
                        target: else_bb,
                        args: else_args,
                    }
                };
                folded = true;
            }
        }
        _ => {}
    }

    folded
}

#[inline]
fn fold_i64_cmp_zero_fact(st: &GvnState<'_>, op: CmpOp, a: Val, imm: i64) -> Option<bool> {
    if st.gc_exact_types[a.0 as usize] == Some(GcExactType::Null) {
        return Some(fold_i64_cmp_const(op, 0, imm));
    }
    if imm == 0
        && (st.non_zero[a.0 as usize]
            || matches!(
                st.gc_exact_types[a.0 as usize],
                Some(GcExactType::I31 | GcExactType::Concrete(_))
            ))
    {
        return match op {
            CmpOp::Eq | CmpOp::LeU => Some(false),
            CmpOp::Ne | CmpOp::GtU => Some(true),
            _ => None,
        };
    }
    None
}

#[inline]
fn fold_taut_cmp_same(op: CmpOp) -> bool {
    matches!(
        op,
        CmpOp::Eq | CmpOp::LeS | CmpOp::LeU | CmpOp::GeS | CmpOp::GeU
    )
}

#[inline]
fn fold_taut_i32_cmp_imm(op: CmpOp, imm: i32) -> Option<bool> {
    match (op, imm) {
        (CmpOp::LtU, 0) | (CmpOp::GtU, -1) | (CmpOp::LtS, i32::MIN) | (CmpOp::GtS, i32::MAX) => {
            Some(false)
        }
        (CmpOp::GeU, 0) | (CmpOp::LeU, -1) | (CmpOp::GeS, i32::MIN) | (CmpOp::LeS, i32::MAX) => {
            Some(true)
        }
        _ => None,
    }
}

#[inline]
fn fold_taut_i64_cmp_imm(op: CmpOp, imm: i64) -> Option<bool> {
    match (op, imm) {
        (CmpOp::LtU, 0) | (CmpOp::GtU, -1) | (CmpOp::LtS, i64::MIN) | (CmpOp::GtS, i64::MAX) => {
            Some(false)
        }
        (CmpOp::GeU, 0) | (CmpOp::LeU, -1) | (CmpOp::GeS, i64::MIN) | (CmpOp::LeS, i64::MAX) => {
            Some(true)
        }
        _ => None,
    }
}
