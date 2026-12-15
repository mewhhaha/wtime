use super::super::{AtomicRmwOp, AtomicWidth, LoadKind, Op, Res, StoreKind, Term, Ty, Val};
use super::{BuildFrame, Builder};
use crate::x64::TRAP_OOB;
use crate::x64::module::X64Module;
use wtime_validate::{Immediate, Instruction};

pub(super) fn lower(
    b: &mut Builder,
    stack: &mut Vec<Val>,
    insn: &Instruction,
    module: &X64Module,
    frames: &mut [BuildFrame],
    imm_idx: impl Fn() -> Res<u32>,
) -> Res<()> {
    let op = insn.opcode;
    match op {
        0x28..=0x35 | 0xfd00..=0xfd0a | 0xfd5c | 0xfd5d => {
            let Immediate::MemArg { memory, offset, .. } = insn.immediate else {
                return Err("load on unsupported memory".into());
            };
            let mem64 = module.mem_is_64(memory);
            let addr = stack.pop().ok_or("load addr")?;
            let kind = match op {
                0x28 => LoadKind::I32,
                0x29 => LoadKind::I64,
                0x2a => LoadKind::F32,
                0x2b => LoadKind::F64,
                0x2c => LoadKind::I32Load8S,
                0x2d => LoadKind::I32Load8U,
                0x2e => LoadKind::I32Load16S,
                0x2f => LoadKind::I32Load16U,
                0x30 => LoadKind::I64Load8S,
                0x31 => LoadKind::I64Load8U,
                0x32 => LoadKind::I64Load16S,
                0x33 => LoadKind::I64Load16U,
                0x34 => LoadKind::I64Load32S,
                0x35 => LoadKind::I64Load32U,
                0xfd00 => LoadKind::V128,
                0xfd01 => LoadKind::V128Load8x8S,
                0xfd02 => LoadKind::V128Load8x8U,
                0xfd03 => LoadKind::V128Load16x4S,
                0xfd04 => LoadKind::V128Load16x4U,
                0xfd05 => LoadKind::V128Load32x2S,
                0xfd06 => LoadKind::V128Load32x2U,
                0xfd07 => LoadKind::V128Load8Splat,
                0xfd08 => LoadKind::V128Load16Splat,
                0xfd09 => LoadKind::V128Load32Splat,
                0xfd0a => LoadKind::V128Load64Splat,
                0xfd5c => LoadKind::V128Load32Zero,
                _ => LoadKind::V128Load64Zero,
            };
            if (!mem64 && offset > u32::MAX as u64) || offset.checked_add(kind.bytes()).is_none() {
                b.emit_void(Op::Trap(TRAP_OOB));
                b.terminate(Term::Unreachable);
                frames.last_mut().unwrap().unreachable = true;
                return Ok(());
            }
            let r = if memory == 0 {
                b.emit(
                    kind.ty(),
                    Op::Load {
                        kind,
                        addr,
                        offset,
                        checked: false,
                    },
                )
            } else {
                b.emit(
                    kind.ty(),
                    Op::LoadMem {
                        mem: memory,
                        kind,
                        addr,
                        offset,
                        checked: false,
                    },
                )
            };
            stack.push(r);
        }
        0x36..=0x3e | 0xfd0b => {
            let Immediate::MemArg { memory, offset, .. } = insn.immediate else {
                return Err("store on unsupported memory".into());
            };
            let mem64 = module.mem_is_64(memory);
            let val = stack.pop().ok_or("store val")?;
            let addr = stack.pop().ok_or("store addr")?;
            let kind = match op {
                0x36 | 0x3e => StoreKind::I32,
                0x37 => StoreKind::I64,
                0x38 => StoreKind::F32,
                0x39 => StoreKind::F64,
                0x3a | 0x3c => StoreKind::I8,
                0x3b | 0x3d => StoreKind::I16,
                _ => StoreKind::V128,
            };
            if (!mem64 && offset > u32::MAX as u64) || offset.checked_add(kind.bytes()).is_none() {
                b.emit_void(Op::Trap(TRAP_OOB));
                b.terminate(Term::Unreachable);
                frames.last_mut().unwrap().unreachable = true;
                return Ok(());
            }
            if memory == 0 {
                b.emit_void(Op::Store {
                    kind,
                    addr,
                    val,
                    offset,
                    checked: false,
                });
            } else {
                b.emit_void(Op::StoreMem {
                    mem: memory,
                    kind,
                    addr,
                    val,
                    offset,
                });
            }
        }
        0xfd54..=0xfd5b => {
            let (memory, offset, lane) = match &insn.immediate {
                Immediate::MemLane {
                    memory,
                    offset,
                    lane,
                    ..
                } => (*memory, *offset, *lane),
                Immediate::Bytes(bs) if bs.len() == 17 => {
                    let off = u64::from_le_bytes(bs[4..12].try_into().unwrap());
                    let mem = u32::from_le_bytes(bs[12..16].try_into().unwrap());
                    (mem, off, bs[16])
                }
                _ => return Err("simd lane load/store on unsupported memory".into()),
            };
            let mem64 = module.mem_is_64(memory);
            let width: u8 = match (op - 0xfd54) % 4 {
                0 => 1,
                1 => 2,
                2 => 4,
                _ => 8,
            };
            let vec = stack.pop().ok_or("simd lane vec")?;
            let addr = stack.pop().ok_or("simd lane addr")?;
            if (!mem64 && offset > u32::MAX as u64)
                || offset.checked_add(u64::from(width)).is_none()
            {
                b.emit_void(Op::Trap(TRAP_OOB));
                b.terminate(Term::Unreachable);
                frames.last_mut().unwrap().unreachable = true;
                return Ok(());
            }
            if op <= 0xfd57 {
                let r = if memory == 0 {
                    b.emit(
                        Ty::V128,
                        Op::V128LoadLane {
                            width,
                            addr,
                            vec,
                            offset,
                            lane,
                            checked: false,
                        },
                    )
                } else {
                    b.emit(
                        Ty::V128,
                        Op::V128LoadLaneMem {
                            mem: memory,
                            width,
                            addr,
                            vec,
                            offset,
                            lane,
                        },
                    )
                };
                stack.push(r);
            } else if memory == 0 {
                b.emit_void(Op::V128StoreLane {
                    width,
                    addr,
                    vec,
                    offset,
                    lane,
                    checked: false,
                });
            } else {
                b.emit_void(Op::V128StoreLaneMem {
                    mem: memory,
                    width,
                    addr,
                    vec,
                    offset,
                    lane,
                });
            }
        }
        0x3f => {
            let mem = match insn.immediate {
                Immediate::Index(m) => m,
                Immediate::None => 0,
                _ => return Err("memory.size immediate".into()),
            };
            let mem64 = module.mem_is_64(mem);
            let addr_ty = if mem64 { Ty::I64 } else { Ty::I32 };
            let v = if mem == 0 {
                if b.const_fold
                    && let Some(bytes) = module.fixed32
                {
                    let pages = bytes >> module.memory_page_size_log2;
                    if mem64 {
                        b.const_i64(pages as i64)
                    } else {
                        b.const_i32(pages as i32)
                    }
                } else {
                    b.emit(addr_ty, Op::MemSize)
                }
            } else {
                b.emit(addr_ty, Op::MemSizeIdx(mem))
            };
            stack.push(v);
        }
        0x40 => {
            let mem = match insn.immediate {
                Immediate::Index(m) => m,
                Immediate::None => 0,
                _ => return Err("memory.grow immediate".into()),
            };
            let addr_ty = if module.mem_is_64(mem) {
                Ty::I64
            } else {
                Ty::I32
            };
            let delta = stack.pop().ok_or("memory.grow")?;
            let v = if mem == 0 {
                b.emit(addr_ty, Op::MemGrow(delta))
            } else {
                b.emit(addr_ty, Op::MemGrowIdx { mem, delta })
            };
            stack.push(v);
        }
        0xfc08 => {
            let Immediate::Pair(data, mem) = insn.immediate else {
                return Err("memory.init immediate".into());
            };
            let len = stack.pop().ok_or("minit len")?;
            let src = stack.pop().ok_or("minit src")?;
            let dst = stack.pop().ok_or("minit dst")?;
            b.emit_void(Op::MemInit {
                data,
                mem,
                dst,
                src,
                len,
            });
        }
        0xfc09 => {
            let data = imm_idx()?;
            b.emit_void(Op::DataDrop(data));
        }
        0xfc0a => {
            let (dst_mem, src_mem) = match insn.immediate {
                Immediate::Pair(d, s) => (d, s),
                Immediate::None => (0, 0),
                _ => return Err("memory.copy immediate".into()),
            };
            let len = stack.pop().ok_or("mcopy len")?;
            let src = stack.pop().ok_or("mcopy src")?;
            let dst = stack.pop().ok_or("mcopy dst")?;
            if dst_mem == 0 && src_mem == 0 {
                let const_len = if module.memory64 {
                    b.as_i64(len).map(|c| c as u64)
                } else {
                    b.as_i32(len).map(|c| u64::from(c as u32))
                };
                if let Some(c) = const_len
                    && c <= 128
                {
                    b.emit_void(Op::MemCopyConst {
                        dst,
                        src,
                        len: c as u32,
                        dst_checked: false,
                        src_checked: false,
                    });
                } else {
                    b.emit_void(Op::MemCopy { dst, src, len });
                }
            } else {
                b.emit_void(Op::MemCopyIdx {
                    dst_mem,
                    src_mem,
                    dst,
                    src,
                    len,
                });
            }
        }
        0xfc0b => {
            let mem = match insn.immediate {
                Immediate::Index(m) => m,
                Immediate::None => 0,
                _ => return Err("memory.fill immediate".into()),
            };
            let len = stack.pop().ok_or("mfill len")?;
            let val = stack.pop().ok_or("mfill val")?;
            let dst = stack.pop().ok_or("mfill dst")?;
            if mem == 0 {
                let const_len = if module.memory64 {
                    b.as_i64(len).map(|c| c as u64)
                } else {
                    b.as_i32(len).map(|c| u64::from(c as u32))
                };
                if let Some(c) = const_len
                    && c <= 128
                {
                    b.emit_void(Op::MemFillConst {
                        dst,
                        val,
                        len: c as u32,
                        checked: false,
                    });
                } else {
                    b.emit_void(Op::MemFill { dst, val, len });
                }
            } else {
                b.emit_void(Op::MemFillIdx { mem, dst, val, len });
            }
        }
        0xfc0c => {
            let Immediate::Pair(elem, table) = insn.immediate else {
                return Err("table.init immediate".into());
            };
            let len = stack.pop().ok_or("tinit len")?;
            let src = stack.pop().ok_or("tinit src")?;
            let dst = stack.pop().ok_or("tinit dst")?;
            b.emit_void(Op::TableInit {
                elem,
                table,
                dst,
                src,
                len,
            });
        }
        0xfc0d => {
            let elem = imm_idx()?;
            b.emit_void(Op::ElemDrop(elem));
        }
        0xfc0e => {
            let Immediate::Pair(dst_table, src_table) = insn.immediate else {
                return Err("table.copy immediate".into());
            };
            let len = stack.pop().ok_or("tcopy len")?;
            let src = stack.pop().ok_or("tcopy src")?;
            let dst = stack.pop().ok_or("tcopy dst")?;
            b.emit_void(Op::TableCopy {
                dst_table,
                src_table,
                dst,
                src,
                len,
            });
        }
        0xfc0f => {
            let table = imm_idx()?;
            let delta = stack.pop().ok_or("tgrow delta")?;
            let init = stack.pop().ok_or("tgrow init")?;
            let rty = if module.table_is_64(table) {
                Ty::I64
            } else {
                Ty::I32
            };
            let r = b.emit(rty, Op::TableGrow { table, init, delta });
            stack.push(r);
        }
        0xfc10 => {
            let table = imm_idx()?;
            let t64 = module.table_is_64(table);
            let r = if b.const_fold && !module.dyn_tables.contains_key(&table) {
                let len = *module
                    .table_lens
                    .get(table as usize)
                    .ok_or("table.size index")?;
                if t64 {
                    b.const_i64(i64::from(len))
                } else {
                    b.const_i32(len as i32)
                }
            } else {
                b.emit(if t64 { Ty::I64 } else { Ty::I32 }, Op::TableSize(table))
            };
            stack.push(r);
        }
        0xfc11 => {
            let table = imm_idx()?;
            let len = stack.pop().ok_or("tfill len")?;
            let val = stack.pop().ok_or("tfill val")?;
            let dst = stack.pop().ok_or("tfill dst")?;
            b.emit_void(Op::TableFill {
                table,
                dst,
                val,
                len,
            });
        }
        // ---- Wasm Threads / Atomics (`0xfe00..=0xfe03`, `0xfe10..=0xfe4e`) ----
        0xfe03 => {
            b.emit_void(Op::AtomicFence);
        }
        0xfe00 => {
            let Immediate::MemArg { offset, memory, .. } = insn.immediate else {
                return Err("memory.atomic.notify immediate".into());
            };
            let count = stack.pop().ok_or("atomic.notify count")?;
            let addr = stack.pop().ok_or("atomic.notify addr")?;
            let r = b.emit(
                Ty::I32,
                Op::AtomicNotify {
                    mem: memory,
                    addr,
                    count,
                    offset,
                },
            );
            stack.push(r);
        }
        0xfe01 | 0xfe02 => {
            let Immediate::MemArg { offset, memory, .. } = insn.immediate else {
                return Err("memory.atomic.wait immediate".into());
            };
            let timeout = stack.pop().ok_or("atomic.wait timeout")?;
            let expected = stack.pop().ok_or("atomic.wait expected")?;
            let addr = stack.pop().ok_or("atomic.wait addr")?;
            let r = b.emit(
                Ty::I32,
                Op::AtomicWait {
                    mem: memory,
                    is_64: op == 0xfe02,
                    addr,
                    expected,
                    timeout,
                    offset,
                },
            );
            stack.push(r);
        }
        0xfe10..=0xfe4e => {
            let Immediate::MemArg { offset, memory, .. } = insn.immediate else {
                return Err("atomic memarg immediate".into());
            };
            let n = op - 0xfe10;
            let group = n / 7;
            let lane = n % 7;
            let res_ty = if matches!(lane, 0 | 2 | 3) {
                Ty::I32
            } else {
                Ty::I64
            };
            let width = match lane {
                2 | 4 => AtomicWidth::B1,
                3 | 5 => AtomicWidth::B2,
                0 | 6 => AtomicWidth::B4,
                _ => AtomicWidth::B8,
            };
            match group {
                0 => {
                    let addr = stack.pop().ok_or("atomic.load addr")?;
                    let r = b.emit(
                        res_ty,
                        Op::AtomicLoad {
                            mem: memory,
                            width,
                            res_ty,
                            addr,
                            offset,
                        },
                    );
                    stack.push(r);
                }
                1 => {
                    let val = stack.pop().ok_or("atomic.store val")?;
                    let addr = stack.pop().ok_or("atomic.store addr")?;
                    b.emit_void(Op::AtomicStore {
                        mem: memory,
                        width,
                        addr,
                        val,
                        offset,
                    });
                }
                2..=7 => {
                    let rmw_op = match group {
                        2 => AtomicRmwOp::Add,
                        3 => AtomicRmwOp::Sub,
                        4 => AtomicRmwOp::And,
                        5 => AtomicRmwOp::Or,
                        6 => AtomicRmwOp::Xor,
                        _ => AtomicRmwOp::Xchg,
                    };
                    let val = stack.pop().ok_or("atomic.rmw val")?;
                    let addr = stack.pop().ok_or("atomic.rmw addr")?;
                    let r = b.emit(
                        res_ty,
                        Op::AtomicRmw {
                            mem: memory,
                            op: rmw_op,
                            width,
                            res_ty,
                            addr,
                            val,
                            offset,
                        },
                    );
                    stack.push(r);
                }
                _ => {
                    let replacement = stack.pop().ok_or("atomic.cmpxchg replacement")?;
                    let expected = stack.pop().ok_or("atomic.cmpxchg expected")?;
                    let addr = stack.pop().ok_or("atomic.cmpxchg addr")?;
                    let r = b.emit(
                        res_ty,
                        Op::AtomicCmpxchg {
                            mem: memory,
                            width,
                            res_ty,
                            addr,
                            expected,
                            replacement,
                            offset,
                        },
                    );
                    stack.push(r);
                }
            }
        }
        _ => unreachable!(),
    }
    Ok(())
}
