use super::super::{float, integer};
use super::op::RegOp;
use crate::{Result, trap};

#[inline(always)]
pub(super) fn eval_i32_cmp(cmp: u8, a: u32, b: u32) -> bool {
    match cmp {
        0 => a == b,
        1 => a != b,
        2 => (a as i32) < (b as i32),
        3 => a < b,
        4 => (a as i32) > (b as i32),
        5 => a > b,
        6 => (a as i32) <= (b as i32),
        7 => a <= b,
        8 => (a as i32) >= (b as i32),
        _ => a >= b,
    }
}

#[inline(always)]
pub(super) fn eval_i64_cmp(cmp: u8, a: u64, b: u64) -> bool {
    match cmp {
        0 => a == b,
        1 => a != b,
        2 => (a as i64) < (b as i64),
        3 => a < b,
        4 => (a as i64) > (b as i64),
        5 => a > b,
        6 => (a as i64) <= (b as i64),
        7 => a <= b,
        8 => (a as i64) >= (b as i64),
        _ => a >= b,
    }
}

#[inline(always)]
pub(super) fn eval_f32_cmp(cmp: u8, a: f32, b: f32) -> bool {
    match cmp {
        0 => a == b,
        1 => a != b,
        2 => a < b,
        3 => a > b,
        4 => a <= b,
        _ => a >= b,
    }
}

#[inline(always)]
pub(super) fn eval_f64_cmp(cmp: u8, a: f64, b: f64) -> bool {
    match cmp {
        0 => a == b,
        1 => a != b,
        2 => a < b,
        3 => a > b,
        4 => a <= b,
        _ => a >= b,
    }
}

#[inline(always)]
pub(super) fn wasm_f32_min(fa: f32, fb: f32) -> u32 {
    let r = if fa.is_nan() || fb.is_nan() {
        f32::NAN
    } else if fa == fb {
        f32::from_bits(fa.to_bits() | fb.to_bits())
    } else {
        fa.min(fb)
    };
    r.to_bits()
}

#[inline(always)]
pub(super) fn wasm_f32_max(fa: f32, fb: f32) -> u32 {
    let r = if fa.is_nan() || fb.is_nan() {
        f32::NAN
    } else if fa == fb {
        f32::from_bits(fa.to_bits() & fb.to_bits())
    } else {
        fa.max(fb)
    };
    r.to_bits()
}

#[inline(always)]
pub(super) fn wasm_f64_min(fa: f64, fb: f64) -> u64 {
    let r = if fa.is_nan() || fb.is_nan() {
        f64::NAN
    } else if fa == fb {
        f64::from_bits(fa.to_bits() | fb.to_bits())
    } else {
        fa.min(fb)
    };
    r.to_bits()
}

#[inline(always)]
pub(super) fn wasm_f64_max(fa: f64, fb: f64) -> u64 {
    let r = if fa.is_nan() || fb.is_nan() {
        f64::NAN
    } else if fa == fb {
        f64::from_bits(fa.to_bits() & fb.to_bits())
    } else {
        fa.max(fb)
    };
    r.to_bits()
}

#[cold]
#[inline(never)]
pub(super) fn exec_cold_scalar_alu(op: RegOp, regs: &mut [u64]) -> Result<()> {
    match op {
        RegOp::I32DivS { dst, a, b, .. } => {
            let va = regs[a as usize] as i32;
            let vb = regs[b as usize] as i32;
            if vb == 0 {
                return Err(trap("integer divide by zero"));
            }
            let Some(q) = va.checked_div(vb) else {
                return Err(trap("integer overflow"));
            };
            regs[dst as usize] = q as u32 as u64;
        }
        RegOp::I32DivU { dst, a, b, .. } => {
            let vb = regs[b as usize] as u32;
            if vb == 0 {
                return Err(trap("integer divide by zero"));
            }
            regs[dst as usize] = ((regs[a as usize] as u32) / vb) as u64;
        }
        RegOp::I32RemS { dst, a, b, .. } => {
            let vb = regs[b as usize] as i32;
            if vb == 0 {
                return Err(trap("integer divide by zero"));
            }
            regs[dst as usize] = (regs[a as usize] as i32).wrapping_rem(vb) as u32 as u64;
        }
        RegOp::I32RemU { dst, a, b, .. } => {
            let vb = regs[b as usize] as u32;
            if vb == 0 {
                return Err(trap("integer divide by zero"));
            }
            regs[dst as usize] = ((regs[a as usize] as u32) % vb) as u64;
        }
        RegOp::Unary {
            op: uop, dst, src, ..
        } => {
            let a = regs[src as usize];
            let v = if integer::supported(uop) {
                integer::unary(uop, a)?
            } else {
                float::unary(uop, a)?
            };
            regs[dst as usize] = v;
        }
        RegOp::Binary {
            op: bop, dst, a, b, ..
        } => {
            let va = regs[a as usize];
            let vb = regs[b as usize];
            let v = if integer::supported(bop) {
                integer::binary(bop, va, vb)?
            } else {
                float::binary(bop, va, vb)?
            };
            regs[dst as usize] = v;
        }
        RegOp::WideArith { kind, base } => {
            let b = base as usize;
            let bits = match kind {
                0 | 1 => {
                    let a = (u128::from(regs[b + 1]) << 64) | u128::from(regs[b]);
                    let rhs = (u128::from(regs[b + 3]) << 64) | u128::from(regs[b + 2]);
                    if kind == 0 {
                        a.wrapping_add(rhs)
                    } else {
                        a.wrapping_sub(rhs)
                    }
                }
                2 => ((regs[b] as i64 as i128) * (regs[b + 1] as i64 as i128)) as u128,
                _ => u128::from(regs[b]) * u128::from(regs[b + 1]),
            };
            regs[b] = bits as u64;
            regs[b + 1] = (bits >> 64) as u64;
        }
        _ => unreachable!(),
    }
    Ok(())
}
