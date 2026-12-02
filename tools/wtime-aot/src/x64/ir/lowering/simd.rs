use super::super::{Op, Res, SimdLaneKind, SimdSplatKind, Ty, Val};
use super::Builder;
use wtime_validate::{Immediate, Instruction};

pub(super) fn lower(
    b: &mut Builder,
    stack: &mut Vec<Val>,
    insn: &Instruction,
    imm_idx: impl Fn() -> Res<u32>,
) -> Res<()> {
    let op = insn.opcode;
    match op {
        0xfd0c => {
            let Immediate::Bytes(ref bytes) = insn.immediate else {
                return Err("v128.const".into());
            };
            let arr: [u8; 16] = bytes.as_ref().try_into().map_err(|_| "v128.const len")?;
            let idx = b.ir.v128_consts.len() as u32;
            b.ir.v128_consts.push(arr);
            let r = b.emit(Ty::V128, Op::ConstV128(idx));
            stack.push(r);
        }
        0xfd0d => {
            let Immediate::Bytes(ref bytes) = insn.immediate else {
                return Err("i8x16.shuffle lanes".into());
            };
            let arr: [u8; 16] = bytes.as_ref().try_into().map_err(|_| "shuffle lanes len")?;
            let bv = stack.pop().ok_or("shuffle b")?;
            let av = stack.pop().ok_or("shuffle a")?;
            let lanes_idx = b.ir.v128_consts.len() as u32;
            b.ir.v128_consts.push(arr);
            let r = b.emit(
                Ty::V128,
                Op::V128Shuffle {
                    a: av,
                    b: bv,
                    lanes_idx,
                },
            );
            stack.push(r);
        }
        0xfd0f..=0xfd14 => {
            let val = stack.pop().ok_or("splat")?;
            let kind = match op {
                0xfd0f => SimdSplatKind::I8x16,
                0xfd10 => SimdSplatKind::I16x8,
                0xfd11 => SimdSplatKind::I32x4,
                0xfd12 => SimdSplatKind::I64x2,
                0xfd13 => SimdSplatKind::F32x4,
                _ => SimdSplatKind::F64x2,
            };
            let r = b.emit(Ty::V128, Op::V128Splat { kind, val });
            stack.push(r);
        }
        0xfd15 | 0xfd16 | 0xfd18 | 0xfd19 | 0xfd1b | 0xfd1d | 0xfd1f | 0xfd21 => {
            let lane = imm_idx()? as u8;
            let v = stack.pop().ok_or("extract_lane")?;
            let kind = match op {
                0xfd15 => SimdLaneKind::I8x16S,
                0xfd16 => SimdLaneKind::I8x16U,
                0xfd18 => SimdLaneKind::I16x8S,
                0xfd19 => SimdLaneKind::I16x8U,
                0xfd1b => SimdLaneKind::I32x4,
                0xfd1d => SimdLaneKind::I64x2,
                0xfd1f => SimdLaneKind::F32x4,
                _ => SimdLaneKind::F64x2,
            };
            let r = b.emit(kind.scalar_ty(), Op::V128ExtractLane { kind, v, lane });
            stack.push(r);
        }
        0xfd17 | 0xfd1a | 0xfd1c | 0xfd1e | 0xfd20 | 0xfd22 => {
            let lane = imm_idx()? as u8;
            let x = stack.pop().ok_or("replace_lane x")?;
            let v = stack.pop().ok_or("replace_lane v")?;
            let kind = match op {
                0xfd17 => SimdLaneKind::I8x16U,
                0xfd1a => SimdLaneKind::I16x8U,
                0xfd1c => SimdLaneKind::I32x4,
                0xfd1e => SimdLaneKind::I64x2,
                0xfd20 => SimdLaneKind::F32x4,
                _ => SimdLaneKind::F64x2,
            };
            let r = b.emit(Ty::V128, Op::V128ReplaceLane { kind, v, x, lane });
            stack.push(r);
        }
        0xfd52 => {
            let c = stack.pop().ok_or("bitselect c")?;
            let bv = stack.pop().ok_or("bitselect b")?;
            let av = stack.pop().ok_or("bitselect a")?;
            let r = b.emit(
                Ty::V128,
                Op::V128Ternary {
                    op,
                    a: av,
                    b: bv,
                    c,
                },
            );
            stack.push(r);
        }
        0xfd53 | 0xfd63 | 0xfd64 | 0xfd83 | 0xfd84 | 0xfda3 | 0xfda4 | 0xfdc3 | 0xfdc4 => {
            let a = stack.pop().ok_or("simd to_i32")?;
            let r = b.emit(Ty::I32, Op::V128ToI32 { op, a });
            stack.push(r);
        }
        0xfd6b..=0xfd6d | 0xfd8b..=0xfd8d | 0xfdab..=0xfdad | 0xfdcb..=0xfdcd => {
            let shift = stack.pop().ok_or("simd shift cnt")?;
            let v = stack.pop().ok_or("simd shift v")?;
            let r = b.emit(Ty::V128, Op::V128Shift { op, v, shift });
            stack.push(r);
        }
        0xfd4d
        | 0xfd5e..=0xfd62
        | 0xfd67..=0xfd6a
        | 0xfd74
        | 0xfd75
        | 0xfd7a
        | 0xfd7c..=0xfd81
        | 0xfd87..=0xfd8a
        | 0xfd94
        | 0xfda0
        | 0xfda1
        | 0xfda7..=0xfdaa
        | 0xfdc0
        | 0xfdc1
        | 0xfdc7..=0xfdca
        | 0xfde0
        | 0xfde1
        | 0xfde3
        | 0xfdec
        | 0xfded
        | 0xfdef
        | 0xfdf8..=0xfdff => {
            let a = stack.pop().ok_or("simd unop")?;
            let r = b.emit(Ty::V128, Op::V128Un { op, a });
            stack.push(r);
        }
        0xfd0e | 0xfd23..=0xfd4c | 0xfd4e..=0xfd51 | 0xfd65..=0xfdff => {
            let bv = stack.pop().ok_or("simd binop b")?;
            let av = stack.pop().ok_or("simd binop a")?;
            let r = b.emit(Ty::V128, Op::V128Bin { op, a: av, b: bv });
            stack.push(r);
        }
        0xfa00..=0xfa13 => {
            // Relaxed SIMD (all 20 opcodes, 100% bit-exact with `wtime-runtime/src/simd.rs`).
            let r = match op {
                0xfa00 => {
                    let bv = stack.pop().ok_or("relaxed_swizzle b")?;
                    let av = stack.pop().ok_or("relaxed_swizzle a")?;
                    b.emit(
                        Ty::V128,
                        Op::V128Bin {
                            op: 0xfd0e,
                            a: av,
                            b: bv,
                        },
                    )
                }
                0xfa01..=0xfa04 => {
                    let av = stack.pop().ok_or("relaxed_trunc a")?;
                    let std_op = match op {
                        0xfa01 => 0xfdf8,
                        0xfa02 => 0xfdf9,
                        0xfa03 => 0xfdfc,
                        _ => 0xfdfd,
                    };
                    b.emit(Ty::V128, Op::V128Un { op: std_op, a: av })
                }
                0xfa05..=0xfa08 => {
                    let cv = stack.pop().ok_or("relaxed_madd c")?;
                    let bv = stack.pop().ok_or("relaxed_madd b")?;
                    let av = stack.pop().ok_or("relaxed_madd a")?;
                    b.emit(
                        Ty::V128,
                        Op::V128Ternary {
                            op,
                            a: av,
                            b: bv,
                            c: cv,
                        },
                    )
                }
                0xfa09..=0xfa0c => {
                    let cv = stack.pop().ok_or("relaxed_laneselect c")?;
                    let bv = stack.pop().ok_or("relaxed_laneselect b")?;
                    let av = stack.pop().ok_or("relaxed_laneselect a")?;
                    b.emit(
                        Ty::V128,
                        Op::V128Ternary {
                            op: 0xfd52,
                            a: av,
                            b: bv,
                            c: cv,
                        },
                    )
                }
                0xfa0d..=0xfa11 => {
                    let bv = stack.pop().ok_or("relaxed binop b")?;
                    let av = stack.pop().ok_or("relaxed binop a")?;
                    let std_op = match op {
                        0xfa0d => 0xfde8,
                        0xfa0e => 0xfde9,
                        0xfa0f => 0xfdf4,
                        0xfa10 => 0xfdf5,
                        _ => 0xfd82,
                    };
                    b.emit(
                        Ty::V128,
                        Op::V128Bin {
                            op: std_op,
                            a: av,
                            b: bv,
                        },
                    )
                }
                0xfa12 => {
                    let bv = stack.pop().ok_or("relaxed_dot b")?;
                    let av = stack.pop().ok_or("relaxed_dot a")?;
                    let a0 = b.emit(
                        Ty::V128,
                        Op::V128Bin {
                            op: 0xfd9c,
                            a: av,
                            b: bv,
                        },
                    );
                    let a1 = b.emit(
                        Ty::V128,
                        Op::V128Bin {
                            op: 0xfd9d,
                            a: av,
                            b: bv,
                        },
                    );
                    let evens_idx = b.ir.v128_consts.len() as u32;
                    b.ir.v128_consts
                        .push([0, 1, 4, 5, 8, 9, 12, 13, 16, 17, 20, 21, 24, 25, 28, 29]);
                    let odds_idx = b.ir.v128_consts.len() as u32;
                    b.ir.v128_consts
                        .push([2, 3, 6, 7, 10, 11, 14, 15, 18, 19, 22, 23, 26, 27, 30, 31]);
                    let evens = b.emit(
                        Ty::V128,
                        Op::V128Shuffle {
                            a: a0,
                            b: a1,
                            lanes_idx: evens_idx,
                        },
                    );
                    let odds = b.emit(
                        Ty::V128,
                        Op::V128Shuffle {
                            a: a0,
                            b: a1,
                            lanes_idx: odds_idx,
                        },
                    );
                    b.emit(
                        Ty::V128,
                        Op::V128Bin {
                            op: 0xfd8e,
                            a: evens,
                            b: odds,
                        },
                    )
                }
                _ => {
                    // 0xfa13: i32x4.relaxed_dot_i8x16_i7x16_add_s
                    let cv = stack.pop().ok_or("relaxed_dot_add c")?;
                    let bv = stack.pop().ok_or("relaxed_dot_add b")?;
                    let av = stack.pop().ok_or("relaxed_dot_add a")?;
                    let a0 = b.emit(
                        Ty::V128,
                        Op::V128Bin {
                            op: 0xfd9c,
                            a: av,
                            b: bv,
                        },
                    );
                    let a1 = b.emit(
                        Ty::V128,
                        Op::V128Bin {
                            op: 0xfd9d,
                            a: av,
                            b: bv,
                        },
                    );
                    let s0 = b.emit(Ty::V128, Op::V128Un { op: 0xfd7e, a: a0 });
                    let s1 = b.emit(Ty::V128, Op::V128Un { op: 0xfd7e, a: a1 });
                    let evens_idx = b.ir.v128_consts.len() as u32;
                    b.ir.v128_consts
                        .push([0, 1, 2, 3, 8, 9, 10, 11, 16, 17, 18, 19, 24, 25, 26, 27]);
                    let odds_idx = b.ir.v128_consts.len() as u32;
                    b.ir.v128_consts
                        .push([4, 5, 6, 7, 12, 13, 14, 15, 20, 21, 22, 23, 28, 29, 30, 31]);
                    let evens = b.emit(
                        Ty::V128,
                        Op::V128Shuffle {
                            a: s0,
                            b: s1,
                            lanes_idx: evens_idx,
                        },
                    );
                    let odds = b.emit(
                        Ty::V128,
                        Op::V128Shuffle {
                            a: s0,
                            b: s1,
                            lanes_idx: odds_idx,
                        },
                    );
                    let dot = b.emit(
                        Ty::V128,
                        Op::V128Bin {
                            op: 0xfdae,
                            a: evens,
                            b: odds,
                        },
                    );
                    b.emit(
                        Ty::V128,
                        Op::V128Bin {
                            op: 0xfdae,
                            a: dot,
                            b: cv,
                        },
                    )
                }
            };
            stack.push(r);
        }
        _ => unreachable!(),
    }
    Ok(())
}
