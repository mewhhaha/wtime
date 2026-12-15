//! Scalar numeric instruction emission and stack effects.

use super::Res;
use super::function::CEmitter;
use wtime_types::ValType;

/// Operand stack `(pops, pushes)` for pure numeric opcodes handled by `emit_c_numeric`.
pub(super) fn c_numeric_arity(op: u16) -> Option<(usize, usize)> {
    let pops = match op {
        0x45
        | 0x50
        | 0x67..=0x69
        | 0x79..=0x7b
        | 0x8b..=0x91
        | 0x99..=0x9f
        | 0xa7..=0xc4
        | 0xfc00..=0xfc07 => 1,
        0x46..=0x4f | 0x51..=0x66 | 0x6a..=0x78 | 0x7c..=0x8a | 0x92..=0x98 | 0xa0..=0xa6 => 2,
        _ => return None,
    };
    Some((pops, 1))
}

pub(super) fn emit_c_numeric(e: &mut CEmitter, op: u16) -> Res<()> {
    use ValType::{F32, F64, I32, I64};
    let trap_op: Option<(usize, ValType, &str, &str)> = match op {
        0x6d => Some((2, I32, "R_i32", "wt_i32_div_s({a}, {b})")),
        0x6e => Some((2, I32, "R_i32", "wt_i32_div_u({a}, {b})")),
        0x6f => Some((2, I32, "R_i32", "wt_i32_rem_s({a}, {b})")),
        0x70 => Some((2, I32, "R_i32", "wt_i32_rem_u({a}, {b})")),
        0x7f => Some((2, I64, "R_i64", "wt_i64_div_s({a}, {b})")),
        0x80 => Some((2, I64, "R_i64", "wt_i64_div_u({a}, {b})")),
        0x81 => Some((2, I64, "R_i64", "wt_i64_rem_s({a}, {b})")),
        0x82 => Some((2, I64, "R_i64", "wt_i64_rem_u({a}, {b})")),
        0xa8 => Some((1, I32, "R_i32", "wt_i32_trunc_f32_s({a})")),
        0xa9 => Some((1, I32, "R_i32", "wt_i32_trunc_f32_u({a})")),
        0xaa => Some((1, I32, "R_i32", "wt_i32_trunc_f64_s({a})")),
        0xab => Some((1, I32, "R_i32", "wt_i32_trunc_f64_u({a})")),
        0xae => Some((1, I64, "R_i64", "wt_i64_trunc_f32_s({a})")),
        0xaf => Some((1, I64, "R_i64", "wt_i64_trunc_f32_u({a})")),
        0xb0 => Some((1, I64, "R_i64", "wt_i64_trunc_f64_s({a})")),
        0xb1 => Some((1, I64, "R_i64", "wt_i64_trunc_f64_u({a})")),
        _ => None,
    };
    if let Some((arity, out_t, rty, tmpl)) = trap_op {
        let b = if arity == 2 { Some(e.pop()?.0) } else { None };
        let (a, _) = e.pop()?;
        let mut expr = tmpl.replace("{a}", &a);
        if let Some(b) = b {
            expr = expr.replace("{b}", &b);
        }
        let r = format!("cr_{rty}");
        e.declare(&r, rty);
        let go = e.trap_code_goto(&format!("{r}.trap"));
        e.line(&format!("{r} = {expr};"));
        e.line(&format!("if (WT_UNLIKELY({r}.trap)) {go}"));
        e.push(out_t, &format!("{r}.v"))?;
        return Ok(());
    }

    let (arity, out_t, tmpl): (usize, ValType, &str) = match op {
        0x45 => (1, I32, "(int32_t)(({a}) == 0)"),
        0x46 => (2, I32, "(int32_t)(({a}) == ({b}))"),
        0x47 => (2, I32, "(int32_t)(({a}) != ({b}))"),
        0x48 => (2, I32, "(int32_t)(({a}) < ({b}))"),
        0x49 => (2, I32, "(int32_t)((uint32_t)({a}) < (uint32_t)({b}))"),
        0x4a => (2, I32, "(int32_t)(({a}) > ({b}))"),
        0x4b => (2, I32, "(int32_t)((uint32_t)({a}) > (uint32_t)({b}))"),
        0x4c => (2, I32, "(int32_t)(({a}) <= ({b}))"),
        0x4d => (2, I32, "(int32_t)((uint32_t)({a}) <= (uint32_t)({b}))"),
        0x4e => (2, I32, "(int32_t)(({a}) >= ({b}))"),
        0x4f => (2, I32, "(int32_t)((uint32_t)({a}) >= (uint32_t)({b}))"),
        0x50 => (1, I32, "(int32_t)(({a}) == 0)"),
        0x51 => (2, I32, "(int32_t)(({a}) == ({b}))"),
        0x52 => (2, I32, "(int32_t)(({a}) != ({b}))"),
        0x53 => (2, I32, "(int32_t)(({a}) < ({b}))"),
        0x54 => (2, I32, "(int32_t)((uint64_t)({a}) < (uint64_t)({b}))"),
        0x55 => (2, I32, "(int32_t)(({a}) > ({b}))"),
        0x56 => (2, I32, "(int32_t)((uint64_t)({a}) > (uint64_t)({b}))"),
        0x57 => (2, I32, "(int32_t)(({a}) <= ({b}))"),
        0x58 => (2, I32, "(int32_t)((uint64_t)({a}) <= (uint64_t)({b}))"),
        0x59 => (2, I32, "(int32_t)(({a}) >= ({b}))"),
        0x5a => (2, I32, "(int32_t)((uint64_t)({a}) >= (uint64_t)({b}))"),
        0x5b | 0x61 => (2, I32, "(int32_t)(({a}) == ({b}))"),
        0x5c | 0x62 => (2, I32, "(int32_t)(({a}) != ({b}))"),
        0x5d | 0x63 => (2, I32, "(int32_t)(({a}) < ({b}))"),
        0x5e | 0x64 => (2, I32, "(int32_t)(({a}) > ({b}))"),
        0x5f | 0x65 => (2, I32, "(int32_t)(({a}) <= ({b}))"),
        0x60 | 0x66 => (2, I32, "(int32_t)(({a}) >= ({b}))"),
        0x67 => (1, I32, "wt_i32_clz({a})"),
        0x68 => (1, I32, "wt_i32_ctz({a})"),
        0x69 => (1, I32, "wt_i32_popcnt({a})"),
        0x6a => (2, I32, "wt_i32_add({a}, {b})"),
        0x6b => (2, I32, "wt_i32_sub({a}, {b})"),
        0x6c => (2, I32, "wt_i32_mul({a}, {b})"),
        0x71 => (2, I32, "(int32_t)((uint32_t)({a}) & (uint32_t)({b}))"),
        0x72 => (2, I32, "(int32_t)((uint32_t)({a}) | (uint32_t)({b}))"),
        0x73 => (2, I32, "(int32_t)((uint32_t)({a}) ^ (uint32_t)({b}))"),
        0x74 => (2, I32, "wt_i32_shl({a}, {b})"),
        0x75 => (2, I32, "wt_i32_shr_s({a}, {b})"),
        0x76 => (2, I32, "wt_i32_shr_u({a}, {b})"),
        0x77 => (2, I32, "wt_i32_rotl({a}, {b})"),
        0x78 => (2, I32, "wt_i32_rotr({a}, {b})"),
        0x79 => (1, I64, "wt_i64_clz({a})"),
        0x7a => (1, I64, "wt_i64_ctz({a})"),
        0x7b => (1, I64, "wt_i64_popcnt({a})"),
        0x7c => (2, I64, "wt_i64_add({a}, {b})"),
        0x7d => (2, I64, "wt_i64_sub({a}, {b})"),
        0x7e => (2, I64, "wt_i64_mul({a}, {b})"),
        0x83 => (2, I64, "(int64_t)((uint64_t)({a}) & (uint64_t)({b}))"),
        0x84 => (2, I64, "(int64_t)((uint64_t)({a}) | (uint64_t)({b}))"),
        0x85 => (2, I64, "(int64_t)((uint64_t)({a}) ^ (uint64_t)({b}))"),
        0x86 => (2, I64, "wt_i64_shl({a}, {b})"),
        0x87 => (2, I64, "wt_i64_shr_s({a}, {b})"),
        0x88 => (2, I64, "wt_i64_shr_u({a}, {b})"),
        0x89 => (2, I64, "wt_i64_rotl({a}, {b})"),
        0x8a => (2, I64, "wt_i64_rotr({a}, {b})"),
        0x8b => (1, F32, "__builtin_fabsf({a})"),
        0x8c => (1, F32, "(-({a}))"),
        0x8d => (1, F32, "__builtin_ceilf({a})"),
        0x8e => (1, F32, "__builtin_floorf({a})"),
        0x8f => (1, F32, "__builtin_truncf({a})"),
        0x90 => (1, F32, "__builtin_roundevenf({a})"),
        0x91 => (1, F32, "__builtin_sqrtf({a})"),
        0x92 => (2, F32, "(({a}) + ({b}))"),
        0x93 => (2, F32, "(({a}) - ({b}))"),
        0x94 => (2, F32, "(({a}) * ({b}))"),
        0x95 => (2, F32, "(({a}) / ({b}))"),
        0x96 => (2, F32, "wt_f32_min({a}, {b})"),
        0x97 => (2, F32, "wt_f32_max({a}, {b})"),
        0x98 => (2, F32, "__builtin_copysignf({a}, {b})"),
        0x99 => (1, F64, "__builtin_fabs({a})"),
        0x9a => (1, F64, "(-({a}))"),
        0x9b => (1, F64, "__builtin_ceil({a})"),
        0x9c => (1, F64, "__builtin_floor({a})"),
        0x9d => (1, F64, "__builtin_trunc({a})"),
        0x9e => (1, F64, "__builtin_roundeven({a})"),
        0x9f => (1, F64, "__builtin_sqrt({a})"),
        0xa0 => (2, F64, "(({a}) + ({b}))"),
        0xa1 => (2, F64, "(({a}) - ({b}))"),
        0xa2 => (2, F64, "(({a}) * ({b}))"),
        0xa3 => (2, F64, "(({a}) / ({b}))"),
        0xa4 => (2, F64, "wt_f64_min({a}, {b})"),
        0xa5 => (2, F64, "wt_f64_max({a}, {b})"),
        0xa6 => (2, F64, "__builtin_copysign({a}, {b})"),
        0xa7 => (1, I32, "(int32_t)(uint32_t)(uint64_t)({a})"),
        0xac => (1, I64, "(int64_t)({a})"),
        0xad => (1, I64, "(int64_t)(uint64_t)(uint32_t)({a})"),
        0xb2 => (1, F32, "(float)({a})"),
        0xb3 => (1, F32, "(float)(uint32_t)({a})"),
        0xb4 => (1, F32, "(float)({a})"),
        0xb5 => (1, F32, "(float)(uint64_t)({a})"),
        0xb6 => (1, F32, "(float)({a})"),
        0xb7 => (1, F64, "(double)({a})"),
        0xb8 => (1, F64, "(double)(uint32_t)({a})"),
        0xb9 => (1, F64, "(double)({a})"),
        0xba => (1, F64, "(double)(uint64_t)({a})"),
        0xbb => (1, F64, "(double)({a})"),
        0xbc => (1, I32, "(int32_t)wt_f32_to_bits({a})"),
        0xbd => (1, I64, "(int64_t)wt_f64_to_bits({a})"),
        0xbe => (1, F32, "wt_f32_bits((uint32_t)({a}))"),
        0xbf => (1, F64, "wt_f64_bits((uint64_t)({a}))"),
        0xc0 => (1, I32, "(int32_t)(int8_t)(uint8_t)({a})"),
        0xc1 => (1, I32, "(int32_t)(int16_t)(uint16_t)({a})"),
        0xc2 => (1, I64, "(int64_t)(int8_t)(uint8_t)({a})"),
        0xc3 => (1, I64, "(int64_t)(int16_t)(uint16_t)({a})"),
        0xc4 => (1, I64, "(int64_t)(int32_t)(uint32_t)({a})"),
        0xfc00 => (1, I32, "wt_i32_trunc_sat_f32_s({a})"),
        0xfc01 => (1, I32, "wt_i32_trunc_sat_f32_u({a})"),
        0xfc02 => (1, I32, "wt_i32_trunc_sat_f64_s({a})"),
        0xfc03 => (1, I32, "wt_i32_trunc_sat_f64_u({a})"),
        0xfc04 => (1, I64, "wt_i64_trunc_sat_f32_s({a})"),
        0xfc05 => (1, I64, "wt_i64_trunc_sat_f32_u({a})"),
        0xfc06 => (1, I64, "wt_i64_trunc_sat_f64_s({a})"),
        0xfc07 => (1, I64, "wt_i64_trunc_sat_f64_u({a})"),
        _ => return Err(format!("unsupported instruction {op:#x}")),
    };
    let b = if arity == 2 { Some(e.pop_dep()?) } else { None };
    let (a, _, da) = e.pop_dep()?;
    let (ac, am) = (da.const_u32, da.max_u32);
    let (bc, bm) = b
        .as_ref()
        .map_or((None, None), |(_, _, db)| (db.const_u32, db.max_u32));
    let mut expr = tmpl.replace("{a}", &a);
    let mut dep = da;
    if let Some((b, _, db)) = b {
        expr = expr.replace("{b}", &b);
        dep = dep.union(&db);
    } else {
        dep.const_u32 = None;
        dep.max_u32 = None;
    }
    if out_t == I32 {
        match op {
            0x45..=0x66 => {
                dep.max_u32 = Some(1);
            }
            0x67..=0x69 => {
                dep.max_u32 = Some(32);
            }
            0x6a => {
                dep.const_u32 = ac.zip(bc).map(|(x, y)| x.wrapping_add(y));
                dep.max_u32 = am.zip(bm).and_then(|(x, y)| x.checked_add(y));
            }
            0x6c => {
                dep.const_u32 = ac.zip(bc).map(|(x, y)| x.wrapping_mul(y));
                dep.max_u32 = am.zip(bm).and_then(|(x, y)| x.checked_mul(y));
            }
            0x71 => {
                dep.const_u32 = ac.zip(bc).map(|(x, y)| x & y);
                dep.max_u32 = match (am, bm) {
                    (Some(x), Some(y)) => Some(x.min(y)),
                    (Some(x), None) => Some(x),
                    (None, Some(y)) => Some(y),
                    (None, None) => None,
                };
            }
            0x74 => {
                if let Some(s) = bc {
                    let sh = s & 31;
                    dep.const_u32 = ac.map(|x| x.wrapping_shl(sh));
                    dep.max_u32 = am.and_then(|x| (x <= (u32::MAX >> sh)).then_some(x << sh));
                }
            }
            0x76 => {
                if let Some(s) = bc {
                    let sh = s & 31;
                    dep.const_u32 = ac.map(|x| x.wrapping_shr(sh));
                    dep.max_u32 = Some(am.unwrap_or(u32::MAX) >> sh);
                }
            }
            _ => {}
        }
    }
    e.push_pure(out_t, &expr, dep)
}
