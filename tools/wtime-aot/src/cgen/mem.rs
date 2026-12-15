//! Linear memory access emission and coalescing of consecutive accesses.

use super::function::CEmitter;
use super::{Res, simd};
use crate::codegen::Module;
use std::fmt::Write as _;
use wtime_types::ValType;
use wtime_validate::{Immediate, Instruction};

/// Minimum consecutive 32-bit constant stores to coalesce into a `memcpy`.
const CONST_STORE_RUN_MIN: usize = 8;
/// Minimum consecutive 32-bit variable stores / loads to coalesce under one bounds check.
const VAR_STORE_RUN_MIN: usize = 4;
const LOAD_RUN_MIN: usize = 4;

/// Coalesces runs of consecutive 32-bit stores (constant or variable values) and
/// runs of consecutive 32-bit loads from the same base local into a single
/// bounds check + branchless body, preserving exact Wasm OOB trap semantics.
pub(super) fn try_emit_coalesced_mem_run(
    e: &mut CEmitter,
    code: &[Instruction],
    pc: usize,
    locals: &[ValType],
    ml_expr: &str,
    cstore_id: &mut usize,
) -> Res<Option<(usize, usize)>> {
    // 1. Constant 32-bit store run (`>= 8` contiguous words) -> `static const` + `memcpy`.
    if let Some((base_local, base_off, words, next_pc)) = match_const_store32_run(code, pc) {
        let count = words.len();
        let bytes = count * 4;
        let go = e.trap_oob_goto();
        let id = *cstore_id;
        *cstore_id += 1;
        e.line("{");
        let mut tbl = format!("  static const uint32_t wt_cs_{id}[{count}] = {{");
        for (k, &w) in words.iter().enumerate() {
            if k % 12 == 0 {
                tbl.push_str("\n    ");
            }
            write!(tbl, "{w:#x}u,").unwrap();
        }
        tbl.push_str("\n  };");
        e.line(&tbl);
        e.line(&format!(
            "  uint64_t wt_ca = (uint64_t)(uint32_t)(l{base_local}) + {base_off}ULL;"
        ));
        e.line(&format!(
            "  if (WT_LIKELY(wt_ca + {bytes}ULL <= (uint64_t)({ml_expr}))) {{"
        ));
        e.line("    WT_SPEC_BARRIER();");
        e.line(&format!("    memcpy(mb + wt_ca, wt_cs_{id}, {bytes}u);"));
        e.line("  } else {");
        e.line(&format!(
            "    for (uint32_t wt_ck = 0; wt_ck < {count}u; wt_ck++) {{"
        ));
        e.line(&format!(
            "      if (WT_UNLIKELY(wt_s32(mb, {ml_expr}, (uint32_t)(l{base_local}), {base_off}u + wt_ck * 4u, wt_cs_{id}[wt_ck]))) {go}"
        ));
        e.line("    }");
        e.line("  }");
        e.line("}");
        return Ok(Some((next_pc, count)));
    }

    // 2. Variable/mixed contiguous 32-bit store run (`>= 4` words) -> 1 bounds check + branchless `wt_s32_u`.
    if let Some((base_local, base_off, vals, next_pc)) = match_var_store32_run(code, pc, locals) {
        let count = vals.len();
        let bytes = count * 4;
        let go = e.trap_oob_goto();
        e.line("{");
        e.line(&format!(
            "  uint64_t wt_ca = (uint64_t)(uint32_t)(l{base_local}) + {base_off}ULL;"
        ));
        e.line("#ifdef WT_GUARD_ACTIVE");
        for (k, expr) in vals.iter().enumerate() {
            e.line(&format!(
                "  *(volatile wt_u32u *)(mb + wt_ca + {}u) = (uint32_t)({expr});",
                k * 4
            ));
        }
        e.line("#else");
        e.line(&format!(
            "  if (WT_LIKELY(wt_ca + {bytes}ULL <= (uint64_t)({ml_expr}))) {{"
        ));
        e.line("    WT_SPEC_BARRIER();");
        for (k, expr) in vals.iter().enumerate() {
            e.line(&format!("    wt_s32_u(mb + wt_ca + {}u, {expr});", k * 4));
        }
        e.line("  } else {");
        e.line(&format!(
            "    uint32_t wt_vs[{count}] = {{ {} }};",
            vals.join(", ")
        ));
        e.line(&format!(
            "    for (uint32_t wt_ck = 0; wt_ck < {count}u; wt_ck++) {{"
        ));
        e.line(&format!(
            "      if (WT_UNLIKELY(wt_s32(mb, {ml_expr}, (uint32_t)(l{base_local}), {base_off}u + wt_ck * 4u, wt_vs[wt_ck]))) {go}"
        ));
        e.line("    }");
        e.line("  }");
        e.line("#endif");
        e.line("}");
        return Ok(Some((next_pc, count)));
    }

    // 3. Consecutive 32-bit load-into-local run (`>= 4` loads from same base) -> 1 bounds check + branchless `wt_l32_u`.
    if let Some((base_local, max_off, items, next_pc)) = match_load32_run(code, pc) {
        let dsts: Vec<u32> = items.iter().map(|&(_, dst, _)| dst).collect();
        e.materialize(|d| d.locals.iter().any(|x| dsts.contains(x)), None)?;
        let go = e.trap_oob_goto();
        let max_end = max_off as u64 + 4;
        e.line("{");
        e.line(&format!(
            "  uint64_t wt_ca = (uint64_t)(uint32_t)(l{base_local});"
        ));
        e.line("#ifdef WT_GUARD_ACTIVE");
        for &(off, dst, is_f32) in &items {
            if is_f32 {
                e.line(&format!(
                    "  l{dst} = wt_f32_bits(*(const volatile wt_u32u *)(mb + wt_ca + {off}u));"
                ));
            } else {
                e.line(&format!(
                    "  l{dst} = (int32_t)*(const volatile wt_u32u *)(mb + wt_ca + {off}u);"
                ));
            }
        }
        e.line("#else");
        e.line(&format!(
            "  if (WT_UNLIKELY(wt_ca + {max_end}ULL > (uint64_t)({ml_expr}))) {go}"
        ));
        e.line("  WT_SPEC_BARRIER();");
        for &(off, dst, is_f32) in &items {
            if is_f32 {
                e.line(&format!(
                    "  l{dst} = wt_f32_bits(wt_l32_u(mb + wt_ca + {off}u));"
                ));
            } else {
                e.line(&format!(
                    "  l{dst} = (int32_t)wt_l32_u(mb + wt_ca + {off}u);"
                ));
            }
        }
        e.line("#endif");
        e.line("}");
        return Ok(Some((next_pc, items.len())));
    }

    Ok(None)
}

/// Matches a contiguous run of `>= VAR_STORE_RUN_MIN` triples:
/// `local.get $base; (i32.const | f32.const | local.get $v); (i32.store | f32.store) offset=base+4*k`.
fn match_var_store32_run(
    code: &[Instruction],
    pc: usize,
    locals: &[ValType],
) -> Option<(u32, u32, Vec<String>, usize)> {
    let parse_one = |at: usize| -> Option<(u32, u64, String)> {
        let a = code.get(at)?;
        let b = code.get(at + 1)?;
        let c = code.get(at + 2)?;
        let (0x20, Immediate::Index(base)) = (a.opcode, &a.immediate) else {
            return None;
        };
        let Immediate::MemArg {
            memory: 0, offset, ..
        } = c.immediate
        else {
            return None;
        };
        let val_expr = match (b.opcode, &b.immediate, c.opcode) {
            (0x41, Immediate::I32(v), 0x36) => format!("{:#x}u", *v as u32),
            (0x43, Immediate::F32(bits), 0x38) => format!("{bits:#x}u"),
            (0x20, Immediate::Index(vloc), 0x36)
                if locals.get(*vloc as usize) == Some(&ValType::I32) =>
            {
                format!("(uint32_t)(l{vloc})")
            }
            (0x20, Immediate::Index(vloc), 0x38)
                if locals.get(*vloc as usize) == Some(&ValType::F32) =>
            {
                format!("wt_f32_to_bits(l{vloc})")
            }
            _ => return None,
        };
        Some((*base, offset, val_expr))
    };
    let (base_local, base_off, first_expr) = parse_one(pc)?;
    if base_off > u32::MAX as u64 {
        return None;
    }
    let mut vals = vec![first_expr];
    let mut cur = pc + 3;
    let mut next_off = base_off + 4;
    while let Some((loc, off, expr)) = parse_one(cur) {
        if loc != base_local || off != next_off || next_off + 4 > u32::MAX as u64 {
            break;
        }
        vals.push(expr);
        cur += 3;
        next_off += 4;
    }
    if vals.len() >= VAR_STORE_RUN_MIN {
        Some((base_local, base_off as u32, vals, cur))
    } else {
        None
    }
}

type Load32Run = (u32, u32, Vec<(u32, u32, bool)>, usize);

/// Matches a run of `>= LOAD_RUN_MIN` triples from the same base local:
/// `local.get $base; (i32.load | f32.load) offset=off; local.set $dst`
/// where `$base` is not overwritten before the last item.
fn match_load32_run(code: &[Instruction], pc: usize) -> Option<Load32Run> {
    let parse_one = |at: usize| -> Option<(u32, u64, u32, bool)> {
        let a = code.get(at)?;
        let b = code.get(at + 1)?;
        let c = code.get(at + 2)?;
        let (0x20, Immediate::Index(base)) = (a.opcode, &a.immediate) else {
            return None;
        };
        let is_f32 = match b.opcode {
            0x28 => false,
            0x2a => true,
            _ => return None,
        };
        let Immediate::MemArg {
            memory: 0, offset, ..
        } = b.immediate
        else {
            return None;
        };
        let (0x21, Immediate::Index(dst)) = (c.opcode, &c.immediate) else {
            return None;
        };
        if offset + 4 > u32::MAX as u64 {
            return None;
        }
        Some((*base, offset, *dst, is_f32))
    };
    let (base_local, off0, dst0, f0) = parse_one(pc)?;
    let mut items = vec![(off0 as u32, dst0, f0)];
    let mut max_off = off0 as u32;
    let mut cur = pc + 3;
    if dst0 != base_local {
        while let Some((loc, off, dst, is_f32)) = parse_one(cur) {
            if loc != base_local {
                break;
            }
            items.push((off as u32, dst, is_f32));
            max_off = max_off.max(off as u32);
            cur += 3;
            if dst == base_local {
                break;
            }
        }
    }
    if items.len() >= LOAD_RUN_MIN {
        Some((base_local, max_off, items, cur))
    } else {
        None
    }
}

/// Matches a contiguous run of `>= CONST_STORE_RUN_MIN` triples:
/// `local.get $x; (i32.const | f32.const); (i32.store | f32.store) offset=base+4*k`
/// on memory 0, returning `(base_local, base_offset, little_endian_words, next_pc)`.
#[cfg(target_endian = "little")]
pub(super) fn match_const_store32_run(
    code: &[Instruction],
    pc: usize,
) -> Option<(u32, u32, Vec<u32>, usize)> {
    let parse_one = |at: usize| -> Option<(u32, u64, u32)> {
        let a = code.get(at)?;
        let b = code.get(at + 1)?;
        let c = code.get(at + 2)?;
        let (0x20, Immediate::Index(local)) = (a.opcode, &a.immediate) else {
            return None;
        };
        let val = match (b.opcode, &b.immediate, c.opcode) {
            (0x41, Immediate::I32(v), 0x36) => *v as u32,
            (0x43, Immediate::F32(bits), 0x38) => *bits,
            _ => return None,
        };
        let Immediate::MemArg {
            memory: 0, offset, ..
        } = c.immediate
        else {
            return None;
        };
        Some((*local, offset, val))
    };
    let (base_local, base_off, first_val) = parse_one(pc)?;
    if base_off > u32::MAX as u64 {
        return None;
    }
    let mut words = Vec::new();
    words.push(first_val);
    let mut cur = pc + 3;
    let mut next_off = base_off + 4;
    while let Some((loc, off, val)) = parse_one(cur) {
        if loc != base_local || off != next_off || next_off + 4 > u32::MAX as u64 {
            break;
        }
        words.push(val);
        cur += 3;
        next_off += 4;
    }
    if words.len() >= CONST_STORE_RUN_MIN {
        Some((base_local, base_off as u32, words, cur))
    } else {
        None
    }
}

#[cfg(not(target_endian = "little"))]
pub(super) fn match_const_store32_run(
    _code: &[Instruction],
    _pc: usize,
) -> Option<(u32, u32, Vec<u32>, usize)> {
    None
}

pub(super) fn uses_memory_length(op: u16) -> bool {
    matches!(op, 0x28..=0x40 | 0xfc0a | 0xfc0b) || simd::is_memory(op)
}

pub(super) fn memory_operands(module: &Module, mem: u32, ml: &str) -> (String, String) {
    if mem == 0 {
        ("mb".into(), ml.into())
    } else if module.host_ro_mems.contains_key(&mem) {
        (format!("wt_ro_ptr_{mem}"), format!("wt_ro_len_{mem}"))
    } else {
        debug_assert!(module.host_rw_mems.contains_key(&mem));
        (format!("ctx->rw_ptr_{mem}"), format!("ctx->rw_len_{mem}"))
    }
}

pub(super) fn emit_c_load(module: &Module, e: &mut CEmitter, ml: &str, i: &Instruction) -> Res<()> {
    let Immediate::MemArg { memory, offset, .. } = i.immediate else {
        return Err("memory load missing memarg".into());
    };
    if memory != 0
        && !module.host_ro_mems.contains_key(&memory)
        && !module.host_rw_mems.contains_key(&memory)
    {
        return Err("memory load on another memory".into());
    }
    let (a, _, da) = e.pop_dep()?;
    let go = e.trap_oob_goto();
    let is64 = memory == 0 && module.memory64;
    if !is64 && offset > u32::MAX as u64 {
        e.line(go);
        e.set_unreachable();
        return Ok(());
    }
    let (bytes, uty, raw_ty, raw_var, res_ty, conv): (usize, &str, &str, &str, ValType, &str) =
        match i.opcode {
            0x28 => (
                4,
                "wt_u32u",
                "uint32_t",
                "tm32",
                ValType::I32,
                "(int32_t)({})",
            ),
            0x29 => (
                8,
                "wt_u64u",
                "uint64_t",
                "tm64",
                ValType::I64,
                "(int64_t)({})",
            ),
            0x2a => (
                4,
                "wt_u32u",
                "uint32_t",
                "tm32",
                ValType::F32,
                "wt_f32_bits({})",
            ),
            0x2b => (
                8,
                "wt_u64u",
                "uint64_t",
                "tm64",
                ValType::F64,
                "wt_f64_bits({})",
            ),
            0x2c => (
                1,
                "uint8_t",
                "uint8_t",
                "tm8",
                ValType::I32,
                "(int32_t)(int8_t)({})",
            ),
            0x2d => (
                1,
                "uint8_t",
                "uint8_t",
                "tm8",
                ValType::I32,
                "(int32_t)({})",
            ),
            0x2e => (
                2,
                "wt_u16u",
                "uint16_t",
                "tm16",
                ValType::I32,
                "(int32_t)(int16_t)({})",
            ),
            0x2f => (
                2,
                "wt_u16u",
                "uint16_t",
                "tm16",
                ValType::I32,
                "(int32_t)({})",
            ),
            0x30 => (
                1,
                "uint8_t",
                "uint8_t",
                "tm8",
                ValType::I64,
                "(int64_t)(int8_t)({})",
            ),
            0x31 => (
                1,
                "uint8_t",
                "uint8_t",
                "tm8",
                ValType::I64,
                "(int64_t)({})",
            ),
            0x32 => (
                2,
                "wt_u16u",
                "uint16_t",
                "tm16",
                ValType::I64,
                "(int64_t)(int16_t)({})",
            ),
            0x33 => (
                2,
                "wt_u16u",
                "uint16_t",
                "tm16",
                ValType::I64,
                "(int64_t)({})",
            ),
            0x34 => (
                4,
                "wt_u32u",
                "uint32_t",
                "tm32",
                ValType::I64,
                "(int64_t)(int32_t)({})",
            ),
            0x35 => (
                4,
                "wt_u32u",
                "uint32_t",
                "tm32",
                ValType::I64,
                "(int64_t)({})",
            ),
            op => return Err(format!("load {op:#x}")),
        };
    e.declare(raw_var, raw_ty);
    let mem0_inbounds = memory == 0
        && !module.memory64
        && da.max_u32.is_some_and(|max_a| {
            u64::from(max_a)
                .checked_add(offset)
                .and_then(|ea| ea.checked_add(bytes as u64))
                .is_some_and(|end| end <= module.min_bytes as u64)
        });
    if memory == 0 {
        if module.memory64 {
            e.line(&format!(
                "WT_L64({bytes}ULL, {uty}, mb, {ml}, (uint64_t)({a}), {offset}ULL, {raw_var});"
            ));
        } else if mem0_inbounds {
            e.line(&format!(
                "WT_L_INBOUNDS({bytes}ULL, {uty}, mb, {ml}, (uint32_t)({a}), {offset}u, {raw_var});"
            ));
        } else {
            e.line(&format!(
                "WT_L({bytes}ULL, {uty}, mb, {ml}, (uint32_t)({a}), {offset}u, {raw_var});"
            ));
        }
    } else {
        let (base, len) = memory_operands(module, memory, ml);
        e.line(&format!(
            "WT_L_VIEW({bytes}ULL, {uty}, {base}, {len}, (uint32_t)({a}), {offset}u, {raw_var});"
        ));
    }
    let res_max = match i.opcode {
        0x2d => Some(255),
        0x2f => Some(65535),
        _ => None,
    };
    e.push_bounded(res_ty, &conv.replace("{}", raw_var), None, res_max)
}

pub(super) fn emit_c_store(
    module: &Module,
    e: &mut CEmitter,
    ml: &str,
    i: &Instruction,
) -> Res<()> {
    let Immediate::MemArg { memory, offset, .. } = i.immediate else {
        return Err("memory store missing memarg".into());
    };
    if memory != 0 && !module.host_rw_mems.contains_key(&memory) {
        return Err("memory store on non-writable memory".into());
    }
    let (v, _) = e.pop()?;
    let (a, _, da) = e.pop_dep()?;
    let go = e.trap_oob_goto();
    if (memory != 0 || !module.memory64) && offset > u32::MAX as u64 {
        e.line(go);
        e.set_unreachable();
        return Ok(());
    }
    let (bytes, uty, val_expr): (usize, &str, String) = match i.opcode {
        0x36 | 0x3e => (4, "wt_u32u", format!("(uint32_t)({v})")),
        0x37 => (8, "wt_u64u", format!("(uint64_t)({v})")),
        0x38 => (4, "wt_u32u", format!("wt_f32_to_bits({v})")),
        0x39 => (8, "wt_u64u", format!("wt_f64_to_bits({v})")),
        0x3a | 0x3c => (1, "uint8_t", format!("(uint8_t)({v})")),
        0x3b | 0x3d => (2, "wt_u16u", format!("(uint16_t)({v})")),
        op => return Err(format!("store {op:#x}")),
    };
    if memory != 0 {
        let (base, len) = memory_operands(module, memory, ml);
        e.line(&format!(
            "WT_S_VIEW({bytes}ULL, {uty}, {base}, {len}, (uint32_t)({a}), {offset}u, {val_expr});"
        ));
    } else if module.memory64 {
        e.line(&format!(
            "WT_S64({bytes}ULL, {uty}, mb, {ml}, (uint64_t)({a}), {offset}ULL, {val_expr});"
        ));
    } else if da.max_u32.is_some_and(|max_a| {
        u64::from(max_a)
            .checked_add(offset)
            .and_then(|ea| ea.checked_add(bytes as u64))
            .is_some_and(|end| end <= module.min_bytes as u64)
    }) {
        e.line(&format!(
            "WT_S_INBOUNDS({bytes}ULL, {uty}, mb, {ml}, (uint32_t)({a}), {offset}u, {val_expr});"
        ));
    } else {
        e.line(&format!(
            "WT_S({bytes}ULL, {uty}, mb, {ml}, (uint32_t)({a}), {offset}u, {val_expr});"
        ));
    }
    Ok(())
}
