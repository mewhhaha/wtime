//! C types, constant expressions, and internal function signatures.

use super::Res;
use crate::codegen::{CI_TABLE_MAX_SPAN, CI_TABLE_MIN_TARGETS, ConstVal, Module};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use wtime_types::ValType;
use wtime_validate::{Immediate, Instruction};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CRetAbi {
    Void,
    I32,
    I64,
    F32,
    F64,
    U64,
    V128,
    Pair32(ValType, ValType),
    Multi(usize),
}

pub(super) fn c_type(t: ValType) -> Res<&'static str> {
    Ok(match t {
        ValType::I32 => "int32_t",
        ValType::I64 => "int64_t",
        ValType::F32 => "float",
        ValType::F64 => "double",
        ValType::V128 => "wt_v128",
        ValType::Ref(_) => "uint64_t",
    })
}

pub(super) fn c_ty_tag(t: ValType) -> &'static str {
    match t {
        ValType::I32 => "i32",
        ValType::I64 => "i64",
        ValType::F32 => "f32",
        ValType::F64 => "f64",
        ValType::V128 => "v128",
        ValType::Ref(_) => "u64",
    }
}

pub(super) fn c_zero(t: ValType) -> Res<&'static str> {
    Ok(match t {
        ValType::I32 => "0",
        ValType::I64 => "0LL",
        ValType::F32 => "0.0f",
        ValType::F64 => "0.0",
        ValType::V128 => "((wt_v128)0)",
        ValType::Ref(_) => "0ULL",
    })
}

pub(super) fn c_i32_lit(v: i32) -> String {
    if v == i32::MIN {
        "((int32_t)0x80000000u)".into()
    } else {
        format!("({v})")
    }
}

pub(super) fn c_i64_lit(v: i64) -> String {
    if v == i64::MIN {
        "((int64_t)0x8000000000000000ULL)".into()
    } else {
        format!("({v}LL)")
    }
}

pub(super) fn c_const_val(c: ConstVal) -> String {
    match c {
        ConstVal::I32(v) => c_i32_lit(v),
        ConstVal::I64(v) => c_i64_lit(v),
        ConstVal::F32(bits) => format!("wt_f32_bits({bits:#x}u)"),
        ConstVal::F64(bits) => format!("wt_f64_bits({bits:#x}ULL)"),
    }
}

pub(super) fn c_constant(
    expression: &[Instruction],
    globals: usize,
    prefix: &str,
    consts: &[Option<ConstVal>],
) -> Res<String> {
    let mut stack: Vec<String> = Vec::new();
    for i in expression {
        let value = match (i.opcode, &i.immediate) {
            (0x0b, _) => break,
            (0x41, Immediate::I32(v)) => c_i32_lit(*v),
            (0x42, Immediate::I64(v)) => c_i64_lit(*v),
            (0x43, Immediate::F32(v)) => format!("wt_f32_bits({v:#x}u)"),
            (0x44, Immediate::F64(v)) => format!("wt_f64_bits({v:#x}ULL)"),
            (0xd0, _) => "0ULL".to_string(),
            (0x23, Immediate::Index(g)) if (*g as usize) < globals => {
                if let Some(c) = consts.get(*g as usize).and_then(|c| *c) {
                    c_const_val(c)
                } else {
                    format!("{prefix}g{g}")
                }
            }
            (0x23, _) => return Err("global.get of a later global".into()),
            (0x6a, _) => {
                let (Some(b), Some(a)) = (stack.pop(), stack.pop()) else {
                    return Err("const expr underflow".into());
                };
                format!("wt_i32_add({a}, {b})")
            }
            (0x6b, _) => {
                let (Some(b), Some(a)) = (stack.pop(), stack.pop()) else {
                    return Err("const expr underflow".into());
                };
                format!("wt_i32_sub({a}, {b})")
            }
            (0x6c, _) => {
                let (Some(b), Some(a)) = (stack.pop(), stack.pop()) else {
                    return Err("const expr underflow".into());
                };
                format!("wt_i32_mul({a}, {b})")
            }
            (0x7c, _) => {
                let (Some(b), Some(a)) = (stack.pop(), stack.pop()) else {
                    return Err("const expr underflow".into());
                };
                format!("wt_i64_add({a}, {b})")
            }
            (0x7d, _) => {
                let (Some(b), Some(a)) = (stack.pop(), stack.pop()) else {
                    return Err("const expr underflow".into());
                };
                format!("wt_i64_sub({a}, {b})")
            }
            (0x7e, _) => {
                let (Some(b), Some(a)) = (stack.pop(), stack.pop()) else {
                    return Err("const expr underflow".into());
                };
                format!("wt_i64_mul({a}, {b})")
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

fn val_type_key(t: ValType) -> u8 {
    match t {
        ValType::I32 => 1,
        ValType::I64 => 2,
        ValType::F32 => 3,
        ValType::F64 => 4,
        ValType::V128 => 5,
        ValType::Ref(_) => 6,
    }
}

pub(super) struct MultiRets {
    map: BTreeMap<Vec<u8>, usize>,
    pub(super) list: Vec<Vec<ValType>>,
}

impl MultiRets {
    pub(super) fn new() -> Self {
        Self {
            map: BTreeMap::new(),
            list: Vec::new(),
        }
    }

    pub(super) fn abi_for(&mut self, results: &[ValType]) -> CRetAbi {
        match results {
            [] => CRetAbi::Void,
            [ValType::I32] => CRetAbi::I32,
            [ValType::I64] => CRetAbi::I64,
            [ValType::F32] => CRetAbi::F32,
            [ValType::F64] => CRetAbi::F64,
            [ValType::Ref(_)] => CRetAbi::U64,
            [ValType::V128] => CRetAbi::V128,
            [
                a @ (ValType::I32 | ValType::F32),
                b @ (ValType::I32 | ValType::F32),
            ] => CRetAbi::Pair32(*a, *b),
            ts => {
                let key: Vec<u8> = ts.iter().map(|&t| val_type_key(t)).collect();
                if let Some(&id) = self.map.get(&key) {
                    CRetAbi::Multi(id)
                } else {
                    let id = self.list.len();
                    self.list.push(ts.to_vec());
                    self.map.insert(key, id);
                    CRetAbi::Multi(id)
                }
            }
        }
    }

    pub(super) fn lookup(&self, results: &[ValType]) -> CRetAbi {
        match results {
            [] => CRetAbi::Void,
            [ValType::I32] => CRetAbi::I32,
            [ValType::I64] => CRetAbi::I64,
            [ValType::F32] => CRetAbi::F32,
            [ValType::F64] => CRetAbi::F64,
            [ValType::Ref(_)] => CRetAbi::U64,
            [ValType::V128] => CRetAbi::V128,
            [
                a @ (ValType::I32 | ValType::F32),
                b @ (ValType::I32 | ValType::F32),
            ] => CRetAbi::Pair32(*a, *b),
            ts => {
                let key: Vec<u8> = ts.iter().map(|&t| val_type_key(t)).collect();
                CRetAbi::Multi(self.map[&key])
            }
        }
    }
}

pub(super) fn c_ret_type(abi: &CRetAbi) -> String {
    match abi {
        CRetAbi::Void => "uint8_t".into(),
        CRetAbi::I32 => "R_i32".into(),
        CRetAbi::I64 => "R_i64".into(),
        CRetAbi::F32 => "R_f32".into(),
        CRetAbi::F64 => "R_f64".into(),
        CRetAbi::U64 | CRetAbi::Pair32(_, _) => "R_u64".into(),
        CRetAbi::V128 => "R_v128".into(),
        CRetAbi::Multi(id) => format!("R_m{id}"),
    }
}

pub(super) fn c_ret_trap(abi: &CRetAbi, trap_expr: &str) -> String {
    match abi {
        CRetAbi::Void => format!("(uint8_t)({trap_expr})"),
        CRetAbi::I32 => format!("(R_i32){{0, (uint64_t)({trap_expr})}}"),
        CRetAbi::I64 => format!("(R_i64){{0, (uint64_t)({trap_expr})}}"),
        CRetAbi::F32 => format!("(R_f32){{0.0f, (uint64_t)({trap_expr})}}"),
        CRetAbi::F64 => format!("(R_f64){{0.0, (uint64_t)({trap_expr})}}"),
        CRetAbi::U64 | CRetAbi::Pair32(_, _) => format!("(R_u64){{0, (uint64_t)({trap_expr})}}"),
        CRetAbi::V128 => format!("(R_v128){{0, (uint8_t)({trap_expr})}}"),
        CRetAbi::Multi(id) => format!("(R_m{id}){{.trap = (uint8_t)({trap_expr})}}"),
    }
}

fn c_pack_u32(t: ValType, expr: &str) -> String {
    if t == ValType::F32 {
        format!("(uint64_t)wt_f32_to_bits({expr})")
    } else {
        format!("(uint64_t)(uint32_t)({expr})")
    }
}

pub(super) fn c_unpack_u32(t: ValType, expr: &str) -> String {
    if t == ValType::F32 {
        format!("wt_f32_bits((uint32_t)({expr}))")
    } else {
        format!("(int32_t)(uint32_t)({expr})")
    }
}

pub(super) fn c_ret_ok(abi: &CRetAbi, values: &[String]) -> String {
    match abi {
        CRetAbi::Void => "0".into(),
        CRetAbi::I32 => format!("(R_i32){{{}, 0}}", values[0]),
        CRetAbi::I64 => format!("(R_i64){{{}, 0}}", values[0]),
        CRetAbi::F32 => format!("(R_f32){{{}, 0}}", values[0]),
        CRetAbi::F64 => format!("(R_f64){{{}, 0}}", values[0]),
        CRetAbi::U64 => format!("(R_u64){{{}, 0}}", values[0]),
        CRetAbi::V128 => format!("(R_v128){{{}, 0}}", values[0]),
        CRetAbi::Pair32(a, b) => {
            let lo = c_pack_u32(*a, &values[0]);
            let hi = c_pack_u32(*b, &values[1]);
            format!("(R_u64){{({lo}) | (({hi}) << 32), 0}}")
        }
        CRetAbi::Multi(id) => {
            let mut fields = String::new();
            for (k, v) in values.iter().enumerate() {
                write!(fields, ".r{k} = {v}, ").unwrap();
            }
            format!("(R_m{id}){{{fields}.trap = 0}}")
        }
    }
}

pub(super) fn ci_uses_table(module: &Module, ci_id: usize) -> bool {
    let targets = &module.ci_targets[ci_id];
    targets.len() >= CI_TABLE_MIN_TARGETS && {
        let span = (targets.last().unwrap().0 - targets[0].0) as usize + 1;
        span <= CI_TABLE_MAX_SPAN
    }
}

pub(super) fn c_fn_params(module: &Module, f: usize, named: bool) -> Res<String> {
    let ty = &module.types[f];
    let mut parts = vec![
        if named {
            "Ctx *restrict ctx".to_string()
        } else {
            "Ctx *restrict".to_string()
        },
        if named {
            "uint8_t *restrict mb".to_string()
        } else {
            "uint8_t *restrict".to_string()
        },
    ];
    for g in module.fn_reg_globals(f) {
        let rt = c_type(module.globals[g as usize].0)?;
        if named {
            parts.push(format!("{rt} gv{g}"));
        } else {
            parts.push(rt.to_string());
        }
    }
    for (i, t) in ty.params.iter().enumerate() {
        let rt = c_type(*t)?;
        if named {
            parts.push(format!("{rt} l{i}"));
        } else {
            parts.push(rt.to_string());
        }
    }
    Ok(parts.join(", "))
}

pub(super) fn c_fn_call_args(module: &Module, f: usize) -> String {
    let ty = &module.types[f];
    let mut parts = vec!["ctx".to_string(), "mb".to_string()];
    for g in module.fn_reg_globals(f) {
        parts.push(format!("gv{g}"));
    }
    for i in 0..ty.params.len() {
        parts.push(format!("l{i}"));
    }
    parts.join(", ")
}

pub(super) fn c_ci_params(module: &Module, ci_id: usize, named: bool) -> Res<String> {
    let (_, ti) = module.ci_sigs[ci_id];
    let ty = &module.module_types[ti as usize];
    let mut parts = vec![
        if named {
            "Ctx *restrict ctx".to_string()
        } else {
            "Ctx *restrict".to_string()
        },
        if named {
            "uint8_t *restrict mb".to_string()
        } else {
            "uint8_t *restrict".to_string()
        },
    ];
    for &g in &module.ci_reg_globals[ci_id] {
        let rt = c_type(module.globals[g as usize].0)?;
        if named {
            parts.push(format!("{rt} gv{g}"));
        } else {
            parts.push(rt.to_string());
        }
    }
    if named {
        parts.push("int32_t idx".to_string());
    } else {
        parts.push("int32_t".to_string());
    }
    for (i, t) in ty.params.iter().enumerate() {
        let rt = c_type(*t)?;
        if named {
            parts.push(format!("{rt} p{i}"));
        } else {
            parts.push(rt.to_string());
        }
    }
    Ok(parts.join(", "))
}

pub(super) fn c_import_params(module: &Module, k: usize, named: bool) -> Res<String> {
    let ty = &module.types[k];
    let mut parts = vec![
        if named {
            "Ctx *ctx".to_string()
        } else {
            "Ctx *".to_string()
        },
        if named {
            "uint8_t *mb".to_string()
        } else {
            "uint8_t *".to_string()
        },
    ];
    for (i, t) in ty.params.iter().enumerate() {
        let rt = c_type(*t)?;
        if named {
            parts.push(format!("{rt} p{i}"));
        } else {
            parts.push(rt.to_string());
        }
    }
    Ok(parts.join(", "))
}

pub(super) fn c_escape_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for b in s.bytes() {
        match b {
            b'\\' => out.push_str("\\\\"),
            b'"' => out.push_str("\\\""),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            // Escape `?` to prevent C99 trigraph sequences (`??=`, `??/`, etc.).
            b'?' => out.push_str("\\?"),
            0x20..=0x7e => out.push(b as char),
            // Fixed 3-digit octal consumes at most 3 octal digits in C99 (unlike greedy `\xHH`).
            _ => write!(out, "\\{b:03o}").unwrap(),
        }
    }
    out.push('"');
    out
}
