//! Fixed-width SIMD instruction emission, including outlining stack effects.

use super::{CEmitter, Module, MultiRets, Res, emit_c_insn};
use std::collections::BTreeMap;
use wtime_types::ValType;
use wtime_validate::{Immediate, Instruction};

pub(super) const fn is_memory(op: u16) -> bool {
    matches!(op, 0xfd00..=0xfd0b | 0xfd54..=0xfd5d)
}

pub(super) fn stack_effect(op: u16) -> Option<(usize, usize)> {
    Some(match op {
        0xfd0c => (0, 1),
        0xfd0b | 0xfd58..=0xfd5b => (2, 0),
        0xfd52 => (3, 1),
        0xfd0d..=0xfd0e
        | 0xfd17
        | 0xfd1a
        | 0xfd1c
        | 0xfd1e
        | 0xfd20
        | 0xfd22
        | 0xfd23..=0xfd4c
        | 0xfd4e..=0xfd51
        | 0xfd54..=0xfd57
        | 0xfd65..=0xfd66
        | 0xfd6b..=0xfd73
        | 0xfd76..=0xfd79
        | 0xfd7b
        | 0xfd82
        | 0xfd85..=0xfd86
        | 0xfd8b..=0xfd93
        | 0xfd95..=0xfd99
        | 0xfd9b..=0xfd9f
        | 0xfdab..=0xfdae
        | 0xfdb1
        | 0xfdb5..=0xfdba
        | 0xfdbc..=0xfdbf
        | 0xfdcb..=0xfdce
        | 0xfdd1
        | 0xfdd5..=0xfddf
        | 0xfde4..=0xfdeb
        | 0xfdf0..=0xfdf7 => (2, 1),
        0xfd00..=0xfd0a
        | 0xfd0f..=0xfd16
        | 0xfd18..=0xfd19
        | 0xfd1b
        | 0xfd1d
        | 0xfd1f
        | 0xfd21
        | 0xfd4d
        | 0xfd53
        | 0xfd5c..=0xfd64
        | 0xfd67..=0xfd6a
        | 0xfd74..=0xfd75
        | 0xfd7a
        | 0xfd7c..=0xfd81
        | 0xfd83..=0xfd84
        | 0xfd87..=0xfd8a
        | 0xfd94
        | 0xfda0..=0xfda1
        | 0xfda3..=0xfda4
        | 0xfda7..=0xfdaa
        | 0xfdc0..=0xfdc1
        | 0xfdc3..=0xfdc4
        | 0xfdc7..=0xfdca
        | 0xfde0..=0xfde1
        | 0xfde3
        | 0xfdec..=0xfded
        | 0xfdef
        | 0xfdf8..=0xfdff => (1, 1),
        _ => return None,
    })
}

pub(super) fn emit(module: &Module, e: &mut CEmitter, ml: &str, insn: &Instruction) -> Res<()> {
    use ValType::{F32, F64, I32, I64, V128};
    let op = insn.opcode;
    match op {
        0xfd00..=0xfd0b | 0xfd54..=0xfd5d => emit_memory(module, e, ml, insn),
        0xfd0c => {
            let Immediate::Bytes(ref bytes) = insn.immediate else {
                return Err("v128.const requires bytes".into());
            };
            let bytes: [u8; 16] = bytes.as_ref().try_into().map_err(|_| "v128.const")?;
            let lo = u64::from_le_bytes(bytes[..8].try_into().unwrap());
            let hi = u64::from_le_bytes(bytes[8..].try_into().unwrap());
            e.push_plain(V128, format!("WT_V128_PAIR({lo}ULL, {hi}ULL)"));
            Ok(())
        }
        0xfd0d => {
            let Immediate::Bytes(ref lanes) = insn.immediate else {
                return Err("i8x16.shuffle requires lane indices".into());
            };
            let (b, _) = e.pop()?;
            let (a, _) = e.pop()?;
            let lanes = lanes
                .iter()
                .map(u8::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            e.push(
                V128,
                &format!(
                    "wt_from_u8(__builtin_shufflevector(wt_as_u8({a}), wt_as_u8({b}), {lanes}))"
                ),
            )
        }
        0xfd0f..=0xfd14 => {
            let (a, ty) = e.pop()?;
            let bits = [8, 16, 32, 64, 32, 64][(op - 0xfd0f) as usize];
            e.push(
                V128,
                &format!("wt_simd_splat({bits}, {})", scalar_bits(&a, ty)),
            )
        }
        0xfd15..=0xfd22 => {
            let Immediate::Index(lane) = insn.immediate else {
                return Err("SIMD lane instruction requires a lane index".into());
            };
            let (bits, ty) = match op {
                0xfd15..=0xfd17 => (8, I32),
                0xfd18..=0xfd1a => (16, I32),
                0xfd1b..=0xfd1c => (32, I32),
                0xfd1d..=0xfd1e => (64, I64),
                0xfd1f..=0xfd20 => (32, F32),
                _ => (64, F64),
            };
            if matches!(op, 0xfd17 | 0xfd1a | 0xfd1c | 0xfd1e | 0xfd20 | 0xfd22) {
                let (x, _) = e.pop()?;
                let (v, _) = e.pop()?;
                e.push(
                    V128,
                    &format!(
                        "wt_simd_replace({v}, {bits}, {lane}, {})",
                        scalar_bits(&x, ty)
                    ),
                )
            } else {
                let (v, _) = e.pop()?;
                let (expr, max_u32) = match op {
                    0xfd15 => (format!("(int32_t)(wt_as_i8({v})[{lane}])"), None),
                    0xfd16 => (format!("(int32_t)(wt_as_u8({v})[{lane}])"), Some(255)),
                    0xfd18 => (format!("(int32_t)(wt_as_i16({v})[{lane}])"), None),
                    0xfd19 => (format!("(int32_t)(wt_as_u16({v})[{lane}])"), Some(65535)),
                    0xfd1b => (format!("(int32_t)(wt_as_u32({v})[{lane}])"), None),
                    0xfd1d => (format!("(int64_t)(wt_as_u64({v})[{lane}])"), None),
                    0xfd1f => (format!("(wt_as_f32({v})[{lane}])"), None),
                    _ => (format!("(wt_as_f64({v})[{lane}])"), None),
                };
                e.push_bounded(ty, &expr, None, max_u32)
            }
        }
        _ => {
            let (pops, _) =
                stack_effect(op).ok_or_else(|| format!("unsupported instruction {op:#x}"))?;
            let mut args = Vec::with_capacity(pops);
            for _ in 0..pops {
                args.push(e.pop()?.0);
            }
            args.reverse();
            let ty = match op {
                0xfd53 | 0xfd63..=0xfd64 | 0xfd83..=0xfd84 | 0xfda3..=0xfda4 | 0xfdc3..=0xfdc4 => {
                    I32
                }
                _ => V128,
            };
            let max_u32 = match op {
                0xfd53 | 0xfd63 | 0xfd83 | 0xfda3 | 0xfdc3 => Some(1),
                0xfd64 => Some(65535),
                0xfd84 => Some(255),
                0xfda4 => Some(15),
                0xfdc4 => Some(3),
                _ => None,
            };
            e.push_bounded(
                ty,
                &format!("wt_simd_{:02x}({})", op & 255, args.join(", ")),
                None,
                max_u32,
            )
        }
    }
}

fn scalar_bits(x: &str, ty: ValType) -> String {
    match ty {
        ValType::F32 => format!("wt_f32_to_bits({x})"),
        ValType::F64 => format!("wt_f64_to_bits({x})"),
        _ => format!("(uint64_t)({x})"),
    }
}

fn emit_memory(module: &Module, e: &mut CEmitter, ml: &str, insn: &Instruction) -> Res<()> {
    let op = insn.opcode;
    let (memory, offset, lane) = match &insn.immediate {
        Immediate::MemArg { memory, offset, .. } => (*memory, *offset, None),
        Immediate::MemLane {
            memory,
            offset,
            lane,
            ..
        } => (*memory, *offset, Some(*lane)),
        Immediate::Bytes(bs) if bs.len() == 17 => (
            u32::from_le_bytes(bs[12..16].try_into().unwrap()),
            u64::from_le_bytes(bs[4..12].try_into().unwrap()),
            Some(bs[16]),
        ),
        _ => return Err("SIMD access on another memory or missing memory immediate".into()),
    };
    let is_store = matches!(op, 0xfd0b | 0xfd58..=0xfd5b);
    if memory != 0
        && !module.host_rw_mems.contains_key(&memory)
        && (is_store || !module.host_ro_mems.contains_key(&memory))
    {
        return Err("SIMD access on another memory or missing memory immediate".into());
    }
    let vector = if matches!(op, 0xfd0b | 0xfd54..=0xfd5b) {
        Some(e.pop()?.0)
    } else {
        None
    };
    let (addr, _, da) = e.pop_dep()?;
    let trap = e.trap_oob_goto();
    let is64 = memory == 0 && module.memory64;
    if !is64 && offset > u32::MAX as u64 {
        e.line(trap);
        e.set_unreachable();
        return Ok(());
    }

    let bytes = match op {
        0xfd00 | 0xfd0b => 16,
        0xfd01..=0xfd06 | 0xfd5d => 8,
        0xfd5c => 4,
        0xfd07..=0xfd0a => 1 << (op - 0xfd07),
        _ => 1 << ((op - 0xfd54) % 4),
    };
    let (unaligned_ty, raw_ty, raw) = match bytes {
        1 => ("uint8_t", "uint8_t", "tm8"),
        2 => ("wt_u16u", "uint16_t", "tm16"),
        4 => ("wt_u32u", "uint32_t", "tm32"),
        8 => ("wt_u64u", "uint64_t", "tm64"),
        _ => ("wt_u128u", "wt_v128", "tm128"),
    };
    let mem0_inbounds = memory == 0
        && !module.memory64
        && da.max_u32.is_some_and(|max_a| {
            u64::from(max_a)
                .checked_add(offset)
                .and_then(|ea| ea.checked_add(bytes as u64))
                .is_some_and(|end| end <= module.min_bytes as u64)
        });
    let (mem_base, mem_len, load_macro, store_macro) = if memory == 0 {
        if is64 {
            ("mb".to_string(), ml.to_string(), "WT_L64", "WT_S64")
        } else if mem0_inbounds {
            (
                "mb".to_string(),
                ml.to_string(),
                "WT_L_INBOUNDS",
                "WT_S_INBOUNDS",
            )
        } else {
            ("mb".to_string(), ml.to_string(), "WT_L", "WT_S")
        }
    } else {
        let (base, len) = super::memory_operands(module, memory, ml);
        (base, len, "WT_L_VIEW", "WT_S_VIEW")
    };
    let args = if is64 {
        format!(
            "{bytes}ULL, {unaligned_ty}, {mem_base}, {mem_len}, (uint64_t)({addr}), {offset}ULL"
        )
    } else {
        format!("{bytes}ULL, {unaligned_ty}, {mem_base}, {mem_len}, (uint32_t)({addr}), {offset}u")
    };
    if is_store {
        let v = vector.unwrap();
        let value = if let Some(lane) = lane {
            let tag = match bytes {
                1 => "u8",
                2 => "u16",
                4 => "u32",
                _ => "u64",
            };
            format!("(wt_as_{tag}({v})[{lane}])")
        } else {
            v
        };
        e.line(&format!("{store_macro}({args}, {value});"));
        return Ok(());
    }
    e.declare(raw, raw_ty);
    e.line(&format!("{load_macro}({args}, {raw});"));
    let result = match op {
        0xfd01..=0xfd06 => {
            let extend = ["87", "89", "a7", "a9", "c7", "c9"][(op - 0xfd01) as usize];
            format!("wt_simd_{extend}(WT_V128_PAIR({raw}, 0ULL))")
        }
        0xfd07..=0xfd0a => format!("wt_simd_splat({}, {raw})", 8 * bytes),
        0xfd54..=0xfd57 => format!(
            "wt_simd_replace({}, {}, {}, {raw})",
            vector.unwrap(),
            8 * bytes,
            lane.unwrap()
        ),
        0xfd5c | 0xfd5d => format!("WT_V128_PAIR({raw}, 0ULL)"),
        _ => raw.to_string(),
    };
    e.push(ValType::V128, &result)
}

// Recognizes two to four v128 loads with consecutive addresses. The matching
// region contains only local reads and writes, wrapping i32 adds, and the loads.
// Keep a small symbolic view of the addresses so intermediate local assignments
// and commuted additions do not prevent pairing.
#[derive(Clone, Default)]
struct SimdLoadAddress {
    locals: Vec<u32>,
    delta: u32,
}

pub(super) fn match_load_run(code: &[Instruction], pc: usize, locals: &[ValType]) -> Option<usize> {
    if code.get(pc)?.opcode != 0x20 {
        return None;
    }
    let mut stack = Vec::<SimdLoadAddress>::new();
    let mut definitions = BTreeMap::<u32, SimdLoadAddress>::new();
    let mut first: Option<SimdLoadAddress> = None;
    let (mut count, mut end) = (0, pc);
    let mut cur = pc;
    while let Some(insn) = code.get(cur).filter(|_| cur - pc < 64) {
        match (insn.opcode, &insn.immediate) {
            (0x20, Immediate::Index(local))
                if locals.get(*local as usize) == Some(&ValType::I32) =>
            {
                let address = definitions
                    .get(local)
                    .cloned()
                    .unwrap_or_else(|| SimdLoadAddress {
                        locals: vec![*local],
                        delta: 0,
                    });
                stack.push(address);
            }
            (0x41, Immediate::I32(value)) => {
                stack.push(SimdLoadAddress {
                    delta: *value as u32,
                    ..Default::default()
                });
            }
            (0x6a, _) if stack.len() >= 2 => {
                let right = stack.pop().unwrap();
                let left = stack.last_mut().unwrap();
                if left.locals.len() + right.locals.len() > 8 {
                    break;
                }
                left.locals.extend(right.locals);
                left.locals.sort_unstable();
                left.delta = left.delta.wrapping_add(right.delta);
            }
            (0x21, Immediate::Index(local))
                if !stack.is_empty() && locals.get(*local as usize) == Some(&ValType::I32) =>
            {
                definitions.insert(*local, stack.pop().unwrap());
            }
            (
                0xfd00,
                Immediate::MemArg {
                    memory: 0,
                    offset: 0,
                    ..
                },
            ) if stack.len() == 1 => {
                let Some(Instruction {
                    opcode: 0x21,
                    immediate: Immediate::Index(dst),
                    ..
                }) = code.get(cur + 1)
                else {
                    break;
                };
                if locals.get(*dst as usize) != Some(&ValType::V128) {
                    break;
                }
                let address = stack.pop().unwrap();
                if let Some(first) = &first {
                    if first.locals != address.locals
                        || address.delta.wrapping_sub(first.delta) != 16 * count as u32
                    {
                        break;
                    }
                } else {
                    first = Some(address);
                }
                count += 1;
                cur += 1;
                end = cur + 1;
                if count == 4 {
                    break;
                }
            }
            _ => break,
        }
        cur += 1;
    }
    (count >= 2).then_some(end)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_load_run(
    module: &Module,
    multi: &MultiRets,
    locals: &[ValType],
    ml: &str,
    e: &mut CEmitter,
    code: &[Instruction],
    mut pc: usize,
    end: usize,
    loop_written_globals: &BTreeMap<usize, Vec<u32>>,
) -> Res<()> {
    e.line("{");
    // Every load result goes into a v128 local. The integer address
    // prelude can move before the loads without reading the destinations.
    let mut dests = Vec::new();
    while pc < end {
        let insn = &code[pc];
        if insn.opcode == 0xfd00 {
            let (addr, _) = e.pop()?;
            if dests.is_empty() {
                e.line(&format!("uint64_t wt_sa = (uint32_t)({addr});"));
            }
            let Immediate::Index(dst) = code[pc + 1].immediate else {
                unreachable!()
            };
            dests.push(dst);
            pc += 2;
        } else {
            emit_c_insn(module, multi, locals, ml, e, pc, insn, loop_written_globals)?;
            pc += 1;
        }
    }
    e.materialize(|d| d.locals.iter().any(|local| dests.contains(local)), None)?;
    let bytes = 16 * dests.len();
    let go = e.trap_oob_goto();
    e.line("#ifdef WT_GUARD_ACTIVE");
    for (n, dst) in dests.iter().enumerate() {
        e.line(&format!(
            "l{dst} = *(const volatile wt_u128u *)(mb + wt_sa + {}u);",
            n * 16
        ));
    }
    e.line("#else");
    e.line(&format!(
        "if (WT_UNLIKELY((uint64_t)wt_sa + {bytes}u > (uint64_t)({ml}))) {go}"
    ));
    e.line(&format!("WT_SPEC_CLAMP_MEM(wt_sa, {bytes}u, {ml});"));
    e.line(&format!("wt_v128 wt_sv[{}];", dests.len()));
    e.line(&format!("memcpy(wt_sv, mb + wt_sa, {bytes}u);"));
    for (n, dst) in dests.iter().enumerate() {
        e.line(&format!("l{dst} = wt_sv[{n}];"));
    }
    e.line("#endif");
    e.line("}");
    Ok(())
}
