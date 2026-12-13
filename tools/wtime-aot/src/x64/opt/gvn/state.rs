//! Scoped GVN state, canonical expression keys, GC type/alias queries, and reusable Stage 2 scratch.

use super::super::cfg::CfgCache;
use super::super::{HashMap, ModuleEffects, fx_map};
use crate::x64::ir::{
    CmpBranchKind, CmpOp, FloatBinOp, FloatUnOp, Inst, IntBinOp, LoadKind, Op, OptIrScratch,
    SimdLaneKind, SimdSplatKind, StoreKind, TruncOp, Ty, Val,
};
use crate::x64::module::X64Module;

// ============================================================================
// 5. Dominator GVN/CSE + Global/Table/Load CSE + Cross-Block BCE + Wrap-Safe Addr Folding
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum GvnKey {
    ConstF32(u32),
    ConstF64(u64),
    I32Eqz(Val),
    I64Eqz(Val),
    I32Clz(Val),
    I32Ctz(Val),
    I32Popcnt(Val),
    I64Clz(Val),
    I64Ctz(Val),
    I64Popcnt(Val),
    I32WrapI64(Val),
    I64ExtendI32S(Val),
    I64ExtendI32U(Val),
    I32Extend8S(Val),
    I32Extend16S(Val),
    I64Extend8S(Val),
    I64Extend16S(Val),
    I64Extend32S(Val),
    I32Bin(IntBinOp, Val, Val),
    I64Bin(IntBinOp, Val, Val),
    I32BinImm(IntBinOp, Val, i32),
    I64BinImm(IntBinOp, Val, i32),
    I32Cmp(CmpOp, Val, Val),
    I32CmpImm(CmpOp, Val, i32),
    I64Cmp(CmpOp, Val, Val),
    I64CmpImm(CmpOp, Val, i32),
    F32Cmp(CmpOp, Val, Val),
    F64Cmp(CmpOp, Val, Val),
    F32Un(FloatUnOp, Val),
    F64Un(FloatUnOp, Val),
    F32Bin(FloatBinOp, Val, Val),
    F64Bin(FloatBinOp, Val, Val),
    F32DemoteF64(Val),
    F64PromoteF32(Val),
    F32ConvertI32S(Val),
    F32ConvertI32U(Val),
    F32ConvertI64S(Val),
    F32ConvertI64U(Val),
    F64ConvertI32S(Val),
    F64ConvertI32U(Val),
    F64ConvertI64S(Val),
    F64ConvertI64U(Val),
    I32ReinterpretF32(Val),
    I64ReinterpretF64(Val),
    F32ReinterpretI32(Val),
    F64ReinterpretI64(Val),
    TruncSat(TruncOp, Val),
    Select(Val, Val, Val),
    V128Splat(SimdSplatKind, Val),
    V128ReplaceLane(SimdLaneKind, Val, Val, u8),
    V128Un(u16, Val),
    RefEq(Val, Val),
    RefTest(Val, bool, crate::x64::ir::GcHeapTarget),
    I31GetS(Val),
    I31GetU(Val),
    ArrayLen(Val),
    FuncRef(u32),
}

/// Separate GC-only GVN keys so `GvnKey` stays compact (`<= 16` bytes) for scalar/SIMD GVN.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum GcGvnKey {
    RefCast(Val, bool, crate::x64::ir::GcHeapTarget),
    ImmArrayGet(u32, crate::x64::ir::GcFieldLoadKind, Val, Val, u32),
    ImmArrayGetConst(u32, crate::x64::ir::GcFieldLoadKind, Val, i32, u32),
    ImmStructGet(u32, u32, crate::x64::ir::GcFieldLoadKind, Val),
    MutStructGet(u32, u32, crate::x64::ir::GcFieldLoadKind, Val, u64, u32),
    RefGetDesc(Val, u32),
}

const _: () = assert!(std::mem::size_of::<GvnKey>() <= 16);

/// Compact summary of defining instructions actually inspected by GVN pattern matchers
/// (`<= 16` bytes vs 48 bytes for `Option<Op>`).
#[derive(Clone, Copy, Default)]
pub(super) enum GvnDefOp {
    #[default]
    None,
    ConstI32(i32),
    I32Eqz(Val),
    I64Eqz(Val),
    I32WrapI64(Val),
    I64ExtendI32U(Val),
    I64ExtendI32S(Val),
    I32BinImm(IntBinOp, Val, i32),
    I64BinImm(IntBinOp, Val, i32),
    I64Bin(IntBinOp, Val, Val),
    I32Cmp(CmpOp, Val, Val),
    I32CmpImm(CmpOp, Val, i32),
    Load8U,
    Load16U,
    /// `CmpSelect` clamping `a` with register `b` (`min_u(a, b) <=u a`).
    CmpSelectMinU(Val),
    /// `CmpSelect` clamping `a` against `imm` with fallback `other` (`const(other) <= imm`).
    CmpSelectMinUImm {
        a: Val,
        other: Val,
        imm: u32,
    },
    V128UnExtend8To16Low(Val),
    V128ReplaceLaneI32x4 {
        v: Val,
        x: Val,
        lane: u8,
    },
    V128SplatI32x4(Val),
    V128ExtractLaneI8x16U {
        v: Val,
        lane: u8,
    },
    StructNewDefault,
    ArrayNewFixed(u32),
    RefTest {
        val: Val,
        nullable: bool,
        heap: crate::x64::ir::GcHeapTarget,
    },
    RefTestDescEq {
        val: Val,
        nullable: bool,
        heap: crate::x64::ir::GcHeapTarget,
    },
}

const _: () = assert!(std::mem::size_of::<GvnDefOp>() <= 16);

impl GvnDefOp {
    #[inline]
    pub(super) fn from_op(op: Op) -> Self {
        match op {
            Op::ConstI32(c) => Self::ConstI32(c),
            Op::I32Eqz(v) => Self::I32Eqz(v),
            Op::I64Eqz(v) => Self::I64Eqz(v),
            Op::I32WrapI64(v) => Self::I32WrapI64(v),
            Op::I64ExtendI32U(v) => Self::I64ExtendI32U(v),
            Op::I64ExtendI32S(v) => Self::I64ExtendI32S(v),
            Op::I32BinImm(bop, a, imm) => Self::I32BinImm(bop, a, imm),
            Op::I64BinImm(bop, a, imm) => Self::I64BinImm(bop, a, imm),
            Op::I64Bin(bop, a, b) => Self::I64Bin(bop, a, b),
            Op::I32Cmp(cop, a, b) => Self::I32Cmp(cop, a, b),
            Op::I32CmpImm(cop, a, imm) => Self::I32CmpImm(cop, a, imm),
            Op::Load {
                kind: LoadKind::I32Load8U,
                ..
            } => Self::Load8U,
            Op::Load {
                kind: LoadKind::I32Load16U,
                ..
            } => Self::Load16U,
            Op::CmpSelect { kind, a, b, tv, fv } => match kind {
                CmpBranchKind::I32Imm(CmpOp::LtU | CmpOp::LeU, imm) if tv == a => {
                    Self::CmpSelectMinUImm {
                        a,
                        other: fv,
                        imm: imm as u32,
                    }
                }
                CmpBranchKind::I32Imm(CmpOp::GtU | CmpOp::GeU, imm) if fv == a => {
                    Self::CmpSelectMinUImm {
                        a,
                        other: tv,
                        imm: imm as u32,
                    }
                }
                CmpBranchKind::I32(CmpOp::LtU | CmpOp::LeU) if tv == a && fv == b => {
                    Self::CmpSelectMinU(a)
                }
                CmpBranchKind::I32(CmpOp::GtU | CmpOp::GeU) if tv == b && fv == a => {
                    Self::CmpSelectMinU(a)
                }
                _ => Self::None,
            },
            Op::V128Un { op: 0xfd89, a } => Self::V128UnExtend8To16Low(a),
            Op::V128ReplaceLane {
                kind: SimdLaneKind::I32x4,
                v,
                x,
                lane,
            } => Self::V128ReplaceLaneI32x4 { v, x, lane },
            Op::V128Splat {
                kind: SimdSplatKind::I32x4,
                val,
            } => Self::V128SplatI32x4(val),
            Op::V128ExtractLane {
                kind: SimdLaneKind::I8x16U,
                v,
                lane,
            } => Self::V128ExtractLaneI8x16U { v, lane },
            Op::StructNewDefault(_) | Op::StructNewDefaultDesc { .. } => Self::StructNewDefault,
            Op::ArrayNewFixed { elems, .. } => Self::ArrayNewFixed(elems.len),
            Op::RefTest {
                val,
                nullable,
                heap,
            } => Self::RefTest {
                val,
                nullable,
                heap,
            },
            Op::RefTestDescEq {
                val,
                nullable,
                heap,
                ..
            } => Self::RefTestDescEq {
                val,
                nullable,
                heap,
            },
            _ => Self::None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum GcExactType {
    Null,
    I31,
    Concrete(u32),
}

#[inline]
fn gc_root_canon_id(module: &X64Module, ty: u32) -> u32 {
    let gt = module.gc_type(ty);
    if gt.display[0] != u32::MAX {
        gt.display[0]
    } else {
        gt.canon_id
    }
}

#[inline]
fn gc_canon_is_subtype_of(module: &X64Module, sub_cid: u32, sup_cid: u32) -> bool {
    if sub_cid == sup_cid {
        return true;
    }
    let Some(sub) = module.gc_canon_types.get(sub_cid as usize) else {
        return false;
    };
    let Some(sup) = module.gc_canon_types.get(sup_cid as usize) else {
        return false;
    };
    let sup_depth = sup.depth as usize;
    if sup_depth >= sub.depth as usize {
        return false;
    }
    if sup_depth < sub.display.len() {
        sub.display[sup_depth] == sup_cid
    } else {
        sub.supertypes_all.get(sup_depth).copied() == Some(sup_cid)
    }
}

/// Returns `true` iff every non-null value matching `sub` also matches `sup`.
fn gc_heap_implies(
    module: &X64Module,
    sub: crate::x64::ir::GcHeapTarget,
    sup: crate::x64::ir::GcHeapTarget,
) -> bool {
    use crate::x64::ir::GcHeapTarget;
    use crate::x64::module::GcCompositeInfo;
    if sub == sup {
        return true;
    }
    match (sub, sup) {
        (
            GcHeapTarget::None,
            GcHeapTarget::Any
            | GcHeapTarget::Eq
            | GcHeapTarget::I31
            | GcHeapTarget::Struct
            | GcHeapTarget::Array,
        ) => true,
        (GcHeapTarget::None, GcHeapTarget::Concrete { is_func: false, .. }) => true,
        (GcHeapTarget::NoFunc, GcHeapTarget::Func) => true,
        (GcHeapTarget::NoFunc, GcHeapTarget::Concrete { is_func: true, .. }) => true,
        (GcHeapTarget::NoExtern, GcHeapTarget::Extern) => true,
        (GcHeapTarget::NoExn, GcHeapTarget::Exn) => true,
        (GcHeapTarget::NoCont, GcHeapTarget::Cont | GcHeapTarget::ConcreteCont { .. }) => true,
        (GcHeapTarget::ConcreteCont { .. }, GcHeapTarget::Cont) => true,
        (
            GcHeapTarget::ConcreteCont {
                canon_id: tc,
                exact: te,
            },
            GcHeapTarget::ConcreteCont {
                canon_id: uc,
                exact: ue,
            },
        ) => {
            if ue {
                tc == uc
                    && (te
                        || module
                            .gc_canon_types
                            .get(tc as usize)
                            .is_some_and(|gt| gt.is_final))
            } else {
                gc_canon_is_subtype_of(module, tc, uc)
            }
        }
        (
            GcHeapTarget::Eq | GcHeapTarget::I31 | GcHeapTarget::Struct | GcHeapTarget::Array,
            GcHeapTarget::Any | GcHeapTarget::Eq,
        ) => true,
        (GcHeapTarget::Concrete { is_func: false, .. }, GcHeapTarget::Any | GcHeapTarget::Eq) => {
            true
        }
        (GcHeapTarget::Concrete { is_func: true, .. }, GcHeapTarget::Func) => true,
        (GcHeapTarget::Concrete { canon_id, .. }, GcHeapTarget::Struct) => module
            .gc_canon_types
            .get(canon_id as usize)
            .is_some_and(|gt| matches!(gt.composite, GcCompositeInfo::Struct { .. })),
        (GcHeapTarget::Concrete { canon_id, .. }, GcHeapTarget::Array) => module
            .gc_canon_types
            .get(canon_id as usize)
            .is_some_and(|gt| matches!(gt.composite, GcCompositeInfo::Array { .. })),
        (
            GcHeapTarget::Concrete {
                canon_id: tc,
                exact: te,
                ..
            },
            GcHeapTarget::Concrete {
                canon_id: uc,
                exact: ue,
                ..
            },
        ) => {
            if ue {
                tc == uc
                    && (te
                        || module
                            .gc_canon_types
                            .get(tc as usize)
                            .is_some_and(|gt| gt.is_final))
            } else {
                gc_canon_is_subtype_of(module, tc, uc)
            }
        }
        _ => false,
    }
}

/// Returns `true` iff NO non-null runtime value can simultaneously satisfy `a` and `b`.
fn gc_heap_disjoint(
    module: &X64Module,
    a: crate::x64::ir::GcHeapTarget,
    b: crate::x64::ir::GcHeapTarget,
) -> bool {
    use crate::x64::ir::GcHeapTarget;
    use crate::x64::module::GcCompositeInfo;
    match (a, b) {
        (
            GcHeapTarget::None
            | GcHeapTarget::NoFunc
            | GcHeapTarget::NoExtern
            | GcHeapTarget::NoExn
            | GcHeapTarget::NoCont,
            _,
        )
        | (
            _,
            GcHeapTarget::None
            | GcHeapTarget::NoFunc
            | GcHeapTarget::NoExtern
            | GcHeapTarget::NoExn
            | GcHeapTarget::NoCont,
        ) => true,
        (
            GcHeapTarget::I31,
            GcHeapTarget::Struct | GcHeapTarget::Array | GcHeapTarget::Concrete { .. },
        )
        | (
            GcHeapTarget::Struct | GcHeapTarget::Array | GcHeapTarget::Concrete { .. },
            GcHeapTarget::I31,
        ) => true,
        (GcHeapTarget::Struct, GcHeapTarget::Array)
        | (GcHeapTarget::Array, GcHeapTarget::Struct) => true,
        (GcHeapTarget::Concrete { canon_id, .. }, GcHeapTarget::Struct)
        | (GcHeapTarget::Struct, GcHeapTarget::Concrete { canon_id, .. }) => module
            .gc_canon_types
            .get(canon_id as usize)
            .is_some_and(|gt| !matches!(gt.composite, GcCompositeInfo::Struct { .. })),
        (GcHeapTarget::Concrete { canon_id, .. }, GcHeapTarget::Array)
        | (GcHeapTarget::Array, GcHeapTarget::Concrete { canon_id, .. }) => module
            .gc_canon_types
            .get(canon_id as usize)
            .is_some_and(|gt| !matches!(gt.composite, GcCompositeInfo::Array { .. })),
        (
            GcHeapTarget::Concrete {
                canon_id: tc,
                exact: te,
                ..
            },
            GcHeapTarget::Concrete {
                canon_id: uc,
                exact: ue,
                ..
            },
        ) => {
            if te && ue {
                tc != uc
            } else if te {
                !gc_canon_is_subtype_of(module, tc, uc)
            } else if ue {
                !gc_canon_is_subtype_of(module, uc, tc)
            } else {
                !gc_canon_is_subtype_of(module, tc, uc) && !gc_canon_is_subtype_of(module, uc, tc)
            }
        }
        _ => false,
    }
}

pub(in crate::x64::opt) fn eval_gc_concrete_ref_test(
    module: &X64Module,
    cid: u32,
    req_heap: crate::x64::ir::GcHeapTarget,
) -> bool {
    use crate::x64::ir::GcHeapTarget;
    use crate::x64::module::GcCompositeInfo;
    match req_heap {
        GcHeapTarget::Any | GcHeapTarget::Eq => true,
        GcHeapTarget::None | GcHeapTarget::I31 => false,
        GcHeapTarget::Struct => matches!(
            module.gc_canon_types[cid as usize].composite,
            GcCompositeInfo::Struct { .. }
        ),
        GcHeapTarget::Array => matches!(
            module.gc_canon_types[cid as usize].composite,
            GcCompositeInfo::Array { .. }
        ),
        GcHeapTarget::Concrete {
            canon_id: target_cid,
            exact: target_exact,
            ..
        } => {
            if target_exact {
                cid == target_cid
            } else {
                gc_canon_is_subtype_of(module, cid, target_cid)
            }
        }
        _ => false,
    }
}

pub(super) fn canonical_gvn_key(op: Op) -> Option<GvnKey> {
    let comm_int = |bop: IntBinOp, a: Val, b: Val| -> (Val, Val) {
        if matches!(
            bop,
            IntBinOp::Add
                | IntBinOp::Mul
                | IntBinOp::MulHiS
                | IntBinOp::MulHiU
                | IntBinOp::And
                | IntBinOp::Or
                | IntBinOp::Xor
        ) && a.0 > b.0
        {
            (b, a)
        } else {
            (a, b)
        }
    };
    let comm_cmp = |cop: CmpOp, a: Val, b: Val| -> (Val, Val) {
        if matches!(cop, CmpOp::Eq | CmpOp::Ne) && a.0 > b.0 {
            (b, a)
        } else {
            (a, b)
        }
    };
    Some(match op {
        // Deliberately DO NOT GVN integer constants or +0.0 floats across blocks: rematerializing
        // `xor r, r` / `mov r, imm` / `xorps` is vastly cheaper than holding a register or spill across loops!
        Op::ConstF32(c) if c != 0 => GvnKey::ConstF32(c),
        Op::ConstF64(c) if c != 0 => GvnKey::ConstF64(c),
        Op::I32Eqz(a) => GvnKey::I32Eqz(a),
        Op::I64Eqz(a) => GvnKey::I64Eqz(a),
        Op::I32Clz(a) => GvnKey::I32Clz(a),
        Op::I32Ctz(a) => GvnKey::I32Ctz(a),
        Op::I32Popcnt(a) => GvnKey::I32Popcnt(a),
        Op::I64Clz(a) => GvnKey::I64Clz(a),
        Op::I64Ctz(a) => GvnKey::I64Ctz(a),
        Op::I64Popcnt(a) => GvnKey::I64Popcnt(a),
        Op::I32WrapI64(a) => GvnKey::I32WrapI64(a),
        Op::I64ExtendI32S(a) => GvnKey::I64ExtendI32S(a),
        Op::I64ExtendI32U(a) => GvnKey::I64ExtendI32U(a),
        Op::I32Extend8S(a) => GvnKey::I32Extend8S(a),
        Op::I32Extend16S(a) => GvnKey::I32Extend16S(a),
        Op::I64Extend8S(a) => GvnKey::I64Extend8S(a),
        Op::I64Extend16S(a) => GvnKey::I64Extend16S(a),
        Op::I64Extend32S(a) => GvnKey::I64Extend32S(a),
        Op::I32Bin(bop, a, b)
            if !matches!(
                bop,
                IntBinOp::DivS | IntBinOp::DivU | IntBinOp::RemS | IntBinOp::RemU
            ) =>
        {
            let (x, y) = comm_int(bop, a, b);
            GvnKey::I32Bin(bop, x, y)
        }
        Op::I64Bin(bop, a, b)
            if !matches!(
                bop,
                IntBinOp::DivS | IntBinOp::DivU | IntBinOp::RemS | IntBinOp::RemU
            ) =>
        {
            let (x, y) = comm_int(bop, a, b);
            GvnKey::I64Bin(bop, x, y)
        }
        Op::I32BinImm(bop, a, imm) if !op.has_side_effect() => GvnKey::I32BinImm(bop, a, imm),
        Op::I64BinImm(bop, a, imm) if !op.has_side_effect() => GvnKey::I64BinImm(bop, a, imm),
        Op::I32Cmp(cop, a, b) => {
            let (x, y) = comm_cmp(cop, a, b);
            GvnKey::I32Cmp(cop, x, y)
        }
        Op::I32CmpImm(cop, a, imm) => GvnKey::I32CmpImm(cop, a, imm),
        Op::I64Cmp(cop, a, b) => {
            let (x, y) = comm_cmp(cop, a, b);
            GvnKey::I64Cmp(cop, x, y)
        }
        Op::I64CmpImm(cop, a, imm) => GvnKey::I64CmpImm(cop, a, imm),
        Op::F32Cmp(cop, a, b) => {
            let (x, y) = comm_cmp(cop, a, b);
            GvnKey::F32Cmp(cop, x, y)
        }
        Op::F64Cmp(cop, a, b) => {
            let (x, y) = comm_cmp(cop, a, b);
            GvnKey::F64Cmp(cop, x, y)
        }
        Op::F32Un(u, a) => GvnKey::F32Un(u, a),
        Op::F64Un(u, a) => GvnKey::F64Un(u, a),
        Op::F32Bin(bop, a, b) => GvnKey::F32Bin(bop, a, b),
        Op::F64Bin(bop, a, b) => GvnKey::F64Bin(bop, a, b),
        Op::F32DemoteF64(a) => GvnKey::F32DemoteF64(a),
        Op::F64PromoteF32(a) => GvnKey::F64PromoteF32(a),
        Op::F32ConvertI32S(a) => GvnKey::F32ConvertI32S(a),
        Op::F32ConvertI32U(a) => GvnKey::F32ConvertI32U(a),
        Op::F32ConvertI64S(a) => GvnKey::F32ConvertI64S(a),
        Op::F32ConvertI64U(a) => GvnKey::F32ConvertI64U(a),
        Op::F64ConvertI32S(a) => GvnKey::F64ConvertI32S(a),
        Op::F64ConvertI32U(a) => GvnKey::F64ConvertI32U(a),
        Op::F64ConvertI64S(a) => GvnKey::F64ConvertI64S(a),
        Op::F64ConvertI64U(a) => GvnKey::F64ConvertI64U(a),
        Op::I32ReinterpretF32(a) => GvnKey::I32ReinterpretF32(a),
        Op::I64ReinterpretF64(a) => GvnKey::I64ReinterpretF64(a),
        Op::F32ReinterpretI32(a) => GvnKey::F32ReinterpretI32(a),
        Op::F64ReinterpretI64(a) => GvnKey::F64ReinterpretI64(a),
        Op::Trunc(t, a) if !t.can_trap() => GvnKey::TruncSat(t, a),
        Op::Select { cond, a, b } => GvnKey::Select(cond, a, b),
        Op::V128Splat { kind, val } => GvnKey::V128Splat(kind, val),
        Op::V128ReplaceLane { kind, v, x, lane } => GvnKey::V128ReplaceLane(kind, v, x, lane),
        Op::V128Un { op, a } => GvnKey::V128Un(op, a),
        Op::RefEq(a, b) => {
            if a.0 <= b.0 {
                GvnKey::RefEq(a, b)
            } else {
                GvnKey::RefEq(b, a)
            }
        }
        Op::RefTest {
            val,
            nullable,
            heap,
        } => GvnKey::RefTest(val, nullable, heap),
        Op::I31GetS(a) => GvnKey::I31GetS(a),
        Op::I31GetU(a) => GvnKey::I31GetU(a),
        Op::ArrayLen(a) => GvnKey::ArrayLen(a),
        Op::FuncRef(f) => GvnKey::FuncRef(f),
        _ => return None,
    })
}

#[derive(Clone, Copy)]
pub(super) enum MemFactKind {
    Load(LoadKind),
    Store(StoreKind),
}

#[derive(Clone, Copy)]
pub(super) struct MemFact {
    pub(super) addr: Val,
    pub(super) const_addr: Option<u64>,
    pub(super) offset: u64,
    pub(super) size: u64,
    pub(super) kind: MemFactKind,
    pub(super) val: Val,
    pub(super) val_ty: Ty,
}

#[inline]
fn ranges_disjoint(off1: u64, sz1: u64, off2: u64, sz2: u64) -> bool {
    off1.saturating_add(sz1) <= off2 || off2.saturating_add(sz2) <= off1
}

pub(super) enum UndoEntry {
    Bound(Val, u64),
    CheckedMax(Val, u64),
    NonZero(Val, bool),
    MinU(Val, Option<u32>),
    Global(u32, Option<(u32, Val)>),
    MemSize(Option<(u32, Val)>),
    Table((u32, Val), Option<(u32, Val)>),
    MemPush,
    MemRemove,
    MemClear,
    RelPush,
    GcTypePush,
    GcFieldEpoch((u32, u32), Option<u32>),
}

const _: () = assert!(std::mem::size_of::<UndoEntry>() <= 24);
pub(super) const NO_ADD_CONST: (Val, u32) = (Val(u32::MAX), u32::MAX);

pub(in crate::x64::opt) const OP_FLAG_F64_LOAD: u16 = 1 << 0;
pub(in crate::x64::opt) const OP_FLAG_V128_MEM: u16 = 1 << 1;
pub(in crate::x64::opt) const OP_FLAG_BYTE_LOAD: u16 = 1 << 2;
pub(in crate::x64::opt) const OP_FLAG_BYTE_STORE: u16 = 1 << 3;
pub(in crate::x64::opt) const OP_FLAG_DIV_REM: u16 = 1 << 4;
pub(in crate::x64::opt) const OP_FLAG_SELECT: u16 = 1 << 5;
pub(in crate::x64::opt) const OP_FLAG_UNCHECKED_MEM: u16 = 1 << 6;
pub(in crate::x64::opt) const OP_FLAG_F32_ARITH: u16 = 1 << 7;
pub(in crate::x64::opt) const OP_FLAG_F64_ARITH: u16 = 1 << 8;
pub(in crate::x64::opt) const OP_FLAG_F32_MEM: u16 = 1 << 9;
pub(in crate::x64::opt) const OP_FLAG_INT_STORE: u16 = 1 << 10;
pub(in crate::x64::opt) const OP_FLAG_SDIV: u16 = 1 << 11;
pub(in crate::x64::opt) const OP_FLAG_SREM: u16 = 1 << 12;

/// Worker-local reusable scratch buffers for `optimize_func_stage2_with_scratch`, eliminating
/// per-function `HashMap`/`Vec` heap churn across parallel compilation threads.
pub struct Stage2Scratch {
    pub(in crate::x64::opt) cfg: CfgCache,
    pub(in crate::x64::opt) subst: Vec<Val>,
    pub(super) exprs: HashMap<GvnKey, Val>,
    pub(super) gc_exprs: HashMap<GcGvnKey, Val>,
    pub(super) const32: Vec<Option<i32>>,
    pub(super) const64: HashMap<Val, i64>,
    pub(super) add_const: Vec<(Val, u32)>,
    pub(super) non_wrap_bound: Vec<u64>,
    pub(super) checked_max: Vec<u64>,
    pub(super) non_zero: Vec<bool>,
    pub(super) min_u: HashMap<Val, u32>,
    pub(super) globals: Vec<Option<(u32, Val)>>,
    pub(super) tables: HashMap<(u32, Val), (u32, Val)>,
    pub(super) mem_facts: Vec<MemFact>,
    pub(super) rel_facts: Vec<(Val, Val, bool)>,
    pub(super) gc_exact_types: Vec<Option<GcExactType>>,
    pub(super) gc_type_facts: Vec<(Val, bool, crate::x64::ir::GcHeapTarget, bool)>,
    pub(super) gc_field_epochs: HashMap<(u32, u32), u32>,
    pub(super) undo: Vec<UndoEntry>,
    pub(super) undo_exprs: Vec<GvnKey>,
    pub(super) undo_gc_exprs: Vec<(GcGvnKey, Option<Val>)>,
    pub(super) undo_mem_facts: Vec<(usize, MemFact)>,
    pub(super) undo_mem_clears: Vec<Vec<MemFact>>,
    pub(super) fn_written_globals: Vec<u64>,
    pub(super) block_writes_mem: Vec<bool>,
    pub(super) out_insts: Vec<Inst>,
    pub(in crate::x64::opt) opt_ir: OptIrScratch,
    pub(in crate::x64::opt) op_flags: u16,
    pub(in crate::x64::opt) reduced_div_rem: bool,
    pub(in crate::x64::opt) as_def_wrap: Vec<Option<Val>>,
    pub(in crate::x64::opt) as_scaled_def: Vec<Option<(bool, Val, u8)>>,
    pub(in crate::x64::opt) as_use_count: Vec<u32>,
    pub(in crate::x64::opt) as_add_fold_uses: Vec<u32>,
    pub(in crate::x64::opt) bool01_stamp: Vec<u32>,
    pub(in crate::x64::opt) bool01_epoch: u32,
    pub(super) gvn_def_op: Vec<GvnDefOp>,
}

impl Default for Stage2Scratch {
    fn default() -> Self {
        Self {
            cfg: CfgCache::default(),
            subst: Vec::new(),
            exprs: fx_map(),
            gc_exprs: fx_map(),
            const32: Vec::new(),
            const64: fx_map(),
            add_const: Vec::new(),
            non_wrap_bound: Vec::new(),
            checked_max: Vec::new(),
            non_zero: Vec::new(),
            min_u: fx_map(),
            globals: Vec::new(),
            tables: fx_map(),
            mem_facts: Vec::new(),
            rel_facts: Vec::new(),
            gc_exact_types: Vec::new(),
            gc_type_facts: Vec::new(),
            gc_field_epochs: fx_map(),
            undo: Vec::new(),
            undo_exprs: Vec::new(),
            undo_gc_exprs: Vec::new(),
            undo_mem_facts: Vec::new(),
            undo_mem_clears: Vec::new(),
            fn_written_globals: Vec::new(),
            block_writes_mem: Vec::new(),
            out_insts: Vec::new(),
            opt_ir: OptIrScratch::default(),
            op_flags: 0,
            reduced_div_rem: false,
            as_def_wrap: Vec::new(),
            as_scaled_def: Vec::new(),
            as_use_count: Vec::new(),
            as_add_fold_uses: Vec::new(),
            bool01_stamp: Vec::new(),
            bool01_epoch: 0,
            gvn_def_op: Vec::new(),
        }
    }
}

pub(super) struct GvnState<'a> {
    pub(super) module: &'a X64Module,
    pub(super) effects: &'a ModuleEffects,
    pub(super) fn_may_grow: bool,
    pub(super) fn_writes_mem: bool,
    pub(super) fn_writes_all_globals: bool,
    pub(super) fn_writes_any_global: bool,
    pub(super) fn_written_globals: Vec<u64>,
    pub(super) fn_writes_all_tables: bool,
    pub(super) fn_written_tables: u64,
    pub(super) mem_min_bytes: u64,
    pub(super) mem_max_bytes: u64,

    pub(super) n_vals: usize,
    pub(super) subst: Vec<Val>,
    pub(super) any_subst: bool,
    pub(super) record_undo: bool,
    pub(super) exprs: HashMap<GvnKey, Val>,
    pub(super) gc_exprs: HashMap<GcGvnKey, Val>,
    pub(super) const32: Vec<Option<i32>>,
    pub(super) const64: HashMap<Val, i64>,
    pub(super) add_const: Vec<(Val, u32)>,
    pub(super) non_wrap_bound: Vec<u64>,
    pub(super) checked_max: Vec<u64>,
    pub(super) non_zero: Vec<bool>,
    pub(super) min_u: HashMap<Val, u32>,
    pub(super) globals: Vec<Option<(u32, Val)>>,
    pub(super) mem_size: Option<(u32, Val)>,
    pub(super) tables: HashMap<(u32, Val), (u32, Val)>,
    pub(super) mem_facts: Vec<MemFact>,
    pub(super) rel_facts: Vec<(Val, Val, bool)>,
    pub(super) gc_exact_types: Vec<Option<GcExactType>>,
    pub(super) gc_type_facts: Vec<(Val, bool, crate::x64::ir::GcHeapTarget, bool)>,
    pub(super) gc_field_epochs: HashMap<(u32, u32), u32>,
    pub(super) undo: Vec<UndoEntry>,
    pub(super) undo_exprs: Vec<GvnKey>,
    pub(super) undo_gc_exprs: Vec<(GcGvnKey, Option<Val>)>,
    pub(super) undo_mem_facts: Vec<(usize, MemFact)>,
    pub(super) undo_mem_clears: Vec<Vec<MemFact>>,
    pub(super) def_op: Vec<GvnDefOp>,

    pub(super) grow_epoch: u32,
    pub(super) glob_epoch: u32,
    pub(super) tbl_epoch: u32,
    pub(super) gc_write_epoch: u32,
    pub(super) gc_alloc_epoch: u32,
}

impl<'a> GvnState<'a> {
    #[inline]
    pub(super) fn set_subst(&mut self, res: Val, repl: Val) {
        if !self.any_subst {
            self.subst.clear();
            self.subst.extend((0..self.n_vals as u32).map(Val));
            self.any_subst = true;
        }
        self.subst[res.0 as usize] = repl;
    }

    #[inline]
    pub(super) fn fn_writes_global(&self, g: u32) -> bool {
        if self.fn_writes_all_globals {
            return true;
        }
        let gi = g as usize;
        (gi >> 6) < self.fn_written_globals.len()
            && (self.fn_written_globals[gi >> 6] & (1u64 << (gi & 63))) != 0
    }

    pub(super) fn fn_writes_table(&self, t: u32) -> bool {
        self.fn_writes_all_tables || t >= 64 || (self.fn_written_tables & (1u64 << t)) != 0
    }

    #[inline]
    pub(super) fn insert_expr_vacant(&mut self, k: GvnKey, v: Val) {
        use std::collections::hash_map::Entry;
        if let Entry::Vacant(e) = self.exprs.entry(k) {
            e.insert(v);
            if self.record_undo {
                self.undo_exprs.push(k);
            }
        }
    }

    #[inline]
    pub(super) fn insert_gc_expr(&mut self, k: GcGvnKey, v: Val) {
        let prev = self.gc_exprs.insert(k, v);
        if self.record_undo {
            self.undo_gc_exprs.push((k, prev));
        }
    }

    #[inline]
    pub(super) fn insert_const32(&mut self, v: Val, c: i32) {
        // Only called on freshly-defined SSA `res`, which cannot be referenced in sibling subtrees.
        self.const32[v.0 as usize] = Some(c);
    }

    #[inline]
    pub(super) fn insert_const64(&mut self, v: Val, c: i64) {
        // Only called on freshly-defined SSA `res`, which cannot be referenced in sibling subtrees.
        self.const64.insert(v, c);
    }

    #[inline]
    pub(super) fn get_const64(&self, v: Val) -> Option<i64> {
        if self.const64.is_empty() {
            None
        } else {
            self.const64.get(&v).copied()
        }
    }

    #[inline]
    pub(super) fn bound(&self, v: Val) -> Option<u64> {
        let b = self.non_wrap_bound[v.0 as usize];
        (b != u64::MAX).then_some(b)
    }

    #[inline]
    pub(super) fn checked_end(&self, v: Val) -> Option<u64> {
        let c = self.checked_max[v.0 as usize];
        (c != 0).then_some(c)
    }

    #[inline]
    pub(super) fn insert_add_const(&mut self, v: Val, base: Val, k: u32) {
        // Only called on freshly-defined SSA `res` in memory32 mode.
        if !self.module.memory64 {
            self.add_const[v.0 as usize] = (base, k);
        }
    }

    #[inline]
    pub(super) fn tighten_bound(&mut self, v: Val, b: u64) {
        let slot = &mut self.non_wrap_bound[v.0 as usize];
        if b < *slot {
            let prev = *slot;
            *slot = b;
            if self.record_undo {
                self.undo.push(UndoEntry::Bound(v, prev));
            }
        }
    }

    #[inline]
    pub(super) fn mark_non_zero(&mut self, v: Val) {
        let slot = &mut self.non_zero[v.0 as usize];
        if !*slot {
            *slot = true;
            if self.record_undo {
                self.undo.push(UndoEntry::NonZero(v, false));
            }
        }
    }

    #[inline]
    pub(super) fn raise_min_u(&mut self, v: Val, lb: u32) {
        let prev = self.min_u.get(&v).copied();
        if prev.is_none_or(|old| lb > old) {
            self.min_u.insert(v, lb);
            if self.record_undo {
                self.undo.push(UndoEntry::MinU(v, prev));
            }
        }
    }

    #[inline]
    pub(super) fn push_rel_fact(&mut self, x: Val, y: Val, strict: bool) {
        const MAX_REL_FACTS: usize = 64;
        if x == y || self.rel_facts.len() >= MAX_REL_FACTS {
            return;
        }
        if self
            .rel_facts
            .iter()
            .any(|&(rx, ry, rs)| rx == x && ry == y && (rs || !strict))
        {
            return;
        }
        self.rel_facts.push((x, y, strict));
        if self.record_undo {
            self.undo.push(UndoEntry::RelPush);
        }
    }

    #[inline]
    pub(super) fn push_gc_type_fact(
        &mut self,
        v: Val,
        nullable: bool,
        heap: crate::x64::ir::GcHeapTarget,
        is_true: bool,
    ) {
        const MAX_GC_TYPE_FACTS: usize = 64;
        if self.gc_type_facts.len() >= MAX_GC_TYPE_FACTS {
            return;
        }
        if self
            .gc_type_facts
            .iter()
            .any(|&(fv, fnl, fh, ft)| fv == v && fnl == nullable && fh == heap && ft == is_true)
        {
            return;
        }
        self.gc_type_facts.push((v, nullable, heap, is_true));
        if self.record_undo {
            self.undo.push(UndoEntry::GcTypePush);
        }
    }

    #[inline]
    pub(super) fn bump_gc_field_epoch(&mut self, ty: u32, field: u32) {
        let key = (gc_root_canon_id(self.module, ty), field);
        let prev = self.gc_field_epochs.get(&key).copied();
        let next = prev.unwrap_or(0).wrapping_add(1);
        self.gc_field_epochs.insert(key, next);
        if self.record_undo {
            self.undo.push(UndoEntry::GcFieldEpoch(key, prev));
        }
    }

    #[inline]
    pub(super) fn gc_struct_write_epoch(&self, ty: u32, field: u32) -> u64 {
        let key = (gc_root_canon_id(self.module, ty), field);
        let f_ep = self.gc_field_epochs.get(&key).copied().unwrap_or(0);
        (u64::from(self.gc_write_epoch) << 32) | u64::from(f_ep)
    }

    pub(super) fn eval_gc_ref_test(
        &self,
        val: Val,
        req_null: bool,
        req_heap: crate::x64::ir::GcHeapTarget,
    ) -> Option<bool> {
        use crate::x64::ir::GcHeapTarget;
        let known_nn = self.non_zero[val.0 as usize];
        if let Some(exact) = self.gc_exact_types.get(val.0 as usize).copied().flatten() {
            return Some(match exact {
                GcExactType::Null => req_null,
                GcExactType::I31 => {
                    matches!(
                        req_heap,
                        GcHeapTarget::Any | GcHeapTarget::Eq | GcHeapTarget::I31
                    )
                }
                GcExactType::Concrete(cid) => eval_gc_concrete_ref_test(self.module, cid, req_heap),
            });
        }
        if known_nn
            && matches!(
                req_heap,
                GcHeapTarget::Any
                    | GcHeapTarget::Func
                    | GcHeapTarget::Extern
                    | GcHeapTarget::Exn
                    | GcHeapTarget::Cont
            )
        {
            return Some(true);
        }
        if known_nn
            && matches!(
                req_heap,
                GcHeapTarget::None
                    | GcHeapTarget::NoFunc
                    | GcHeapTarget::NoExtern
                    | GcHeapTarget::NoExn
                    | GcHeapTarget::NoCont
            )
        {
            return Some(false);
        }
        for &(fv, f_null, f_heap, f_true) in &self.gc_type_facts {
            if fv != val {
                continue;
            }
            let eff_f_null = f_null && !known_nn;
            if f_true {
                if (!eff_f_null || req_null) && gc_heap_implies(self.module, f_heap, req_heap) {
                    return Some(true);
                }
                if (!eff_f_null || !req_null) && gc_heap_disjoint(self.module, f_heap, req_heap) {
                    return Some(false);
                }
            } else if (!req_null || eff_f_null) && gc_heap_implies(self.module, req_heap, f_heap) {
                return Some(false);
            }
        }
        None
    }

    #[inline]
    pub(super) fn eval_rel_u(&self, cop: CmpOp, a: Val, b: Val) -> Option<bool> {
        for &(rx, ry, strict) in &self.rel_facts {
            if rx == a
                && ry == b
                && let Some(res) = match (strict, cop) {
                    (true, CmpOp::LtU | CmpOp::LeU | CmpOp::Ne) => Some(true),
                    (true, CmpOp::GeU | CmpOp::GtU | CmpOp::Eq) => Some(false),
                    (false, CmpOp::LeU) => Some(true),
                    (false, CmpOp::GtU) => Some(false),
                    _ => None,
                }
            {
                return Some(res);
            }
            if rx == b
                && ry == a
                && let Some(res) = match (strict, cop) {
                    (true, CmpOp::GtU | CmpOp::GeU | CmpOp::Ne) => Some(true),
                    (true, CmpOp::LeU | CmpOp::LtU | CmpOp::Eq) => Some(false),
                    (false, CmpOp::GeU) => Some(true),
                    (false, CmpOp::LtU) => Some(false),
                    _ => None,
                }
            {
                return Some(res);
            }
        }
        None
    }

    #[inline]
    pub(super) fn eval_bound_i32(&self, cop: CmpOp, a: Val, imm: i32) -> Option<bool> {
        let ba = self.bound(a)?;
        let ku = u64::from(imm as u32);
        match cop {
            CmpOp::LtU | CmpOp::LeU | CmpOp::GtU | CmpOp::GeU | CmpOp::Eq | CmpOp::Ne => {
                if ba < ku {
                    match cop {
                        CmpOp::LtU | CmpOp::LeU | CmpOp::Ne => Some(true),
                        CmpOp::GtU | CmpOp::GeU | CmpOp::Eq => Some(false),
                        _ => None,
                    }
                } else if ba == ku {
                    match cop {
                        CmpOp::LeU => Some(true),
                        CmpOp::GtU => Some(false),
                        _ => None,
                    }
                } else {
                    None
                }
            }
            CmpOp::LtS | CmpOp::LeS | CmpOp::GtS | CmpOp::GeS if ba <= i32::MAX as u64 => {
                if imm < 0 {
                    match cop {
                        CmpOp::GtS | CmpOp::GeS => Some(true),
                        CmpOp::LtS | CmpOp::LeS => Some(false),
                        _ => None,
                    }
                } else {
                    let ki = imm as u64;
                    if ba < ki {
                        match cop {
                            CmpOp::LtS | CmpOp::LeS => Some(true),
                            CmpOp::GtS | CmpOp::GeS => Some(false),
                            _ => None,
                        }
                    } else if ba == ki {
                        match cop {
                            CmpOp::LeS => Some(true),
                            CmpOp::GtS => Some(false),
                            _ => None,
                        }
                    } else {
                        None
                    }
                }
            }
            _ => None,
        }
    }

    #[inline]
    pub(super) fn record_checked(&mut self, addr: Val, end_off: u64) {
        // Wasm linear memory can only grow, never shrink, so `checked_max` stays valid
        // across the entire dominator subtree regardless of `MemGrow` or calls.
        let slot = &mut self.checked_max[addr.0 as usize];
        if end_off > *slot {
            let prev = *slot;
            *slot = end_off;
            if self.record_undo {
                self.undo.push(UndoEntry::CheckedMax(addr, prev));
            }
        }
        // If total linear memory capacity is strictly < 4 GiB, any successful check proves
        // `u64::from(addr) + end_off <= mem_max_bytes`, so `addr <= mem_max_bytes - end_off`!
        if !self.module.memory64
            && self.mem_max_bytes <= u32::MAX as u64
            && end_off <= self.mem_max_bytes
        {
            self.tighten_bound(addr, self.mem_max_bytes - end_off);
        }
    }

    pub(super) fn is_checked(&self, addr: Val, end_off: u64) -> bool {
        if self.checked_max[addr.0 as usize] >= end_off && end_off > 0 {
            return true;
        }
        let b = self.non_wrap_bound[addr.0 as usize];
        if b != u64::MAX
            && b.checked_add(end_off)
                .is_some_and(|hi| hi <= self.mem_min_bytes)
        {
            return true;
        }
        false
    }

    pub(super) fn clear_mem_facts(&mut self) {
        if !self.mem_facts.is_empty() {
            if self.record_undo {
                let old = std::mem::take(&mut self.mem_facts);
                self.undo_mem_clears.push(old);
                self.undo.push(UndoEntry::MemClear);
            } else {
                self.mem_facts.clear();
            }
        }
    }

    pub(super) fn push_mem_fact(&mut self, fact: MemFact) {
        const MAX_MEM_FACTS: usize = 64;
        if self.mem_facts.len() < MAX_MEM_FACTS {
            self.mem_facts.push(fact);
            if self.record_undo {
                self.undo.push(UndoEntry::MemPush);
            }
        }
    }

    /// Looks up a dominating `Load` or `Store` fact that can bit-exactly forward to `load_kind`.
    pub(super) fn find_forward_val(
        &self,
        addr: Val,
        const_addr: Option<u64>,
        offset: u64,
        load_kind: LoadKind,
    ) -> Option<Val> {
        for fact in self.mem_facts.iter().rev() {
            let same_loc = (fact.addr == addr && fact.offset == offset)
                || (fact.const_addr.is_some() && fact.const_addr == const_addr);
            if !same_loc {
                continue;
            }
            match (fact.kind, load_kind) {
                (MemFactKind::Load(lk), rk) if lk == rk => return Some(fact.val),
                (MemFactKind::Store(StoreKind::I32), LoadKind::I32)
                | (MemFactKind::Store(StoreKind::I64), LoadKind::I64)
                | (MemFactKind::Store(StoreKind::F32), LoadKind::F32)
                | (MemFactKind::Store(StoreKind::F64), LoadKind::F64)
                | (MemFactKind::Store(StoreKind::V128), LoadKind::V128)
                    if fact.val_ty == load_kind.ty() =>
                {
                    return Some(fact.val);
                }
                (MemFactKind::Store(StoreKind::I8), LoadKind::I32Load8U)
                    if fact.val_ty == Ty::I32
                        && self.non_wrap_bound[fact.val.0 as usize] <= 255 =>
                {
                    return Some(fact.val);
                }
                (MemFactKind::Store(StoreKind::I16), LoadKind::I32Load16U)
                    if fact.val_ty == Ty::I32
                        && self.non_wrap_bound[fact.val.0 as usize] <= 65_535 =>
                {
                    return Some(fact.val);
                }
                _ => {}
            }
        }
        None
    }

    /// Looks up a dominating exact 4-byte or 8-byte `Load`/`Store` fact at `(addr, offset)`
    /// for bit-exact `MemCopyConst` store-to-load forwarding.
    pub(super) fn find_exact_lane_fact(
        &self,
        addr: Val,
        const_addr: Option<u64>,
        offset: u64,
        width: u64,
    ) -> Option<(Val, StoreKind)> {
        for fact in self.mem_facts.iter().rev() {
            let same_loc = (fact.addr == addr && fact.offset == offset)
                || (fact.const_addr.is_some() && fact.const_addr == const_addr);
            if !same_loc || fact.size != width {
                continue;
            }
            match (width, fact.kind) {
                (8, MemFactKind::Load(LoadKind::F64) | MemFactKind::Store(StoreKind::F64)) => {
                    return Some((fact.val, StoreKind::F64));
                }
                (8, MemFactKind::Load(LoadKind::I64) | MemFactKind::Store(StoreKind::I64)) => {
                    return Some((fact.val, StoreKind::I64));
                }
                (4, MemFactKind::Load(LoadKind::F32) | MemFactKind::Store(StoreKind::F32)) => {
                    return Some((fact.val, StoreKind::F32));
                }
                (4, MemFactKind::Load(LoadKind::I32) | MemFactKind::Store(StoreKind::I32)) => {
                    return Some((fact.val, StoreKind::I32));
                }
                _ => {}
            }
        }
        None
    }

    /// Invalidates all `mem_facts` that may alias `[addr + offset .. + sz)` while preserving
    /// provably disjoint facts (same SSA base with non-overlapping offsets, or disjoint constant addresses).
    pub(super) fn kill_aliasing_mem_facts(
        &mut self,
        addr: Val,
        const_addr: Option<u64>,
        offset: u64,
        sz: u64,
    ) {
        let mut i = self.mem_facts.len();
        while i > 0 {
            i -= 1;
            let f = self.mem_facts[i];
            let disjoint = (f.addr == addr && ranges_disjoint(f.offset, f.size, offset, sz))
                || matches!(
                    (f.const_addr, const_addr),
                    (Some(a1), Some(a2)) if ranges_disjoint(a1, f.size, a2, sz)
                );
            if !disjoint {
                let removed = self.mem_facts.remove(i);
                if self.record_undo {
                    self.undo_mem_facts.push((i, removed));
                    self.undo.push(UndoEntry::MemRemove);
                }
            }
        }
    }

    pub(super) fn try_fold_addr(&self, addr: Val, offset: u64) -> (Val, u64) {
        if self.module.memory64 {
            if let GvnDefOp::I64BinImm(IntBinOp::Add, base, k) = self.def_op[addr.0 as usize]
                && let Some(end) = self.checked_end(base)
                && let Some(displacement) =
                    super::memory64_displacement(self.mem_max_bytes, end, k, offset)
            {
                return (base, displacement);
            }
            return (addr, offset);
        }
        let (base, k) = self.add_const[addr.0 as usize];
        if base != Val(u32::MAX)
            && let Some(bound) = self.bound(base)
            && bound.saturating_add(u64::from(k)) <= u32::MAX as u64
            && offset.saturating_add(u64::from(k)) <= i32::MAX as u64
        {
            return (base, offset + u64::from(k));
        }
        (addr, offset)
    }

    pub(super) fn rollback(&mut self, mark: usize, expr_mark: usize, gc_expr_mark: usize) {
        while self.undo_exprs.len() > expr_mark {
            let k = self.undo_exprs.pop().unwrap();
            self.exprs.remove(&k);
        }
        while self.undo_gc_exprs.len() > gc_expr_mark {
            match self.undo_gc_exprs.pop().unwrap() {
                (k, Some(v)) => {
                    self.gc_exprs.insert(k, v);
                }
                (k, None) => {
                    self.gc_exprs.remove(&k);
                }
            }
        }
        while self.undo.len() > mark {
            match self.undo.pop().unwrap() {
                UndoEntry::Bound(k, prev) => {
                    self.non_wrap_bound[k.0 as usize] = prev;
                }
                UndoEntry::CheckedMax(k, prev) => {
                    self.checked_max[k.0 as usize] = prev;
                }
                UndoEntry::NonZero(k, prev) => {
                    self.non_zero[k.0 as usize] = prev;
                }
                UndoEntry::MinU(k, Some(prev)) => {
                    self.min_u.insert(k, prev);
                }
                UndoEntry::MinU(k, None) => {
                    self.min_u.remove(&k);
                }
                UndoEntry::Global(k, prev) => {
                    self.globals[k as usize] = prev;
                }
                UndoEntry::MemSize(prev) => {
                    self.mem_size = prev;
                }
                UndoEntry::Table(k, Some(v)) => {
                    self.tables.insert(k, v);
                }
                UndoEntry::Table(k, None) => {
                    self.tables.remove(&k);
                }
                UndoEntry::MemPush => {
                    self.mem_facts.pop();
                }
                UndoEntry::MemRemove => {
                    let (idx, fact) = self.undo_mem_facts.pop().unwrap();
                    self.mem_facts.insert(idx, fact);
                }
                UndoEntry::MemClear => {
                    self.mem_facts = self.undo_mem_clears.pop().unwrap();
                }
                UndoEntry::RelPush => {
                    self.rel_facts.pop();
                }
                UndoEntry::GcTypePush => {
                    self.gc_type_facts.pop();
                }
                UndoEntry::GcFieldEpoch(k, Some(prev)) => {
                    self.gc_field_epochs.insert(k, prev);
                }
                UndoEntry::GcFieldEpoch(k, None) => {
                    self.gc_field_epochs.remove(&k);
                }
            }
        }
    }
}
