use super::super::{GcFieldLoadKind, GcHeapTarget, Op, Res, Ty, Val};
use super::Builder;
use crate::x64::module::{GcCompositeInfo, GcStorageKind, X64Module};
use wtime_validate::{Immediate, Instruction};

pub(super) fn lower(
    b: &mut Builder,
    stack: &mut Vec<Val>,
    insn: &Instruction,
    module: &X64Module,
    imm_idx: impl Fn() -> Res<u32>,
) -> Res<()> {
    let op = insn.opcode;
    match op {
        0xfb00 => {
            // struct.new ty
            let ty = imm_idx()?;
            let n_fields = match &module.gc_type(ty).composite {
                GcCompositeInfo::Struct { fields, .. } => fields.len(),
                _ => return Err("struct.new on non-struct type".into()),
            };
            let base = stack
                .len()
                .checked_sub(n_fields)
                .ok_or("struct.new underflow")?;
            let fields = b.ir.push_pool(&stack[base..])?;
            stack.truncate(base);
            let r = b.emit(Ty::I64, Op::StructNew { ty, fields });
            stack.push(r);
        }
        0xfb01 => {
            // struct.new_default ty
            let ty = imm_idx()?;
            let r = b.emit(Ty::I64, Op::StructNewDefault(ty));
            stack.push(r);
        }
        0xfb02..=0xfb04 => {
            // struct.get / struct.get_s / struct.get_u
            let Immediate::Pair(ty, field) = insn.immediate else {
                return Err("struct.get immediate".into());
            };
            let obj = stack.pop().ok_or("struct.get obj")?;
            let sk = match &module.gc_type(ty).composite {
                GcCompositeInfo::Struct { fields, .. } => {
                    fields
                        .get(field as usize)
                        .ok_or("struct.get field out of range")?
                        .storage
                }
                _ => return Err("struct.get on non-struct type".into()),
            };
            let kind = match (op, sk) {
                (0xfb03, GcStorageKind::I8) => GcFieldLoadKind::I8S,
                (0xfb04, GcStorageKind::I8) => GcFieldLoadKind::I8U,
                (0xfb03, GcStorageKind::I16) => GcFieldLoadKind::I16S,
                (0xfb04, GcStorageKind::I16) => GcFieldLoadKind::I16U,
                _ => GcFieldLoadKind::Val(X64Module::storage_to_ty(sk)),
            };
            let r = b.emit(
                kind.ty(),
                Op::StructGet {
                    ty,
                    field,
                    kind,
                    obj,
                },
            );
            stack.push(r);
        }
        0xfb05 => {
            // struct.set ty field
            let Immediate::Pair(ty, field) = insn.immediate else {
                return Err("struct.set immediate".into());
            };
            let val = stack.pop().ok_or("struct.set val")?;
            let obj = stack.pop().ok_or("struct.set obj")?;
            b.emit_void(Op::StructSet {
                ty,
                field,
                obj,
                val,
            });
        }
        0xfb06 => {
            // array.new ty
            let ty = imm_idx()?;
            let len = stack.pop().ok_or("array.new len")?;
            let init = stack.pop().ok_or("array.new init")?;
            let r = b.emit(Ty::I64, Op::ArrayNew { ty, init, len });
            stack.push(r);
        }
        0xfb07 => {
            // array.new_default ty
            let ty = imm_idx()?;
            let len = stack.pop().ok_or("array.new_default len")?;
            let r = b.emit(Ty::I64, Op::ArrayNewDefault { ty, len });
            stack.push(r);
        }
        0xfb08 => {
            // array.new_fixed ty n
            let Immediate::Pair(ty, n) = insn.immediate else {
                return Err("array.new_fixed immediate".into());
            };
            let count = n as usize;
            let base = stack
                .len()
                .checked_sub(count)
                .ok_or("array.new_fixed underflow")?;
            let elems = b.ir.push_pool(&stack[base..])?;
            stack.truncate(base);
            let r = b.emit(Ty::I64, Op::ArrayNewFixed { ty, elems });
            stack.push(r);
        }
        0xfb09 => {
            // array.new_data ty data
            let Immediate::Pair(ty, data) = insn.immediate else {
                return Err("array.new_data immediate".into());
            };
            let len = stack.pop().ok_or("array.new_data len")?;
            let src = stack.pop().ok_or("array.new_data src")?;
            let r = b.emit(Ty::I64, Op::ArrayNewData { ty, data, src, len });
            stack.push(r);
        }
        0xfb0a => {
            // array.new_elem ty elem
            let Immediate::Pair(ty, elem) = insn.immediate else {
                return Err("array.new_elem immediate".into());
            };
            let len = stack.pop().ok_or("array.new_elem len")?;
            let src = stack.pop().ok_or("array.new_elem src")?;
            let r = b.emit(Ty::I64, Op::ArrayNewElem { ty, elem, src, len });
            stack.push(r);
        }
        0xfb0b..=0xfb0d => {
            // array.get / array.get_s / array.get_u
            let ty = imm_idx()?;
            let idx = stack.pop().ok_or("array.get idx")?;
            let arr = stack.pop().ok_or("array.get arr")?;
            let sk = match module.gc_type(ty).composite {
                GcCompositeInfo::Array { elem, .. } => elem,
                _ => return Err("array.get on non-array type".into()),
            };
            let kind = match (op, sk) {
                (0xfb0c, GcStorageKind::I8) => GcFieldLoadKind::I8S,
                (0xfb0d, GcStorageKind::I8) => GcFieldLoadKind::I8U,
                (0xfb0c, GcStorageKind::I16) => GcFieldLoadKind::I16S,
                (0xfb0d, GcStorageKind::I16) => GcFieldLoadKind::I16U,
                _ => GcFieldLoadKind::Val(X64Module::storage_to_ty(sk)),
            };
            let r = b.emit(
                kind.ty(),
                Op::ArrayGet {
                    ty,
                    kind,
                    arr,
                    idx,
                    checked: false,
                },
            );
            stack.push(r);
        }
        0xfb0e => {
            // array.set ty
            let ty = imm_idx()?;
            let val = stack.pop().ok_or("array.set val")?;
            let idx = stack.pop().ok_or("array.set idx")?;
            let arr = stack.pop().ok_or("array.set arr")?;
            b.emit_void(Op::ArraySet {
                ty,
                arr,
                idx,
                val,
                checked: false,
            });
        }
        0xfb0f => {
            // array.len
            let arr = stack.pop().ok_or("array.len arr")?;
            let r = b.emit(Ty::I32, Op::ArrayLen(arr));
            stack.push(r);
        }
        0xfb10 => {
            // array.fill ty
            let ty = imm_idx()?;
            let len = stack.pop().ok_or("array.fill len")?;
            let val = stack.pop().ok_or("array.fill val")?;
            let dst = stack.pop().ok_or("array.fill dst")?;
            let arr = stack.pop().ok_or("array.fill arr")?;
            b.emit_void(Op::ArrayFill {
                ty,
                arr,
                dst,
                val,
                len,
            });
        }
        0xfb11 => {
            // array.copy dst_ty src_ty
            let Immediate::Pair(dst_ty, src_ty) = insn.immediate else {
                return Err("array.copy immediate".into());
            };
            let len = stack.pop().ok_or("array.copy len")?;
            let src_off = stack.pop().ok_or("array.copy src_off")?;
            let src = stack.pop().ok_or("array.copy src")?;
            let dst_off = stack.pop().ok_or("array.copy dst_off")?;
            let dst = stack.pop().ok_or("array.copy dst")?;
            b.emit_void(Op::ArrayCopy {
                dst_ty,
                src_ty,
                dst,
                dst_off,
                src,
                src_off,
                len,
            });
        }
        0xfb12 => {
            // array.init_data ty data
            let Immediate::Pair(ty, data) = insn.immediate else {
                return Err("array.init_data immediate".into());
            };
            let len = stack.pop().ok_or("array.init_data len")?;
            let src = stack.pop().ok_or("array.init_data src")?;
            let dst = stack.pop().ok_or("array.init_data dst")?;
            let arr = stack.pop().ok_or("array.init_data arr")?;
            b.emit_void(Op::ArrayInitData {
                ty,
                data,
                arr,
                dst,
                src,
                len,
            });
        }
        0xfb13 => {
            // array.init_elem ty elem
            let Immediate::Pair(ty, elem) = insn.immediate else {
                return Err("array.init_elem immediate".into());
            };
            let len = stack.pop().ok_or("array.init_elem len")?;
            let src = stack.pop().ok_or("array.init_elem src")?;
            let dst = stack.pop().ok_or("array.init_elem dst")?;
            let arr = stack.pop().ok_or("array.init_elem arr")?;
            b.emit_void(Op::ArrayInitElem {
                ty,
                elem,
                arr,
                dst,
                src,
                len,
            });
        }
        0xfb14 | 0xfb15 => {
            let Immediate::Heap(ht) = insn.immediate else {
                return Err("ref.test immediate".into());
            };
            let val = stack.pop().ok_or("ref.test val")?;
            let heap = GcHeapTarget::from_heap(module, ht);
            let r = b.emit(
                Ty::I32,
                Op::RefTest {
                    val,
                    nullable: op == 0xfb15,
                    heap,
                },
            );
            stack.push(r);
        }
        0xfb16 | 0xfb17 => {
            let Immediate::Heap(ht) = insn.immediate else {
                return Err("ref.cast immediate".into());
            };
            let val = stack.pop().ok_or("ref.cast val")?;
            let heap = GcHeapTarget::from_heap(module, ht);
            let r = b.emit(
                Ty::I64,
                Op::RefCast {
                    val,
                    nullable: op == 0xfb17,
                    heap,
                },
            );
            stack.push(r);
        }
        0xfb1a => {
            let val = stack.pop().ok_or("any.convert_extern val")?;
            let r = b.emit(Ty::I64, Op::AnyConvertExtern(val));
            stack.push(r);
        }
        0xfb1b => {
            let val = stack.pop().ok_or("extern.convert_any val")?;
            let r = b.emit(Ty::I64, Op::ExternConvertAny(val));
            stack.push(r);
        }
        0xfb1c => {
            let val = stack.pop().ok_or("ref.i31 val")?;
            let r = b.emit(Ty::I64, Op::RefI31(val));
            stack.push(r);
        }
        0xfb1d => {
            let val = stack.pop().ok_or("i31.get_s val")?;
            let r = b.emit(Ty::I32, Op::I31GetS(val));
            stack.push(r);
        }
        0xfb1e => {
            let val = stack.pop().ok_or("i31.get_u val")?;
            let r = b.emit(Ty::I32, Op::I31GetU(val));
            stack.push(r);
        }
        0xfb20 => {
            // struct.new_desc ty: stack [field_0, ..., field_{n-1}, desc] -> [ref (exact ty)]
            let ty = imm_idx()?;
            let n_fields = match &module.gc_type(ty).composite {
                GcCompositeInfo::Struct {
                    fields,
                    has_descriptor: true,
                    ..
                } => fields.len(),
                _ => return Err("struct.new_desc on non-described struct type".into()),
            };
            let desc = stack.pop().ok_or("struct.new_desc desc")?;
            let base = stack
                .len()
                .checked_sub(n_fields)
                .ok_or("struct.new_desc underflow")?;
            let fields = b.ir.push_pool(&stack[base..])?;
            stack.truncate(base);
            let r = b.emit(Ty::I64, Op::StructNewDesc { ty, desc, fields });
            stack.push(r);
        }
        0xfb21 => {
            // struct.new_default_desc ty: stack [desc] -> [ref (exact ty)]
            let ty = imm_idx()?;
            let desc = stack.pop().ok_or("struct.new_default_desc desc")?;
            let r = b.emit(Ty::I64, Op::StructNewDefaultDesc { ty, desc });
            stack.push(r);
        }
        0xfb22 => {
            // ref.get_desc ty: stack [obj] -> [desc]
            let ty = imm_idx()?;
            let obj = stack.pop().ok_or("ref.get_desc obj")?;
            let r = b.emit(Ty::I64, Op::RefGetDesc { ty, obj });
            stack.push(r);
        }
        0xfb23 | 0xfb24 => {
            // ref.cast_desc_eq / ref.cast_desc_eq null: stack [val, desc] -> [val]
            let Immediate::Heap(ht) = insn.immediate else {
                return Err("ref.cast_desc_eq immediate".into());
            };
            let desc = stack.pop().ok_or("ref.cast_desc_eq desc")?;
            let val = stack.pop().ok_or("ref.cast_desc_eq val")?;
            let heap = GcHeapTarget::from_heap(module, ht);
            let r = b.emit(
                Ty::I64,
                Op::RefCastDescEq {
                    val,
                    desc,
                    nullable: op == 0xfb24,
                    heap,
                },
            );
            stack.push(r);
        }
        _ => unreachable!(),
    }
    Ok(())
}
