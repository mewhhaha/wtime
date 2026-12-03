use super::simd::{read_v128, write_v128};
use crate::gc::GcArena;
use crate::{GcRef, RefValue, Result, StorageType, V128, ValType, Value, trap};

pub(super) const GC_KIND_I32: u8 = 0;
pub(super) const GC_KIND_I64: u8 = 1;
pub(super) const GC_KIND_F32: u8 = 2;
pub(super) const GC_KIND_F64: u8 = 3;
pub(super) const GC_KIND_V128: u8 = 4;
pub(super) const GC_KIND_REF: u8 = 5;
pub(super) const GC_KIND_I8_S: u8 = 6;
pub(super) const GC_KIND_I8_U: u8 = 7;
pub(super) const GC_KIND_I16_S: u8 = 8;
pub(super) const GC_KIND_I16_U: u8 = 9;

#[inline(always)]
pub(super) fn gc_field_kind(storage: StorageType, signed: bool) -> u8 {
    match storage {
        StorageType::I8 => {
            if signed {
                GC_KIND_I8_S
            } else {
                GC_KIND_I8_U
            }
        }
        StorageType::I16 => {
            if signed {
                GC_KIND_I16_S
            } else {
                GC_KIND_I16_U
            }
        }
        StorageType::Val(ValType::I32) => GC_KIND_I32,
        StorageType::Val(ValType::I64) => GC_KIND_I64,
        StorageType::Val(ValType::F32) => GC_KIND_F32,
        StorageType::Val(ValType::F64) => GC_KIND_F64,
        StorageType::Val(ValType::V128) => GC_KIND_V128,
        StorageType::Val(ValType::Ref(_)) => GC_KIND_REF,
    }
}

#[inline(always)]
fn extract_gc_ref(v: RefValue) -> Result<GcRef> {
    match v {
        RefValue::Gc(r) => Ok(r),
        RefValue::Null(_) => Err(trap("null reference")),
        _ => Err(trap("expected GC reference")),
    }
}

#[inline(always)]
fn unpack_field_to_regs(
    kind: u8,
    value: Value,
    dst: u16,
    regs: &mut [u64],
    refs: &mut [RefValue],
) -> Result<()> {
    match (kind, value) {
        (GC_KIND_I32, Value::I32(x)) => regs[dst as usize] = x as u32 as u64,
        (GC_KIND_I64, Value::I64(x)) => regs[dst as usize] = x as u64,
        (GC_KIND_F32, Value::F32(x)) => regs[dst as usize] = x as u64,
        (GC_KIND_F64, Value::F64(x)) => regs[dst as usize] = x,
        (GC_KIND_V128, Value::V128(v)) => write_v128(regs, dst, v.0),
        (GC_KIND_REF, Value::Ref(r)) => refs[dst as usize] = r,
        (GC_KIND_I8_S, Value::I32(x)) => regs[dst as usize] = x as i8 as i32 as u32 as u64,
        (GC_KIND_I8_U, Value::I32(x)) => regs[dst as usize] = (x & 0xff) as u32 as u64,
        (GC_KIND_I16_S, Value::I32(x)) => regs[dst as usize] = x as i16 as i32 as u32 as u64,
        (GC_KIND_I16_U, Value::I32(x)) => regs[dst as usize] = (x & 0xffff) as u32 as u64,
        _ => return Err(trap("GC field type mismatch")),
    }
    Ok(())
}

#[inline(always)]
fn pack_field_from_regs(kind: u8, val: u16, regs: &[u64], refs: &[RefValue]) -> Value {
    match kind {
        GC_KIND_I32 => Value::I32(regs[val as usize] as u32 as i32),
        GC_KIND_I64 => Value::I64(regs[val as usize] as i64),
        GC_KIND_F32 => Value::F32(regs[val as usize] as u32),
        GC_KIND_F64 => Value::F64(regs[val as usize]),
        GC_KIND_V128 => Value::V128(V128(read_v128(regs, val))),
        GC_KIND_REF => Value::Ref(refs[val as usize]),
        GC_KIND_I8_S | GC_KIND_I8_U => Value::I32((regs[val as usize] as i32) & 0xff),
        _ => Value::I32((regs[val as usize] as i32) & 0xffff),
    }
}

#[inline(always)]
pub(super) fn exec_array_len(
    gc: &GcArena,
    regs: &mut [u64],
    refs: &[RefValue],
    dst: u16,
    src: u16,
) -> Result<()> {
    let r = extract_gc_ref(refs[src as usize])?;
    regs[dst as usize] = gc.get(r)?.fields.len() as u32 as u64;
    Ok(())
}

#[inline(always)]
pub(super) fn exec_struct_get(
    gc: &GcArena,
    regs: &mut [u64],
    refs: &mut [RefValue],
    kind: u8,
    dst: u16,
    obj: u16,
    field: u16,
) -> Result<()> {
    let r = extract_gc_ref(refs[obj as usize])?;
    let val = *gc
        .get(r)?
        .fields
        .get(field as usize)
        .ok_or_else(|| trap("struct field out of bounds"))?;
    unpack_field_to_regs(kind, val, dst, regs, refs)
}

#[inline(always)]
pub(super) fn exec_struct_set(
    gc: &mut GcArena,
    regs: &[u64],
    refs: &[RefValue],
    kind: u8,
    obj: u16,
    val: u16,
    field: u16,
) -> Result<()> {
    let v = pack_field_from_regs(kind, val, regs, refs);
    let r = extract_gc_ref(refs[obj as usize])?;
    let slot = gc
        .get_mut(r)?
        .fields
        .get_mut(field as usize)
        .ok_or_else(|| trap("struct field out of bounds"))?;
    *slot = v;
    Ok(())
}

#[inline(always)]
pub(super) fn exec_array_get(
    gc: &GcArena,
    regs: &mut [u64],
    refs: &mut [RefValue],
    kind: u8,
    dst: u16,
    obj: u16,
    idx: u16,
) -> Result<()> {
    let at = regs[idx as usize] as u32 as usize;
    let r = extract_gc_ref(refs[obj as usize])?;
    let val = *gc
        .get(r)?
        .fields
        .get(at)
        .ok_or_else(|| trap("array out of bounds"))?;
    unpack_field_to_regs(kind, val, dst, regs, refs)
}

#[inline(always)]
pub(super) fn exec_array_set(
    gc: &mut GcArena,
    regs: &[u64],
    refs: &[RefValue],
    kind: u8,
    obj: u16,
    idx: u16,
    val: u16,
) -> Result<()> {
    let v = pack_field_from_regs(kind, val, regs, refs);
    let at = regs[idx as usize] as u32 as usize;
    let r = extract_gc_ref(refs[obj as usize])?;
    let slot = gc
        .get_mut(r)?
        .fields
        .get_mut(at)
        .ok_or_else(|| trap("array out of bounds"))?;
    *slot = v;
    Ok(())
}
