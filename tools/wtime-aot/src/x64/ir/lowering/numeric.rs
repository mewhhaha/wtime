use super::super::{CmpOp, FloatBinOp, FloatUnOp, IntBinOp, Op, Res, TruncOp, Ty, Val};
use super::Builder;
use wtime_validate::{Immediate, Instruction};

pub(super) fn lower(b: &mut Builder, stack: &mut Vec<Val>, insn: &Instruction) -> Res<()> {
    let op = insn.opcode;
    match op {
        0x41 => {
            let Immediate::I32(v) = insn.immediate else {
                return Err("i32.const".into());
            };
            let r = b.const_i32(v);
            stack.push(r);
        }
        0x42 => {
            let Immediate::I64(v) = insn.immediate else {
                return Err("i64.const".into());
            };
            let r = b.const_i64(v);
            stack.push(r);
        }
        0x43 => {
            let Immediate::F32(v) = insn.immediate else {
                return Err("f32.const".into());
            };
            let r = b.emit(Ty::F32, Op::ConstF32(v));
            stack.push(r);
        }
        0x44 => {
            let Immediate::F64(v) = insn.immediate else {
                return Err("f64.const".into());
            };
            let r = b.emit(Ty::F64, Op::ConstF64(v));
            stack.push(r);
        }
        0xfc13 => {
            // i64.add128(a_lo, a_hi, b_lo, b_hi) -> (lo, hi)
            let b_hi = stack.pop().ok_or("i64.add128 b_hi")?;
            let b_lo = stack.pop().ok_or("i64.add128 b_lo")?;
            let a_hi = stack.pop().ok_or("i64.add128 a_hi")?;
            let a_lo = stack.pop().ok_or("i64.add128 a_lo")?;
            let lo = b.emit_i64_bin(IntBinOp::Add, a_lo, b_lo);
            let carry32 = b.emit_i64_cmp(CmpOp::LtU, lo, a_lo);
            let carry64 = if let Some(c) = b.as_i32(carry32) {
                b.const_i64(i64::from(c as u32))
            } else {
                b.emit(Ty::I64, Op::I64ExtendI32U(carry32))
            };
            let hi0 = b.emit_i64_bin(IntBinOp::Add, a_hi, b_hi);
            let hi = b.emit_i64_bin(IntBinOp::Add, hi0, carry64);
            stack.push(lo);
            stack.push(hi);
        }
        0xfc14 => {
            // i64.sub128(a_lo, a_hi, b_lo, b_hi) -> (lo, hi)
            let b_hi = stack.pop().ok_or("i64.sub128 b_hi")?;
            let b_lo = stack.pop().ok_or("i64.sub128 b_lo")?;
            let a_hi = stack.pop().ok_or("i64.sub128 a_hi")?;
            let a_lo = stack.pop().ok_or("i64.sub128 a_lo")?;
            let lo = b.emit_i64_bin(IntBinOp::Sub, a_lo, b_lo);
            let borrow32 = b.emit_i64_cmp(CmpOp::LtU, a_lo, b_lo);
            let borrow64 = if let Some(c) = b.as_i32(borrow32) {
                b.const_i64(i64::from(c as u32))
            } else {
                b.emit(Ty::I64, Op::I64ExtendI32U(borrow32))
            };
            let hi0 = b.emit_i64_bin(IntBinOp::Sub, a_hi, b_hi);
            let hi = b.emit_i64_bin(IntBinOp::Sub, hi0, borrow64);
            stack.push(lo);
            stack.push(hi);
        }
        0xfc15 | 0xfc16 => {
            // i64.mul_wide_s / i64.mul_wide_u(a, b) -> (lo, hi)
            let rhs = stack.pop().ok_or("i64.mul_wide rhs")?;
            let lhs = stack.pop().ok_or("i64.mul_wide lhs")?;
            let lo = b.emit_i64_bin(IntBinOp::Mul, lhs, rhs);
            let hi_op = if op == 0xfc15 {
                IntBinOp::MulHiS
            } else {
                IntBinOp::MulHiU
            };
            let hi = b.emit_i64_bin(hi_op, lhs, rhs);
            stack.push(lo);
            stack.push(hi);
        }
        // Numeric ops:
        0x45 => {
            let a = stack.pop().ok_or("i32.eqz")?;
            let r = if let Some(c) = b.as_i32(a) {
                b.const_i32(i32::from(c == 0))
            } else {
                b.emit(Ty::I32, Op::I32Eqz(a))
            };
            stack.push(r);
        }
        0x46..=0x4f => {
            let bv = stack.pop().ok_or("i32 cmp b")?;
            let av = stack.pop().ok_or("i32 cmp a")?;
            let cmp = match op {
                0x46 => CmpOp::Eq,
                0x47 => CmpOp::Ne,
                0x48 => CmpOp::LtS,
                0x49 => CmpOp::LtU,
                0x4a => CmpOp::GtS,
                0x4b => CmpOp::GtU,
                0x4c => CmpOp::LeS,
                0x4d => CmpOp::LeU,
                0x4e => CmpOp::GeS,
                _ => CmpOp::GeU,
            };
            let r = b.emit_i32_cmp(cmp, av, bv);
            stack.push(r);
        }
        0x50 => {
            let a = stack.pop().ok_or("i64.eqz")?;
            let r = if let Some(c) = b.as_i64(a) {
                b.const_i32(i32::from(c == 0))
            } else {
                b.emit(Ty::I32, Op::I64Eqz(a))
            };
            stack.push(r);
        }
        0x51..=0x5a => {
            let bv = stack.pop().ok_or("i64 cmp b")?;
            let av = stack.pop().ok_or("i64 cmp a")?;
            let cmp = match op {
                0x51 => CmpOp::Eq,
                0x52 => CmpOp::Ne,
                0x53 => CmpOp::LtS,
                0x54 => CmpOp::LtU,
                0x55 => CmpOp::GtS,
                0x56 => CmpOp::GtU,
                0x57 => CmpOp::LeS,
                0x58 => CmpOp::LeU,
                0x59 => CmpOp::GeS,
                _ => CmpOp::GeU,
            };
            let r = b.emit_i64_cmp(cmp, av, bv);
            stack.push(r);
        }
        0x5b..=0x60 => {
            let bv = stack.pop().ok_or("f32 cmp b")?;
            let av = stack.pop().ok_or("f32 cmp a")?;
            let cmp = match op {
                0x5b => CmpOp::Eq,
                0x5c => CmpOp::Ne,
                0x5d => CmpOp::LtS,
                0x5e => CmpOp::GtS,
                0x5f => CmpOp::LeS,
                _ => CmpOp::GeS,
            };
            let r = b.emit(Ty::I32, Op::F32Cmp(cmp, av, bv));
            stack.push(r);
        }
        0x61..=0x66 => {
            let bv = stack.pop().ok_or("f64 cmp b")?;
            let av = stack.pop().ok_or("f64 cmp a")?;
            let cmp = match op {
                0x61 => CmpOp::Eq,
                0x62 => CmpOp::Ne,
                0x63 => CmpOp::LtS,
                0x64 => CmpOp::GtS,
                0x65 => CmpOp::LeS,
                _ => CmpOp::GeS,
            };
            let r = b.emit(Ty::I32, Op::F64Cmp(cmp, av, bv));
            stack.push(r);
        }
        0x67..=0x69 => {
            let a = stack.pop().ok_or("i32 bit unop")?;
            let r = match op {
                0x67 => b.emit(Ty::I32, Op::I32Clz(a)),
                0x68 => b.emit(Ty::I32, Op::I32Ctz(a)),
                _ => b.emit(Ty::I32, Op::I32Popcnt(a)),
            };
            stack.push(r);
        }
        0x6a..=0x78 => {
            let bv = stack.pop().ok_or("i32 bin b")?;
            let av = stack.pop().ok_or("i32 bin a")?;
            let bop = match op {
                0x6a => IntBinOp::Add,
                0x6b => IntBinOp::Sub,
                0x6c => IntBinOp::Mul,
                0x6d => IntBinOp::DivS,
                0x6e => IntBinOp::DivU,
                0x6f => IntBinOp::RemS,
                0x70 => IntBinOp::RemU,
                0x71 => IntBinOp::And,
                0x72 => IntBinOp::Or,
                0x73 => IntBinOp::Xor,
                0x74 => IntBinOp::Shl,
                0x75 => IntBinOp::ShrS,
                0x76 => IntBinOp::ShrU,
                0x77 => IntBinOp::Rotl,
                _ => IntBinOp::Rotr,
            };
            let r = b.emit_i32_bin(bop, av, bv);
            stack.push(r);
        }
        0x79..=0x7b => {
            let a = stack.pop().ok_or("i64 bit unop")?;
            let r = match op {
                0x79 => b.emit(Ty::I64, Op::I64Clz(a)),
                0x7a => b.emit(Ty::I64, Op::I64Ctz(a)),
                _ => b.emit(Ty::I64, Op::I64Popcnt(a)),
            };
            stack.push(r);
        }
        0x7c..=0x8a => {
            let bv = stack.pop().ok_or("i64 bin b")?;
            let av = stack.pop().ok_or("i64 bin a")?;
            let bop = match op {
                0x7c => IntBinOp::Add,
                0x7d => IntBinOp::Sub,
                0x7e => IntBinOp::Mul,
                0x7f => IntBinOp::DivS,
                0x80 => IntBinOp::DivU,
                0x81 => IntBinOp::RemS,
                0x82 => IntBinOp::RemU,
                0x83 => IntBinOp::And,
                0x84 => IntBinOp::Or,
                0x85 => IntBinOp::Xor,
                0x86 => IntBinOp::Shl,
                0x87 => IntBinOp::ShrS,
                0x88 => IntBinOp::ShrU,
                0x89 => IntBinOp::Rotl,
                _ => IntBinOp::Rotr,
            };
            let r = b.emit_i64_bin(bop, av, bv);
            stack.push(r);
        }
        0x8b..=0x91 => {
            let a = stack.pop().ok_or("f32 unop")?;
            let uop = match op {
                0x8b => FloatUnOp::Abs,
                0x8c => FloatUnOp::Neg,
                0x8d => FloatUnOp::Ceil,
                0x8e => FloatUnOp::Floor,
                0x8f => FloatUnOp::Trunc,
                0x90 => FloatUnOp::Nearest,
                _ => FloatUnOp::Sqrt,
            };
            let r = b.emit(Ty::F32, Op::F32Un(uop, a));
            stack.push(r);
        }
        0x92..=0x98 => {
            let bv = stack.pop().ok_or("f32 bin b")?;
            let av = stack.pop().ok_or("f32 bin a")?;
            let bop = match op {
                0x92 => FloatBinOp::Add,
                0x93 => FloatBinOp::Sub,
                0x94 => FloatBinOp::Mul,
                0x95 => FloatBinOp::Div,
                0x96 => FloatBinOp::Min,
                0x97 => FloatBinOp::Max,
                _ => FloatBinOp::Copysign,
            };
            let r = b.emit(Ty::F32, Op::F32Bin(bop, av, bv));
            stack.push(r);
        }
        0x99..=0x9f => {
            let a = stack.pop().ok_or("f64 unop")?;
            let uop = match op {
                0x99 => FloatUnOp::Abs,
                0x9a => FloatUnOp::Neg,
                0x9b => FloatUnOp::Ceil,
                0x9c => FloatUnOp::Floor,
                0x9d => FloatUnOp::Trunc,
                0x9e => FloatUnOp::Nearest,
                _ => FloatUnOp::Sqrt,
            };
            let r = b.emit(Ty::F64, Op::F64Un(uop, a));
            stack.push(r);
        }
        0xa0..=0xa6 => {
            let bv = stack.pop().ok_or("f64 bin b")?;
            let av = stack.pop().ok_or("f64 bin a")?;
            let bop = match op {
                0xa0 => FloatBinOp::Add,
                0xa1 => FloatBinOp::Sub,
                0xa2 => FloatBinOp::Mul,
                0xa3 => FloatBinOp::Div,
                0xa4 => FloatBinOp::Min,
                0xa5 => FloatBinOp::Max,
                _ => FloatBinOp::Copysign,
            };
            let r = b.emit(Ty::F64, Op::F64Bin(bop, av, bv));
            stack.push(r);
        }
        0xa7 => {
            let a = stack.pop().ok_or("i32.wrap")?;
            let r = if let Some(c) = b.as_i64(a) {
                b.const_i32(c as i32)
            } else {
                b.emit(Ty::I32, Op::I32WrapI64(a))
            };
            stack.push(r);
        }
        0xa8..=0xab | 0xae..=0xb1 | 0xfc00..=0xfc07 => {
            let a = stack.pop().ok_or("trunc")?;
            let top = match op {
                0xa8 => TruncOp::I32F32S,
                0xa9 => TruncOp::I32F32U,
                0xaa => TruncOp::I32F64S,
                0xab => TruncOp::I32F64U,
                0xae => TruncOp::I64F32S,
                0xaf => TruncOp::I64F32U,
                0xb0 => TruncOp::I64F64S,
                0xb1 => TruncOp::I64F64U,
                0xfc00 => TruncOp::I32F32SatS,
                0xfc01 => TruncOp::I32F32SatU,
                0xfc02 => TruncOp::I32F64SatS,
                0xfc03 => TruncOp::I32F64SatU,
                0xfc04 => TruncOp::I64F32SatS,
                0xfc05 => TruncOp::I64F32SatU,
                0xfc06 => TruncOp::I64F64SatS,
                _ => TruncOp::I64F64SatU,
            };
            let r = b.emit(top.result_ty(), Op::Trunc(top, a));
            stack.push(r);
        }
        0xac => {
            let a = stack.pop().ok_or("i64.extend_i32_s")?;
            let r = if let Some(c) = b.as_i32(a) {
                b.const_i64(c as i64)
            } else {
                b.emit(Ty::I64, Op::I64ExtendI32S(a))
            };
            stack.push(r);
        }
        0xad => {
            let a = stack.pop().ok_or("i64.extend_i32_u")?;
            let r = if let Some(c) = b.as_i32(a) {
                b.const_i64(c as u32 as i64)
            } else {
                b.emit(Ty::I64, Op::I64ExtendI32U(a))
            };
            stack.push(r);
        }
        0xb2 => {
            let a = stack.pop().ok_or("f32.convert_i32_s")?;
            let r = b.emit(Ty::F32, Op::F32ConvertI32S(a));
            stack.push(r);
        }
        0xb3 => {
            let a = stack.pop().ok_or("f32.convert_i32_u")?;
            let r = b.emit(Ty::F32, Op::F32ConvertI32U(a));
            stack.push(r);
        }
        0xb4 => {
            let a = stack.pop().ok_or("f32.convert_i64_s")?;
            let r = b.emit(Ty::F32, Op::F32ConvertI64S(a));
            stack.push(r);
        }
        0xb5 => {
            let a = stack.pop().ok_or("f32.convert_i64_u")?;
            let r = b.emit(Ty::F32, Op::F32ConvertI64U(a));
            stack.push(r);
        }
        0xb6 => {
            let a = stack.pop().ok_or("f32.demote_f64")?;
            let r = b.emit(Ty::F32, Op::F32DemoteF64(a));
            stack.push(r);
        }
        0xb7 => {
            let a = stack.pop().ok_or("f64.convert_i32_s")?;
            let r = b.emit(Ty::F64, Op::F64ConvertI32S(a));
            stack.push(r);
        }
        0xb8 => {
            let a = stack.pop().ok_or("f64.convert_i32_u")?;
            let r = b.emit(Ty::F64, Op::F64ConvertI32U(a));
            stack.push(r);
        }
        0xb9 => {
            let a = stack.pop().ok_or("f64.convert_i64_s")?;
            let r = b.emit(Ty::F64, Op::F64ConvertI64S(a));
            stack.push(r);
        }
        0xba => {
            let a = stack.pop().ok_or("f64.convert_i64_u")?;
            let r = b.emit(Ty::F64, Op::F64ConvertI64U(a));
            stack.push(r);
        }
        0xbb => {
            let a = stack.pop().ok_or("f64.promote_f32")?;
            let r = b.emit(Ty::F64, Op::F64PromoteF32(a));
            stack.push(r);
        }
        0xbc => {
            let a = stack.pop().ok_or("i32.reinterpret_f32")?;
            let r = b.emit(Ty::I32, Op::I32ReinterpretF32(a));
            stack.push(r);
        }
        0xbd => {
            let a = stack.pop().ok_or("i64.reinterpret_f64")?;
            let r = b.emit(Ty::I64, Op::I64ReinterpretF64(a));
            stack.push(r);
        }
        0xbe => {
            let a = stack.pop().ok_or("f32.reinterpret_i32")?;
            let r = b.emit(Ty::F32, Op::F32ReinterpretI32(a));
            stack.push(r);
        }
        0xbf => {
            let a = stack.pop().ok_or("f64.reinterpret_i64")?;
            let r = b.emit(Ty::F64, Op::F64ReinterpretI64(a));
            stack.push(r);
        }
        0xc0 => {
            let a = stack.pop().ok_or("i32.extend8_s")?;
            let r = b.emit(Ty::I32, Op::I32Extend8S(a));
            stack.push(r);
        }
        0xc1 => {
            let a = stack.pop().ok_or("i32.extend16_s")?;
            let r = b.emit(Ty::I32, Op::I32Extend16S(a));
            stack.push(r);
        }
        0xc2 => {
            let a = stack.pop().ok_or("i64.extend8_s")?;
            let r = b.emit(Ty::I64, Op::I64Extend8S(a));
            stack.push(r);
        }
        0xc3 => {
            let a = stack.pop().ok_or("i64.extend16_s")?;
            let r = b.emit(Ty::I64, Op::I64Extend16S(a));
            stack.push(r);
        }
        0xc4 => {
            let a = stack.pop().ok_or("i64.extend32_s")?;
            let r = b.emit(Ty::I64, Op::I64Extend32S(a));
            stack.push(r);
        }
        _ => unreachable!(),
    }
    Ok(())
}
