use super::GcAllocArg;
use super::admission::{declared_array_storage, declared_gc_type};
use super::simd::{read_v128, write_v128};
use crate::arena::Arena;
use crate::canonical::CanonicalTypes;
use crate::gc::{GcArena, Object, ObjectKind};
use crate::gc_exec::{gc_descriptor_matches_raw, gc_matches_raw};
use crate::{
    CompositeType, ErrorKind, Function, GcRef, HeapType, Inst, Module, RefType, RefValue, Result,
    StorageType, V128, ValType, Value, err, range, trap,
};
use std::sync::{Arc, Mutex};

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

#[inline(always)]
fn reserve_objects_fast(
    static_object_count: usize,
    exceptions_live: usize,
    gc_live: usize,
    max_store_objects: usize,
) -> Result<()> {
    let current = static_object_count + exceptions_live + gc_live;
    if current.checked_add(1).is_none_or(|n| n > max_store_objects) {
        return Err(err(ErrorKind::ResourceLimit, "Store object budget"));
    }
    Ok(())
}

#[inline(always)]
fn read_storage_from_slots(
    storage: StorageType,
    regs: &[u64],
    off: &mut usize,
    refs: &[RefValue],
    roff: &mut usize,
) -> Value {
    match storage {
        StorageType::I8 => {
            let v = Value::I32((regs[*off] as i32) & 0xff);
            *off += 1;
            v
        }
        StorageType::I16 => {
            let v = Value::I32((regs[*off] as i32) & 0xffff);
            *off += 1;
            v
        }
        StorageType::Val(ValType::I32) => {
            let v = Value::I32(regs[*off] as u32 as i32);
            *off += 1;
            v
        }
        StorageType::Val(ValType::I64) => {
            let v = Value::I64(regs[*off] as i64);
            *off += 1;
            v
        }
        StorageType::Val(ValType::F32) => {
            let v = Value::F32(regs[*off] as u32);
            *off += 1;
            v
        }
        StorageType::Val(ValType::F64) => {
            let v = Value::F64(regs[*off]);
            *off += 1;
            v
        }
        StorageType::Val(ValType::V128) => {
            let v = Value::V128(V128(read_v128(regs, *off as u16)));
            *off += 2;
            v
        }
        StorageType::Val(ValType::Ref(_)) => {
            let v = Value::Ref(refs[*roff]);
            *roff += 1;
            v
        }
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(super) fn exec_gc_alloc(
    kind: u8,
    dst: u16,
    arg: GcAllocArg,
    inst: &Inst,
    gc: &mut GcArena,
    funcs: &Arena<Function>,
    exceptions: &Arena<crate::exceptions::Exception>,
    canonical_lock: &Mutex<CanonicalTypes>,
    max_type_work: usize,
    store_id: u64,
    static_object_count: usize,
    max_store_objects: usize,
    max_table_elements: usize,
    regs: &[u64],
    refs: &mut [RefValue],
) -> Result<()> {
    match kind {
        // 0: struct.new, 1: struct.new_default
        0 | 1 => {
            let sub = declared_gc_type(&inst.module, arg.type_idx)
                .ok_or_else(|| trap("GC type out of bounds"))?;
            let CompositeType::Struct(st) = &sub.composite else {
                return Err(trap("expected struct type"));
            };
            gc.check_payload(st.fields.len())?;
            let mut fields = Vec::new();
            fields
                .try_reserve_exact(st.fields.len())
                .map_err(|_| err(ErrorKind::ResourceLimit, "struct allocation failed"))?;
            if kind == 0 {
                let mut off = arg.a as usize;
                let mut roff = arg.b as usize;
                for f in &st.fields {
                    fields.push(read_storage_from_slots(
                        f.storage, regs, &mut off, refs, &mut roff,
                    ));
                }
            } else {
                for f in &st.fields {
                    fields.push(Value::zero(f.storage.unpacked()));
                }
            }
            let ty = *inst
                .module
                .data
                .canonical
                .get(arg.type_idx as usize)
                .ok_or_else(|| trap("missing canonical type"))?;
            reserve_objects_fast(
                static_object_count,
                exceptions.live_len(),
                gc.live(),
                max_store_objects,
            )?;
            let r = gc.allocate(
                Object {
                    ty,
                    kind: ObjectKind::Struct,
                    fields,
                    descriptor: None,
                },
                max_table_elements,
            )?;
            refs[dst as usize] = RefValue::Gc(r);
        }
        // 2: array.new, 3: array.new_default, 4: array.new_fixed
        2..=4 => {
            let storage = declared_array_storage(&inst.module, arg.type_idx)
                .ok_or_else(|| trap("expected array type"))?;
            let len = if kind == 4 {
                arg.extra as usize
            } else {
                regs[arg.b as usize] as u32 as usize
            };
            if len > max_table_elements {
                return Err(err(ErrorKind::ResourceLimit, "array length budget"));
            }
            gc.check_payload(len)?;
            let mut fields = Vec::new();
            fields
                .try_reserve_exact(len)
                .map_err(|_| err(ErrorKind::ResourceLimit, "array allocation failed"))?;
            if kind == 4 {
                let mut off = arg.a as usize;
                let mut roff = arg.b as usize;
                for _ in 0..len {
                    fields.push(read_storage_from_slots(
                        storage, regs, &mut off, refs, &mut roff,
                    ));
                }
            } else {
                let value = if kind == 2 {
                    pack_field_from_regs(arg.extra as u8, arg.a, regs, refs)
                } else {
                    Value::zero(storage.unpacked())
                };
                fields.resize(len, value);
            }
            let ty = *inst
                .module
                .data
                .canonical
                .get(arg.type_idx as usize)
                .ok_or_else(|| trap("missing canonical type"))?;
            reserve_objects_fast(
                static_object_count,
                exceptions.live_len(),
                gc.live(),
                max_store_objects,
            )?;
            let r = gc.allocate(
                Object {
                    ty,
                    kind: ObjectKind::Array,
                    fields,
                    descriptor: None,
                },
                max_table_elements,
            )?;
            refs[dst as usize] = RefValue::Gc(r);
        }
        // 5: array.new_data, 9: array.init_data
        5 | 9 => {
            let storage = declared_array_storage(&inst.module, arg.type_idx)
                .ok_or_else(|| trap("expected array type"))?;
            let segment = arg.extra as usize;
            let (from, len, dst_range) = if kind == 9 {
                let r = extract_gc_ref(refs[arg.a as usize])?;
                let at = regs[arg.b as usize] as u32 as usize;
                let from = regs[arg.c as usize] as u32 as usize;
                let len = regs[arg.d as usize] as u32 as usize;
                let target = range(at as u64, len, gc.get(r)?.fields.len())?;
                (from, len, Some((r, target)))
            } else {
                let from = regs[arg.a as usize] as u32 as usize;
                let len = regs[arg.b as usize] as u32 as usize;
                (from, len, None)
            };
            let bytes = inst
                .data_segment(segment)
                .ok_or_else(|| trap("data segment index"))?;
            let width = match storage {
                StorageType::I8 => 1,
                StorageType::I16 => 2,
                StorageType::Val(ValType::I32 | ValType::F32) => 4,
                StorageType::Val(ValType::I64 | ValType::F64) => 8,
                StorageType::Val(ValType::V128) => 16,
                _ => return Err(trap("invalid data array storage")),
            };
            let size = len
                .checked_mul(width)
                .ok_or_else(|| trap("data length overflow"))?;
            let bytes = &bytes[range(from as u64, size, bytes.len())?];
            let decode_chunk = |chunk: &[u8]| {
                let mut raw = [0u8; 16];
                raw[..width].copy_from_slice(chunk);
                let bits = u64::from_le_bytes(raw[..8].try_into().unwrap());
                match storage {
                    StorageType::I8 | StorageType::I16 | StorageType::Val(ValType::I32) => {
                        Value::I32(bits as i32)
                    }
                    StorageType::Val(ValType::I64) => Value::I64(bits as i64),
                    StorageType::Val(ValType::F32) => Value::F32(bits as u32),
                    StorageType::Val(ValType::F64) => Value::F64(bits),
                    StorageType::Val(ValType::V128) => Value::V128(V128(raw)),
                    _ => unreachable!(),
                }
            };
            if let Some((r, target)) = dst_range {
                let object = gc.get_mut(r)?;
                for (slot, chunk) in object.fields[target]
                    .iter_mut()
                    .zip(bytes.chunks_exact(width))
                {
                    *slot = decode_chunk(chunk);
                }
            } else {
                if len > max_table_elements {
                    return Err(err(ErrorKind::ResourceLimit, "array length budget"));
                }
                gc.check_payload(len)?;
                let mut values = Vec::new();
                values
                    .try_reserve_exact(len)
                    .map_err(|_| err(ErrorKind::ResourceLimit, "array allocation failed"))?;
                for chunk in bytes.chunks_exact(width) {
                    values.push(decode_chunk(chunk));
                }
                let ty = *inst
                    .module
                    .data
                    .canonical
                    .get(arg.type_idx as usize)
                    .ok_or_else(|| trap("missing canonical type"))?;
                reserve_objects_fast(
                    static_object_count,
                    exceptions.live_len(),
                    gc.live(),
                    max_store_objects,
                )?;
                let r = gc.allocate(
                    Object {
                        ty,
                        kind: ObjectKind::Array,
                        fields: values,
                        descriptor: None,
                    },
                    max_table_elements,
                )?;
                refs[dst as usize] = RefValue::Gc(r);
            }
        }
        // 6: array.new_elem, 10: array.init_elem
        6 | 10 => {
            let segment = arg.extra as usize;
            let (from, len, dst_range) = if kind == 10 {
                let r = extract_gc_ref(refs[arg.a as usize])?;
                let at = regs[arg.b as usize] as u32 as usize;
                let from = regs[arg.c as usize] as u32 as usize;
                let len = regs[arg.d as usize] as u32 as usize;
                let target = range(at as u64, len, gc.get(r)?.fields.len())?;
                (from, len, Some((r, target)))
            } else {
                let from = regs[arg.a as usize] as u32 as usize;
                let len = regs[arg.b as usize] as u32 as usize;
                (from, len, None)
            };
            let values = inst
                .elems
                .get(segment)
                .ok_or_else(|| trap("element segment index"))?
                .as_deref()
                .unwrap_or(&[]);
            let source = &values[range(from as u64, len, values.len())
                .map_err(|_| trap("out of bounds table access"))?];
            if let Some((r, target)) = dst_range {
                let object = gc.get_mut(r)?;
                object.fields[target].copy_from_slice(source);
            } else {
                if len > max_table_elements {
                    return Err(err(ErrorKind::ResourceLimit, "array length budget"));
                }
                gc.check_payload(len)?;
                let mut copied = Vec::new();
                copied
                    .try_reserve_exact(len)
                    .map_err(|_| err(ErrorKind::ResourceLimit, "array allocation failed"))?;
                copied.extend_from_slice(source);
                let ty = *inst
                    .module
                    .data
                    .canonical
                    .get(arg.type_idx as usize)
                    .ok_or_else(|| trap("missing canonical type"))?;
                reserve_objects_fast(
                    static_object_count,
                    exceptions.live_len(),
                    gc.live(),
                    max_store_objects,
                )?;
                let r = gc.allocate(
                    Object {
                        ty,
                        kind: ObjectKind::Array,
                        fields: copied,
                        descriptor: None,
                    },
                    max_table_elements,
                )?;
                refs[dst as usize] = RefValue::Gc(r);
            }
        }
        // 7: array.fill
        7 => {
            let len = regs[arg.d as usize] as u32 as usize;
            let v = pack_field_from_regs(arg.extra as u8, arg.c, regs, refs);
            let at = regs[arg.b as usize] as u32 as usize;
            let r = extract_gc_ref(refs[arg.a as usize])?;
            let object = gc.get_mut(r)?;
            let r_range = range(at as u64, len, object.fields.len())?;
            object.fields[r_range].fill(v);
        }
        // 8: array.copy
        8 => {
            let len = regs[arg.e as usize] as u32 as usize;
            let from = regs[arg.d as usize] as u32 as usize;
            let src = extract_gc_ref(refs[arg.c as usize])?;
            let to = regs[arg.b as usize] as u32 as usize;
            let dst_ref = extract_gc_ref(refs[arg.a as usize])?;
            let src_range = range(from as u64, len, gc.get(src)?.fields.len())?;
            let dst_range = range(to as u64, len, gc.get(dst_ref)?.fields.len())?;
            gc.copy_fields(src, src_range, dst_ref, dst_range)?;
        }
        // 11: struct.new_desc, 12: struct.new_default_desc
        11 | 12 => {
            let sub = declared_gc_type(&inst.module, arg.type_idx)
                .ok_or_else(|| trap("GC type out of bounds"))?;
            let descriptor_type = sub
                .descriptor
                .ok_or_else(|| trap("type has no descriptor"))?;
            let descriptor = extract_gc_ref(refs[arg.c as usize])?;
            if !gc_matches_raw(
                Some(&inst.module),
                gc,
                funcs,
                exceptions,
                canonical_lock,
                max_type_work,
                store_id,
                Value::Ref(RefValue::Gc(descriptor)),
                RefType::new(false, HeapType::ExactDefined(descriptor_type)),
            )? {
                return Err(trap("descriptor type mismatch"));
            }
            let CompositeType::Struct(st) = &sub.composite else {
                return Err(trap("expected struct type"));
            };
            gc.check_payload(st.fields.len())?;
            let mut fields = Vec::new();
            fields
                .try_reserve_exact(st.fields.len())
                .map_err(|_| err(ErrorKind::ResourceLimit, "struct allocation failed"))?;
            if kind == 11 {
                let mut off = arg.a as usize;
                let mut roff = arg.b as usize;
                for f in &st.fields {
                    fields.push(read_storage_from_slots(
                        f.storage, regs, &mut off, refs, &mut roff,
                    ));
                }
            } else {
                for f in &st.fields {
                    fields.push(Value::zero(f.storage.unpacked()));
                }
            }
            let ty = inst.module.data.canonical[arg.type_idx as usize];
            reserve_objects_fast(
                static_object_count,
                exceptions.live_len(),
                gc.live(),
                max_store_objects,
            )?;
            let r = gc.allocate(
                Object {
                    ty,
                    kind: ObjectKind::Struct,
                    fields,
                    descriptor: Some(descriptor),
                },
                max_table_elements,
            )?;
            refs[dst as usize] = RefValue::Gc(r);
        }
        _ => return Err(trap("unsupported GC instruction")),
    }
    Ok(())
}

#[inline(always)]
pub(super) fn validate_ref_fast(
    v: RefValue,
    gc: &GcArena,
    funcs: &Arena<Function>,
    exceptions: &Arena<crate::exceptions::Exception>,
    extern_objects: &Arena<(u32, Option<Arc<dyn std::any::Any + Send + Sync>>)>,
    store_id: u64,
) -> Result<()> {
    match v {
        RefValue::Func(f) => {
            if f.0.store != store_id || funcs.generation(f.0.index) != Some(f.0.generation) {
                return Err(err(ErrorKind::Host, "foreign or stale handle"));
            }
        }
        RefValue::Gc(r) | RefValue::ExternGc(r) => {
            gc.get(r)?;
        }
        RefValue::Exn(r) => {
            if r.0.store != store_id || exceptions.generation(r.0.index) != Some(r.0.generation) {
                return Err(err(ErrorKind::Host, "foreign or stale handle"));
            }
        }
        RefValue::Extern(r) | RefValue::InternalExtern(r) => {
            if r.0.store != store_id || extern_objects.generation(r.0.index) != Some(r.0.generation)
            {
                return Err(err(ErrorKind::Host, "foreign or stale handle"));
            }
        }
        RefValue::Null(_) | RefValue::I31(_) | RefValue::ExternI31(_) => {}
    }
    Ok(())
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub(super) fn exec_extern_convert(
    to_extern: bool,
    dst: u16,
    src: u16,
    gc: &GcArena,
    funcs: &Arena<Function>,
    exceptions: &Arena<crate::exceptions::Exception>,
    extern_objects: &Arena<(u32, Option<Arc<dyn std::any::Any + Send + Sync>>)>,
    store_id: u64,
    refs: &mut [RefValue],
) -> Result<()> {
    let v = refs[src as usize];
    validate_ref_fast(v, gc, funcs, exceptions, extern_objects, store_id)?;
    let converted = match (to_extern, v) {
        (false, RefValue::Null(_)) => RefValue::Null(HeapType::Any),
        (true, RefValue::Null(_)) => RefValue::Null(HeapType::Extern),
        (false, RefValue::Extern(r)) => RefValue::InternalExtern(r),
        (false, RefValue::ExternI31(n)) => RefValue::I31(n),
        (false, RefValue::ExternGc(r)) => RefValue::Gc(r),
        (true, RefValue::InternalExtern(r)) => RefValue::Extern(r),
        (true, RefValue::I31(n)) => RefValue::ExternI31(n),
        (true, RefValue::Gc(r)) => RefValue::ExternGc(r),
        _ => return Err(trap("invalid extern conversion reference")),
    };
    refs[dst as usize] = converted;
    Ok(())
}

#[inline(always)]
pub(super) fn exec_ref_get_desc(
    gc: &GcArena,
    refs: &mut [RefValue],
    dst: u16,
    src: u16,
) -> Result<()> {
    let r = extract_gc_ref(refs[src as usize])?;
    let desc = gc
        .get(r)?
        .descriptor
        .ok_or_else(|| trap("object has no descriptor"))?;
    refs[dst as usize] = RefValue::Gc(desc);
    Ok(())
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub(super) fn exec_ref_cast_op(
    kind: u8,
    dst: u16,
    src: u16,
    desc: u16,
    heap: HeapType,
    module: &Module,
    gc: &GcArena,
    funcs: &Arena<Function>,
    exceptions: &Arena<crate::exceptions::Exception>,
    canonical_lock: &Mutex<CanonicalTypes>,
    max_type_work: usize,
    store_id: u64,
    regs: &mut [u64],
    refs: &mut [RefValue],
) -> Result<()> {
    let nullable = (kind & 1) != 0;
    let mode = kind >> 1;
    let target = RefType::new(nullable, heap);
    let val = refs[src as usize];
    match mode {
        // 0: ref.test / ref.test null (also used by br_on_cast / br_on_cast_fail)
        0 => {
            let yes = gc_matches_raw(
                Some(module),
                gc,
                funcs,
                exceptions,
                canonical_lock,
                max_type_work,
                store_id,
                Value::Ref(val),
                target,
            )?;
            regs[dst as usize] = u64::from(yes);
        }
        // 1: ref.cast / ref.cast null
        1 => {
            let yes = gc_matches_raw(
                Some(module),
                gc,
                funcs,
                exceptions,
                canonical_lock,
                max_type_work,
                store_id,
                Value::Ref(val),
                target,
            )?;
            if !yes {
                return Err(trap("reference cast failed"));
            }
            refs[dst as usize] = val;
        }
        // 2: ref.cast_desc_eq / ref.cast_desc_eq null
        2 => {
            let d = extract_gc_ref(refs[desc as usize])?;
            let yes = gc_descriptor_matches_raw(
                Some(module),
                gc,
                funcs,
                exceptions,
                canonical_lock,
                max_type_work,
                store_id,
                Value::Ref(val),
                d,
                target,
            )?;
            if !yes {
                return Err(trap("descriptor cast failed"));
            }
            refs[dst as usize] = val;
        }
        // 3: br_on_cast_desc_eq / br_on_cast_desc_eq_fail test
        3 => {
            let RefValue::Gc(d) = refs[desc as usize] else {
                return Err(trap("null descriptor"));
            };
            let yes = gc_descriptor_matches_raw(
                Some(module),
                gc,
                funcs,
                exceptions,
                canonical_lock,
                max_type_work,
                store_id,
                Value::Ref(val),
                d,
                target,
            )?;
            regs[dst as usize] = u64::from(yes);
        }
        _ => return Err(trap("unsupported cast op")),
    }
    Ok(())
}
