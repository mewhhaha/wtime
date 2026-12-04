use super::super::ir;
use super::FastType;
use crate::{Immediate, ImportKind, MemoryType, Module, TableType, ValType};

pub(super) fn declared_memory(module: &Module, index: u32) -> Option<MemoryType> {
    let decoded = module.data.inner.decoded();
    let mut rem = index as usize;
    for imp in &decoded.imports {
        if let ImportKind::Memory(ty) = imp.kind {
            if rem == 0 {
                return Some(ty);
            }
            rem -= 1;
        }
    }
    decoded.memories.get(rem).copied()
}

pub(super) fn declared_table(module: &Module, index: u32) -> Option<TableType> {
    let decoded = module.data.inner.decoded();
    let mut rem = index as usize;
    for imp in &decoded.imports {
        if let ImportKind::Table(ty) = imp.kind {
            if rem == 0 {
                return Some(ty);
            }
            rem -= 1;
        }
    }
    decoded.tables.get(rem).copied()
}

pub(super) fn declared_global_type(module: &Module, index: u32) -> Option<ValType> {
    let decoded = module.data.inner.decoded();
    let mut rem = index as usize;
    for imp in &decoded.imports {
        if let ImportKind::Global(gt) = imp.kind {
            if rem == 0 {
                return Some(gt.value);
            }
            rem -= 1;
        }
    }
    decoded.globals.get(rem).map(|g| g.ty.value)
}

pub(super) fn declared_func_type(module: &Module, index: u32) -> Option<&crate::FuncType> {
    let decoded = module.data.inner.decoded();
    let mut rem = index as usize;
    for imp in &decoded.imports {
        if let ImportKind::Func(ti) | ImportKind::ExactFunc(ti) = imp.kind {
            if rem == 0 {
                return decoded.types.get(ti.0 as usize);
            }
            rem -= 1;
        }
    }
    let ti = decoded.functions.get(rem)?.0 as usize;
    decoded.types.get(ti)
}

pub(super) fn declared_tag_type(module: &Module, index: u32) -> Option<&crate::FuncType> {
    let decoded = module.data.inner.decoded();
    let mut rem = index as usize;
    for imp in &decoded.imports {
        if let ImportKind::Tag(tt) = imp.kind {
            if rem == 0 {
                return decoded.types.get(tt.function.as_usize());
            }
            rem -= 1;
        }
    }
    let tt = decoded.tags.get(rem)?;
    decoded.types.get(tt.function.as_usize())
}

pub(super) fn declared_gc_type(module: &Module, index: u32) -> Option<&crate::SubType> {
    let mut rem = index as usize;
    for g in &module.data.inner.decoded().type_groups {
        if rem < g.types.len() {
            return Some(&g.types[rem]);
        }
        rem -= g.types.len();
    }
    None
}

pub(super) fn declared_struct_field(
    module: &Module,
    type_idx: u32,
    field_idx: u32,
) -> Option<crate::StorageType> {
    let crate::CompositeType::Struct(st) = &declared_gc_type(module, type_idx)?.composite else {
        return None;
    };
    Some(st.fields.get(field_idx as usize)?.storage)
}

pub(super) fn declared_array_storage(module: &Module, type_idx: u32) -> Option<crate::StorageType> {
    let crate::CompositeType::Array(arr) = &declared_gc_type(module, type_idx)?.composite else {
        return None;
    };
    Some(arr.field.storage)
}

#[inline(always)]
pub(super) fn fast_from_numeric(t: ir::NumericType) -> FastType {
    match t {
        ir::NumericType::I32 => FastType::I32,
        ir::NumericType::I64 => FastType::I64,
        ir::NumericType::F32 => FastType::F32,
        ir::NumericType::F64 => FastType::F64,
    }
}

pub(super) fn block_sig(
    module: &Module,
    imm: &Immediate,
) -> Option<(Vec<FastType>, Vec<FastType>)> {
    match imm {
        Immediate::Block(-64) => Some((Vec::new(), Vec::new())),
        Immediate::BlockType(ty) => Some((Vec::new(), vec![FastType::from_val(*ty)?])),
        Immediate::Block(v) if *v < 0 => {
            let ty = match *v {
                -1 => FastType::I32,
                -2 => FastType::I64,
                -3 => FastType::F32,
                -4 => FastType::F64,
                -5 => FastType::V128,
                -24..=-11 => FastType::Ref,
                _ => return None,
            };
            Some((Vec::new(), vec![ty]))
        }
        Immediate::Block(idx) => {
            let ft = module.data.inner.decoded().types.get(*idx as usize)?;
            let mut params = Vec::with_capacity(ft.params.len());
            for &t in &ft.params {
                params.push(FastType::from_val(t)?);
            }
            let mut results = Vec::with_capacity(ft.results.len());
            for &t in &ft.results {
                results.push(FastType::from_val(t)?);
            }
            Some((params, results))
        }
        _ => None,
    }
}

pub(super) fn mem_sig(op: u16) -> Option<(FastType, usize, bool)> {
    let ty = match op {
        0x28 | 0x2c..=0x2f | 0x36 | 0x3a..=0x3b => FastType::I32,
        0x29 | 0x30..=0x35 | 0x37 | 0x3c..=0x3e => FastType::I64,
        0x2a | 0x38 => FastType::F32,
        0x2b | 0x39 => FastType::F64,
        _ => return None,
    };
    let width = match op {
        0x28 | 0x2a | 0x34..=0x36 | 0x38 | 0x3e => 4,
        0x29 | 0x2b | 0x37 | 0x39 => 8,
        0x2c | 0x2d | 0x30 | 0x31 | 0x3a | 0x3c => 1,
        _ => 2,
    };
    Some((ty, width, op >= 0x36))
}

#[derive(Clone, Copy, Debug)]
pub(super) enum SimdShape {
    Mem,
    Const,
    Shuffle,
    Unary { out_ty: FastType, has_lane: bool },
    Binary { has_lane: bool },
    Ternary,
}

pub(super) fn simd_op_shape(op: u16) -> Option<SimdShape> {
    Some(match op {
        0xfd00..=0xfd0b | 0xfd54..=0xfd5d => SimdShape::Mem,
        0xfd0c => SimdShape::Const,
        0xfd0d => SimdShape::Shuffle,
        0xfd0f..=0xfd14 => SimdShape::Unary {
            out_ty: FastType::V128,
            has_lane: false,
        },
        0xfd15 | 0xfd16 | 0xfd18 | 0xfd19 | 0xfd1b => SimdShape::Unary {
            out_ty: FastType::I32,
            has_lane: true,
        },
        0xfd1d => SimdShape::Unary {
            out_ty: FastType::I64,
            has_lane: true,
        },
        0xfd1f => SimdShape::Unary {
            out_ty: FastType::F32,
            has_lane: true,
        },
        0xfd21 => SimdShape::Unary {
            out_ty: FastType::F64,
            has_lane: true,
        },
        0xfd17 | 0xfd1a | 0xfd1c | 0xfd1e | 0xfd20 | 0xfd22 => SimdShape::Binary { has_lane: true },
        0xfd0e
        | 0xfd23..=0xfd4c
        | 0xfd4e..=0xfd51
        | 0xfd65
        | 0xfd66
        | 0xfd6b..=0xfd73
        | 0xfd76..=0xfd79
        | 0xfd7b
        | 0xfd82
        | 0xfd85
        | 0xfd86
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
        | 0xfdf0..=0xfdf7
        | 0xfa00
        | 0xfa0d..=0xfa12 => SimdShape::Binary { has_lane: false },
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
        | 0xfdf8..=0xfdff
        | 0xfa01..=0xfa04 => SimdShape::Unary {
            out_ty: FastType::V128,
            has_lane: false,
        },
        0xfd53 | 0xfd63 | 0xfd64 | 0xfd83 | 0xfd84 | 0xfda3 | 0xfda4 | 0xfdc3 | 0xfdc4 => {
            SimdShape::Unary {
                out_ty: FastType::I32,
                has_lane: false,
            }
        }
        0xfd52 | 0xfa05..=0xfa0c | 0xfa13 => SimdShape::Ternary,
        _ => return None,
    })
}

pub(super) fn is_supported_op(module: &Module, insn: &crate::Instruction) -> bool {
    match insn.opcode {
        0x00..=0x05
        | 0x0a
        | 0x0b..=0x0f
        | 0x1a
        | 0x1b
        | 0x20..=0x22
        | 0x41..=0xc4
        | 0xfc00..=0xfc07
        | 0xfc13..=0xfc16 => true,
        0x08 => {
            let Immediate::Index(tag_idx) = insn.immediate else {
                return false;
            };
            declared_tag_type(module, tag_idx).is_some_and(|ft| {
                ft.results.is_empty() && ft.params.iter().all(|&t| FastType::from_val(t).is_some())
            })
        }
        0x1f => {
            let Immediate::TryTable(table) = &insn.immediate else {
                return false;
            };
            block_sig(module, &table.block).is_some()
                && table.catches.iter().all(|c| {
                    c.kind <= 3
                        && c.tag.is_none_or(|ti| {
                            declared_tag_type(module, ti).is_some_and(|ft| {
                                ft.results.is_empty()
                                    && ft.params.iter().all(|&t| FastType::from_val(t).is_some())
                            })
                        })
                })
        }
        0x1c => {
            matches!(&insn.immediate, Immediate::Types(ts) if ts.len() == 1 && FastType::from_val(ts[0]).is_some())
        }
        0x10 | 0x12 => {
            let Immediate::Index(fi) = insn.immediate else {
                return false;
            };
            declared_func_type(module, fi).is_some_and(|ft| {
                ft.params
                    .iter()
                    .chain(&ft.results)
                    .all(|&t| FastType::from_val(t).is_some())
            })
        }
        0x11 | 0x13 => {
            let Immediate::Pair(type_idx, table_idx) = insn.immediate else {
                return false;
            };
            declared_table(module, table_idx).is_some()
                && module
                    .data
                    .inner
                    .decoded()
                    .types
                    .get(type_idx as usize)
                    .is_some_and(|ft| {
                        ft.params
                            .iter()
                            .chain(&ft.results)
                            .all(|&t| FastType::from_val(t).is_some())
                    })
        }
        0x14 | 0x15 => {
            let Immediate::Index(type_idx) = insn.immediate else {
                return false;
            };
            module
                .data
                .inner
                .decoded()
                .types
                .get(type_idx as usize)
                .is_some_and(|ft| {
                    ft.params
                        .iter()
                        .chain(&ft.results)
                        .all(|&t| FastType::from_val(t).is_some())
                })
        }
        0x23 | 0x24 => {
            let Immediate::Index(gi) = insn.immediate else {
                return false;
            };
            declared_global_type(module, gi).is_some_and(|t| FastType::from_val(t).is_some())
        }
        0x25 | 0x26 => {
            let Immediate::Index(ti) = insn.immediate else {
                return false;
            };
            declared_table(module, ti).is_some()
        }
        0xd0 | 0xd1 | 0xd3 | 0xd4 => true,
        0xd5 | 0xd6 => matches!(insn.immediate, Immediate::Index(_)),
        0xd2 => {
            let Immediate::Index(fi) = insn.immediate else {
                return false;
            };
            declared_func_type(module, fi).is_some()
        }
        0x28..=0x3e => {
            let Immediate::MemArg { memory, .. } = insn.immediate else {
                return false;
            };
            declared_memory(module, memory).is_some()
        }
        0x3f | 0x40 => {
            let Immediate::Index(mem) = insn.immediate else {
                return false;
            };
            declared_memory(module, mem).is_some()
        }
        0xfc08 => {
            let Immediate::Pair(seg, mem) = insn.immediate else {
                return false;
            };
            (seg as usize) < module.data.inner.decoded().data.len()
                && declared_memory(module, mem).is_some()
        }
        0xfc09 => {
            let Immediate::Index(seg) = insn.immediate else {
                return false;
            };
            (seg as usize) < module.data.inner.decoded().data.len()
        }
        0xfc0a => {
            let Immediate::Pair(dst_mem, src_mem) = insn.immediate else {
                return false;
            };
            declared_memory(module, dst_mem).is_some() && declared_memory(module, src_mem).is_some()
        }
        0xfc0b => {
            let Immediate::Index(mem) = insn.immediate else {
                return false;
            };
            declared_memory(module, mem).is_some()
        }
        0xfc0c => {
            let Immediate::Pair(elem, tbl) = insn.immediate else {
                return false;
            };
            (elem as usize) < module.data.inner.decoded().elements.len()
                && declared_table(module, tbl).is_some()
        }
        0xfc0d => {
            let Immediate::Index(elem) = insn.immediate else {
                return false;
            };
            (elem as usize) < module.data.inner.decoded().elements.len()
        }
        0xfc0e => {
            let Immediate::Pair(dst_tbl, src_tbl) = insn.immediate else {
                return false;
            };
            declared_table(module, dst_tbl).is_some() && declared_table(module, src_tbl).is_some()
        }
        0xfc0f | 0xfc10 | 0xfc11 => {
            let Immediate::Index(tbl) = insn.immediate else {
                return false;
            };
            declared_table(module, tbl).is_some()
        }
        0xfb00 | 0xfb01 => {
            let Immediate::Index(ty_idx) = insn.immediate else {
                return false;
            };
            let Some(sub) = declared_gc_type(module, ty_idx) else {
                return false;
            };
            let crate::CompositeType::Struct(st) = &sub.composite else {
                return false;
            };
            st.fields
                .iter()
                .all(|f| FastType::from_val(f.storage.unpacked()).is_some())
        }
        0xfb02..=0xfb05 => {
            let Immediate::Pair(ty_idx, field_idx) = insn.immediate else {
                return false;
            };
            u16::try_from(field_idx).is_ok()
                && declared_struct_field(module, ty_idx, field_idx)
                    .is_some_and(|st| FastType::from_val(st.unpacked()).is_some())
        }
        0xfb06 | 0xfb07 | 0xfb0b..=0xfb0e | 0xfb10 => {
            let Immediate::Index(ty_idx) = insn.immediate else {
                return false;
            };
            declared_array_storage(module, ty_idx)
                .is_some_and(|st| FastType::from_val(st.unpacked()).is_some())
        }
        0xfb08 => {
            let Immediate::Pair(ty_idx, _len) = insn.immediate else {
                return false;
            };
            declared_array_storage(module, ty_idx)
                .is_some_and(|st| FastType::from_val(st.unpacked()).is_some())
        }
        0xfb09 | 0xfb12 => {
            let Immediate::Pair(ty_idx, seg) = insn.immediate else {
                return false;
            };
            (seg as usize) < module.data.inner.decoded().data.len()
                && declared_array_storage(module, ty_idx).is_some_and(|st| {
                    matches!(
                        st,
                        crate::StorageType::I8
                            | crate::StorageType::I16
                            | crate::StorageType::Val(
                                ValType::I32
                                    | ValType::I64
                                    | ValType::F32
                                    | ValType::F64
                                    | ValType::V128
                            )
                    )
                })
        }
        0xfb0a | 0xfb13 => {
            let Immediate::Pair(ty_idx, seg) = insn.immediate else {
                return false;
            };
            (seg as usize) < module.data.inner.decoded().elements.len()
                && declared_array_storage(module, ty_idx)
                    .is_some_and(|st| matches!(st, crate::StorageType::Val(ValType::Ref(_))))
        }
        0xfb11 => {
            let Immediate::Pair(dst_ty, src_ty) = insn.immediate else {
                return false;
            };
            declared_array_storage(module, dst_ty).is_some()
                && declared_array_storage(module, src_ty).is_some()
        }
        0xfb14..=0xfb17 | 0xfb23 | 0xfb24 => matches!(insn.immediate, Immediate::Heap(_)),
        0xfb18 | 0xfb19 | 0xfb25 | 0xfb26 => matches!(insn.immediate, Immediate::Cast { .. }),
        0xfb0f | 0xfb1a..=0xfb1e => true,
        0xfb20 | 0xfb21 => {
            let Immediate::Index(ty_idx) = insn.immediate else {
                return false;
            };
            let Some(sub) = declared_gc_type(module, ty_idx) else {
                return false;
            };
            let crate::CompositeType::Struct(st) = &sub.composite else {
                return false;
            };
            sub.descriptor.is_some()
                && st
                    .fields
                    .iter()
                    .all(|f| FastType::from_val(f.storage.unpacked()).is_some())
        }
        0xfb22 => matches!(insn.immediate, Immediate::Index(_)),
        0xfd00..=0xfd0b | 0xfd54..=0xfd5d => match insn.immediate {
            Immediate::MemArg { memory, .. } | Immediate::MemLane { memory, .. } => {
                declared_memory(module, memory).is_some()
            }
            _ => false,
        },
        0xfd0c..=0xfd53 | 0xfd5e..=0xfdff | 0xfa00..=0xfa13 => simd_op_shape(insn.opcode).is_some(),
        0xfe03 => matches!(insn.immediate, Immediate::None),
        0xfe00..=0xfe02 | 0xfe10..=0xfe4e => {
            let Immediate::MemArg { memory, .. } = insn.immediate else {
                return false;
            };
            declared_memory(module, memory).is_some()
        }
        _ => false,
    }
}
