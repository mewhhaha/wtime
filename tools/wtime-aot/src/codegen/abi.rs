//! Rust value types, constant expressions, and internal return conventions.

use super::Res;
use wtime_types::ValType;
use wtime_validate::{Immediate, Instruction};

pub(super) fn rust_type(t: ValType) -> Res<&'static str> {
    Ok(match t {
        ValType::I32 => "i32",
        ValType::I64 => "i64",
        ValType::F32 => "f32",
        ValType::F64 => "f64",
        ValType::V128 => "u128",
        ValType::Ref(_) => "u64",
    })
}

pub(super) fn zero(t: ValType) -> Res<&'static str> {
    Ok(match t {
        ValType::I32 => "0i32",
        ValType::I64 => "0i64",
        ValType::F32 => "0f32",
        ValType::F64 => "0f64",
        ValType::V128 => "0u128",
        ValType::Ref(_) => "0u64",
    })
}

/// The Rust type of a function's results: (), T or a tuple.
pub(super) fn result_type(results: &[ValType]) -> Res<String> {
    Ok(match results {
        [] => "()".into(),
        [t] => rust_type(*t)?.into(),
        ts => format!(
            "({})",
            ts.iter()
                .map(|t| rust_type(*t))
                .collect::<Res<Vec<_>>>()?
                .join(", ")
        ),
    })
}

/// `Ok(...)` of values as a function returns them.
fn ok_values(values: &[String]) -> String {
    match values {
        [] => "Ok(())".into(),
        [v] => format!("Ok({v})"),
        vs => format!("Ok(({}))", vs.join(", ")),
    }
}

/// Native Rust return ABI for generated Wasm functions.
/// Using `Option<Trap>` / `(T, Option<Trap>)` puts the payload and the 1-byte
/// trap tag in two separate registers (`ScalarPair`), avoiding `Result<i32, Trap>`'s
/// 64-bit packed bit-mangling and `Result<(i32, i32), Trap>`'s `sret` stack spills.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RetAbi {
    Void,
    Scalar(ValType),
    Pair32(ValType, ValType),
    Result,
}

pub(super) fn ret_abi(results: &[ValType]) -> RetAbi {
    match results {
        [] => RetAbi::Void,
        // `Result<i32, Trap>` packs `(val << 32) | tag` into one 64-bit register
        // (1 register clobbered instead of 2, and `shr $32` gives LLVM known-zero
        // upper 32 bits for loop-idiom/popcnt passes). `f32`/`i64`/`f64`/`ref`
        // use `ScalarPair` (`XMM0`/`RAX` + `DL`), and 2x32-bit pairs use `Pair32`
        // (`RAX` + `DL`) to avoid `Result<(i32, i32), Trap>`'s `sret` stack spill.
        [t @ (ValType::I64 | ValType::F32 | ValType::F64 | ValType::Ref(_))] => RetAbi::Scalar(*t),
        [
            a @ (ValType::I32 | ValType::F32),
            b @ (ValType::I32 | ValType::F32),
        ] => RetAbi::Pair32(*a, *b),
        _ => RetAbi::Result,
    }
}

pub(super) fn fn_return_type(results: &[ValType]) -> Res<String> {
    Ok(match ret_abi(results) {
        RetAbi::Void => "Option<Trap>".into(),
        RetAbi::Scalar(t) => format!("({}, Option<Trap>)", rust_type(t)?),
        RetAbi::Pair32(_, _) => "(u64, Option<Trap>)".into(),
        RetAbi::Result => format!("R<{}>", result_type(results)?),
    })
}

pub(super) fn ret_err_expr(abi: RetAbi, err: &str) -> Res<String> {
    Ok(match abi {
        RetAbi::Void => format!("cold_trap({err})"),
        RetAbi::Scalar(t) => format!("({}, cold_trap({err}))", zero(t)?),
        RetAbi::Pair32(_, _) => format!("(0u64, cold_trap({err}))"),
        RetAbi::Result => format!("Err({err})"),
    })
}

pub(super) fn try_suffix(abi: RetAbi) -> Res<String> {
    Ok(match abi {
        RetAbi::Void => ", void".into(),
        RetAbi::Scalar(t) => format!(", {}", zero(t)?),
        RetAbi::Pair32(_, _) => ", 0u64".into(),
        RetAbi::Result => String::new(),
    })
}

fn pack_u32_lane(t: ValType, expr: &str) -> String {
    if t == ValType::F32 {
        format!("({expr}).to_bits() as u64")
    } else {
        format!("({expr}) as u32 as u64")
    }
}

pub(super) fn unpack_u32_lane(t: ValType, expr: &str) -> String {
    if t == ValType::F32 {
        format!("f32::from_bits({expr})")
    } else {
        format!("({expr}) as i32")
    }
}

pub(super) fn ok_return_expr(abi: RetAbi, values: &[String]) -> String {
    match abi {
        RetAbi::Void => "None".into(),
        RetAbi::Scalar(_) => format!("({}, None)", values[0]),
        RetAbi::Pair32(a, b) => {
            let lo = pack_u32_lane(a, &values[0]);
            let hi = pack_u32_lane(b, &values[1]);
            format!("((({lo}) | (({hi}) << 32)), None)")
        }
        RetAbi::Result => ok_values(values),
    }
}

/// Converts a `Result<T, Trap>` expression into `RetAbi` (used by `call_indirect`
/// wrappers around host imports).
pub(super) fn result_to_ret_abi(results: &[ValType], expr: &str) -> Res<String> {
    Ok(match ret_abi(results) {
        RetAbi::Void => format!("match {expr} {{ Ok(()) => None, Err(t) => cold_trap(t) }}"),
        RetAbi::Scalar(t) => format!(
            "match {expr} {{ Ok(v) => (v, None), Err(t) => ({}, cold_trap(t)) }}",
            zero(t)?
        ),
        RetAbi::Pair32(a, b) => {
            let lo = pack_u32_lane(a, "v0");
            let hi = pack_u32_lane(b, "v1");
            format!(
                "match {expr} {{ Ok((v0, v1)) => ((({lo}) | (({hi}) << 32)), None), Err(t) => (0u64, cold_trap(t)) }}"
            )
        }
        RetAbi::Result => expr.to_string(),
    })
}

/// Compile-time constant value of an effectively immutable global.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConstVal {
    I32(i32),
    I64(i64),
    F32(u32),
    F64(u64),
}

impl ConstVal {
    pub(super) fn rust_literal(self) -> String {
        match self {
            ConstVal::I32(v) => format!("({v}i32)"),
            ConstVal::I64(v) => format!("({v}i64)"),
            ConstVal::F32(bits) => format!("f32::from_bits({bits:#x})"),
            ConstVal::F64(bits) => format!("f64::from_bits({bits:#x})"),
        }
    }
}

/// Evaluates a Wasm constant expression if all referenced globals are known constants.
pub(crate) fn eval_constant(
    expression: &[Instruction],
    consts: &[Option<ConstVal>],
) -> Option<ConstVal> {
    let mut stack: Vec<ConstVal> = Vec::new();
    for i in expression {
        let value = match (i.opcode, &i.immediate) {
            (0x0b, _) => break,
            (0x41, Immediate::I32(v)) => ConstVal::I32(*v),
            (0x42, Immediate::I64(v)) => ConstVal::I64(*v),
            (0x43, Immediate::F32(v)) => ConstVal::F32(*v),
            (0x44, Immediate::F64(v)) => ConstVal::F64(*v),
            (0x23, Immediate::Index(g)) => (*consts.get(*g as usize)?)?,
            (op @ (0x6a..=0x6c), _) => {
                let (Some(ConstVal::I32(b)), Some(ConstVal::I32(a))) = (stack.pop(), stack.pop())
                else {
                    return None;
                };
                ConstVal::I32(match op {
                    0x6a => a.wrapping_add(b),
                    0x6b => a.wrapping_sub(b),
                    _ => a.wrapping_mul(b),
                })
            }
            (op @ (0x7c..=0x7e), _) => {
                let (Some(ConstVal::I64(b)), Some(ConstVal::I64(a))) = (stack.pop(), stack.pop())
                else {
                    return None;
                };
                ConstVal::I64(match op {
                    0x7c => a.wrapping_add(b),
                    0x7d => a.wrapping_sub(b),
                    _ => a.wrapping_mul(b),
                })
            }
            _ => return None,
        };
        stack.push(value);
    }
    if stack.len() == 1 { stack.pop() } else { None }
}

/// A constant expression as Rust: numeric constants, global.get and the
/// extended constant operators (wrapping integer add, sub and mul).
/// Earlier globals are referred to by name (`{prefix}g{k}`), or by their
/// evaluated constant literal when effectively immutable.
pub(super) fn constant(
    expression: &[Instruction],
    globals: usize,
    prefix: &str,
    consts: &[Option<ConstVal>],
) -> Res<String> {
    let mut stack: Vec<String> = Vec::new();
    for i in expression {
        let value = match (i.opcode, &i.immediate) {
            (0x0b, _) => break,
            (0x41, Immediate::I32(v)) => format!("({v}i32)"),
            (0x42, Immediate::I64(v)) => format!("({v}i64)"),
            (0x43, Immediate::F32(v)) => format!("f32::from_bits({v:#x})"),
            (0x44, Immediate::F64(v)) => format!("f64::from_bits({v:#x})"),
            (0xd0, _) => "0u64".to_string(),
            (0x23, Immediate::Index(g)) if (*g as usize) < globals => {
                if let Some(c) = consts.get(*g as usize).and_then(|c| *c) {
                    c.rust_literal()
                } else {
                    format!("{prefix}g{g}")
                }
            }
            (0x23, _) => return Err("global.get of a later global".into()),
            (op @ (0x6a..=0x6c | 0x7c..=0x7e), _) => {
                let (Some(b), Some(a)) = (stack.pop(), stack.pop()) else {
                    return Err("constant expression operator without operands".into());
                };
                let method = match op {
                    0x6a | 0x7c => "wrapping_add",
                    0x6b | 0x7d => "wrapping_sub",
                    _ => "wrapping_mul",
                };
                format!("{a}.{method}({b})")
            }
            (op, _) => return Err(format!("unsupported constant instruction {op:#x}")),
        };
        stack.push(value);
    }
    match <[String; 1]>::try_from(stack) {
        Ok([value]) => Ok(value),
        Err(_) => Err("constant expression does not leave one value".into()),
    }
}
