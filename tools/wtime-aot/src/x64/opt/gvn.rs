//! Dominator-scoped value numbering, memory forwarding, and bounds-check elimination.

use super::cfg::{rewrite_op_uses, rewrite_term_uses};
use super::{CfgDom, CfgScratch, HashMap, ModuleEffects, PruneScratch, Res, fx_map, fx_map_cap};
use crate::x64::ir::{
    BlockId, CmpBranchKind, CmpOp, FloatBinOp, FloatUnOp, Inst, IntBinOp, IrFunc, LoadKind, Op,
    OptIrScratch, SimdLaneKind, SimdSplatKind, StoreKind, Term, TruncOp, Ty, Val, ValRange,
};
use crate::x64::module::{CompileBudget, MAX_IR_VALS_PER_FN, X64Module};

// ============================================================================
// 5. Dominator GVN/CSE + Global/Table/Load CSE + Cross-Block BCE + Wrap-Safe Addr Folding
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum GvnKey {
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
    RefCast(Val, bool, crate::x64::ir::GcHeapTarget),
    I31GetS(Val),
    I31GetU(Val),
    ArrayLen(Val),
    ImmStructGet(u32, u32, crate::x64::ir::GcFieldLoadKind, Val),
    MutStructGet(u32, u32, crate::x64::ir::GcFieldLoadKind, Val, u64, u32),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GcExactType {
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
            GcHeapTarget::Concrete { canon_id: tc, .. },
            GcHeapTarget::Concrete { canon_id: uc, .. },
        ) => gc_canon_is_subtype_of(module, tc, uc),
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
            | GcHeapTarget::NoExn,
            _,
        )
        | (
            _,
            GcHeapTarget::None
            | GcHeapTarget::NoFunc
            | GcHeapTarget::NoExtern
            | GcHeapTarget::NoExn,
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
            GcHeapTarget::Concrete { canon_id: tc, .. },
            GcHeapTarget::Concrete { canon_id: uc, .. },
        ) => !gc_canon_is_subtype_of(module, tc, uc) && !gc_canon_is_subtype_of(module, uc, tc),
        _ => false,
    }
}

fn canonical_gvn_key(op: Op) -> Option<GvnKey> {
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
        _ => return None,
    })
}

#[derive(Clone, Copy)]
enum MemFactKind {
    Load(LoadKind),
    Store(StoreKind),
}

#[derive(Clone, Copy)]
struct MemFact {
    addr: Val,
    const_addr: Option<u64>,
    offset: u64,
    size: u64,
    kind: MemFactKind,
    val: Val,
    val_ty: Ty,
}

#[inline]
fn ranges_disjoint(off1: u64, sz1: u64, off2: u64, sz2: u64) -> bool {
    off1.saturating_add(sz1) <= off2 || off2.saturating_add(sz2) <= off1
}

enum UndoEntry {
    Expr(GvnKey, Option<Val>),
    Const32(Val, Option<i32>),
    Const64(Val, Option<i64>),
    AddConst(Val, Option<(Val, u32)>),
    Bound(Val, Option<u64>),
    CheckedMax(Val, Option<u64>),
    NonZero(Val, bool),
    Global(u32, Option<(u32, Val)>),
    MemSize(Option<(u32, Val)>),
    Table((u32, Val), Option<(u32, Val)>),
    MemPush,
    MemRemove(usize, MemFact),
    MemClear(Vec<MemFact>),
    RelPush,
    GcTypePush,
    GcFieldEpoch((u32, u32), Option<u32>),
}

pub(super) const OP_FLAG_F64_LOAD: u8 = 1 << 0;
pub(super) const OP_FLAG_V128_MEM: u8 = 1 << 1;
pub(super) const OP_FLAG_BYTE_LOAD: u8 = 1 << 2;
pub(super) const OP_FLAG_BYTE_STORE: u8 = 1 << 3;
pub(super) const OP_FLAG_DIV_REM: u8 = 1 << 4;
pub(super) const OP_FLAG_SELECT: u8 = 1 << 5;
pub(super) const OP_FLAG_UNCHECKED_MEM: u8 = 1 << 6;

/// Worker-local reusable scratch buffers for `optimize_func_stage2_with_scratch`, eliminating
/// per-function `HashMap`/`Vec` heap churn across parallel compilation threads.
pub struct Stage2Scratch {
    pub(super) dom: CfgDom,
    pub(super) cfg_scratch: CfgScratch,
    pub(super) prune_scratch: PruneScratch,
    pub(super) subst: Vec<Val>,
    exprs: HashMap<GvnKey, Val>,
    const32: Vec<Option<i32>>,
    const64: HashMap<Val, i64>,
    add_const: Vec<Option<(Val, u32)>>,
    non_wrap_bound: Vec<Option<u64>>,
    checked_max: Vec<Option<u64>>,
    non_zero: Vec<bool>,
    globals: Vec<Option<(u32, Val)>>,
    tables: HashMap<(u32, Val), (u32, Val)>,
    mem_facts: Vec<MemFact>,
    rel_facts: Vec<(Val, Val, bool)>,
    gc_exact_types: Vec<Option<GcExactType>>,
    gc_type_facts: Vec<(Val, bool, crate::x64::ir::GcHeapTarget, bool)>,
    gc_field_epochs: HashMap<(u32, u32), u32>,
    undo: Vec<UndoEntry>,
    fn_written_globals: Vec<u64>,
    out_insts: Vec<Inst>,
    pub(super) opt_ir: OptIrScratch,
    pub(super) op_flags: u8,
    pub(super) reduced_div_rem: bool,
    pub(super) as_def_wrap: Vec<Option<Val>>,
    pub(super) as_scaled_def: Vec<Option<(bool, Val, u8)>>,
    pub(super) as_use_count: Vec<u32>,
    pub(super) as_add_fold_uses: Vec<u32>,
    pub(super) bool01_stamp: Vec<u32>,
    pub(super) bool01_epoch: u32,
    gvn_def_op: Vec<Option<Op>>,
}

impl Default for Stage2Scratch {
    fn default() -> Self {
        Self {
            dom: CfgDom::default(),
            cfg_scratch: CfgScratch::default(),
            prune_scratch: PruneScratch::default(),
            subst: Vec::new(),
            exprs: fx_map(),
            const32: Vec::new(),
            const64: fx_map(),
            add_const: Vec::new(),
            non_wrap_bound: Vec::new(),
            checked_max: Vec::new(),
            non_zero: Vec::new(),
            globals: Vec::new(),
            tables: fx_map(),
            mem_facts: Vec::new(),
            rel_facts: Vec::new(),
            gc_exact_types: Vec::new(),
            gc_type_facts: Vec::new(),
            gc_field_epochs: fx_map(),
            undo: Vec::new(),
            fn_written_globals: Vec::new(),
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

struct GvnState<'a> {
    module: &'a X64Module,
    effects: &'a ModuleEffects,
    fn_may_grow: bool,
    fn_writes_mem: bool,
    fn_writes_all_globals: bool,
    fn_writes_any_global: bool,
    fn_written_globals: Vec<u64>,
    fn_writes_all_tables: bool,
    fn_written_tables: u64,
    mem_min_bytes: u64,
    mem_max_bytes: u64,

    n_vals: usize,
    subst: Vec<Val>,
    any_subst: bool,
    record_undo: bool,
    exprs: HashMap<GvnKey, Val>,
    const32: Vec<Option<i32>>,
    const64: HashMap<Val, i64>,
    add_const: Vec<Option<(Val, u32)>>,
    non_wrap_bound: Vec<Option<u64>>,
    checked_max: Vec<Option<u64>>,
    non_zero: Vec<bool>,
    globals: Vec<Option<(u32, Val)>>,
    mem_size: Option<(u32, Val)>,
    tables: HashMap<(u32, Val), (u32, Val)>,
    mem_facts: Vec<MemFact>,
    rel_facts: Vec<(Val, Val, bool)>,
    gc_exact_types: Vec<Option<GcExactType>>,
    gc_type_facts: Vec<(Val, bool, crate::x64::ir::GcHeapTarget, bool)>,
    gc_field_epochs: HashMap<(u32, u32), u32>,
    undo: Vec<UndoEntry>,
    def_op: Vec<Option<Op>>,

    grow_epoch: u32,
    glob_epoch: u32,
    tbl_epoch: u32,
    gc_write_epoch: u32,
    gc_alloc_epoch: u32,
}

impl<'a> GvnState<'a> {
    #[inline]
    fn set_subst(&mut self, res: Val, repl: Val) {
        if !self.any_subst {
            self.subst.clear();
            self.subst.extend((0..self.n_vals as u32).map(Val));
            self.any_subst = true;
        }
        self.subst[res.0 as usize] = repl;
    }

    #[inline]
    fn fn_writes_global(&self, g: u32) -> bool {
        if self.fn_writes_all_globals {
            return true;
        }
        let gi = g as usize;
        (gi >> 6) < self.fn_written_globals.len()
            && (self.fn_written_globals[gi >> 6] & (1u64 << (gi & 63))) != 0
    }

    fn fn_writes_table(&self, t: u32) -> bool {
        self.fn_writes_all_tables || t >= 64 || (self.fn_written_tables & (1u64 << t)) != 0
    }

    #[inline]
    fn insert_expr(&mut self, k: GvnKey, v: Val) {
        let prev = self.exprs.insert(k, v);
        if self.record_undo {
            self.undo.push(UndoEntry::Expr(k, prev));
        }
    }

    #[inline]
    fn insert_const32(&mut self, v: Val, c: i32) {
        let prev = self.const32[v.0 as usize].replace(c);
        if self.record_undo {
            self.undo.push(UndoEntry::Const32(v, prev));
        }
    }

    #[inline]
    fn insert_const64(&mut self, v: Val, c: i64) {
        let prev = self.const64.insert(v, c);
        if self.record_undo {
            self.undo.push(UndoEntry::Const64(v, prev));
        }
    }

    #[inline]
    fn get_const64(&self, v: Val) -> Option<i64> {
        if self.const64.is_empty() {
            None
        } else {
            self.const64.get(&v).copied()
        }
    }

    #[inline]
    fn insert_add_const(&mut self, v: Val, base: Val, k: u32) {
        let prev = self.add_const[v.0 as usize].replace((base, k));
        if self.record_undo {
            self.undo.push(UndoEntry::AddConst(v, prev));
        }
    }

    #[inline]
    fn tighten_bound(&mut self, v: Val, b: u64) {
        let slot = &mut self.non_wrap_bound[v.0 as usize];
        if slot.is_none_or(|old| b < old) {
            let prev = slot.replace(b);
            if self.record_undo {
                self.undo.push(UndoEntry::Bound(v, prev));
            }
        }
    }

    #[inline]
    fn mark_non_zero(&mut self, v: Val) {
        let slot = &mut self.non_zero[v.0 as usize];
        if !*slot {
            *slot = true;
            if self.record_undo {
                self.undo.push(UndoEntry::NonZero(v, false));
            }
        }
    }

    #[inline]
    fn push_rel_fact(&mut self, x: Val, y: Val, strict: bool) {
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
    fn push_gc_type_fact(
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
    fn bump_gc_field_epoch(&mut self, ty: u32, field: u32) {
        let key = (gc_root_canon_id(self.module, ty), field);
        let prev = self.gc_field_epochs.get(&key).copied();
        let next = prev.unwrap_or(0).wrapping_add(1);
        self.gc_field_epochs.insert(key, next);
        if self.record_undo {
            self.undo.push(UndoEntry::GcFieldEpoch(key, prev));
        }
    }

    #[inline]
    fn gc_struct_write_epoch(&self, ty: u32, field: u32) -> u64 {
        let key = (gc_root_canon_id(self.module, ty), field);
        let f_ep = self.gc_field_epochs.get(&key).copied().unwrap_or(0);
        (u64::from(self.gc_write_epoch) << 32) | u64::from(f_ep)
    }

    fn eval_gc_ref_test(
        &self,
        val: Val,
        req_null: bool,
        req_heap: crate::x64::ir::GcHeapTarget,
    ) -> Option<bool> {
        use crate::x64::ir::GcHeapTarget;
        use crate::x64::module::GcCompositeInfo;
        let known_nn = self.non_zero[val.0 as usize];
        if let Some(exact) = self.gc_exact_types[val.0 as usize] {
            return Some(match exact {
                GcExactType::Null => req_null,
                GcExactType::I31 => {
                    matches!(
                        req_heap,
                        GcHeapTarget::Any | GcHeapTarget::Eq | GcHeapTarget::I31
                    )
                }
                GcExactType::Concrete(cid) => match req_heap {
                    GcHeapTarget::Any | GcHeapTarget::Eq => true,
                    GcHeapTarget::None | GcHeapTarget::I31 => false,
                    GcHeapTarget::Struct => matches!(
                        self.module.gc_canon_types[cid as usize].composite,
                        GcCompositeInfo::Struct { .. }
                    ),
                    GcHeapTarget::Array => matches!(
                        self.module.gc_canon_types[cid as usize].composite,
                        GcCompositeInfo::Array { .. }
                    ),
                    GcHeapTarget::Concrete {
                        canon_id: target_cid,
                        ..
                    } => gc_canon_is_subtype_of(self.module, cid, target_cid),
                    _ => false,
                },
            });
        }
        if known_nn
            && matches!(
                req_heap,
                GcHeapTarget::Any | GcHeapTarget::Func | GcHeapTarget::Extern | GcHeapTarget::Exn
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
    fn eval_rel_u(&self, cop: CmpOp, a: Val, b: Val) -> Option<bool> {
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
    fn eval_bound_i32(&self, cop: CmpOp, a: Val, imm: i32) -> Option<bool> {
        let ba = self.non_wrap_bound[a.0 as usize]?;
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
    fn record_checked(&mut self, addr: Val, end_off: u64) {
        // Wasm linear memory can only grow, never shrink, so `checked_max` stays valid
        // across the entire dominator subtree regardless of `MemGrow` or calls.
        let slot = &mut self.checked_max[addr.0 as usize];
        if slot.is_none_or(|cm| end_off > cm) {
            let prev = slot.replace(end_off);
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

    fn is_checked(&self, addr: Val, end_off: u64) -> bool {
        if self.checked_max[addr.0 as usize].is_some_and(|cm| cm >= end_off) {
            return true;
        }
        if let Some(b) = self.non_wrap_bound[addr.0 as usize]
            && b.checked_add(end_off)
                .is_some_and(|hi| hi <= self.mem_min_bytes)
        {
            return true;
        }
        false
    }

    fn clear_mem_facts(&mut self) {
        if !self.mem_facts.is_empty() {
            if self.record_undo {
                let old = std::mem::take(&mut self.mem_facts);
                self.undo.push(UndoEntry::MemClear(old));
            } else {
                self.mem_facts.clear();
            }
        }
    }

    fn push_mem_fact(&mut self, fact: MemFact) {
        const MAX_MEM_FACTS: usize = 64;
        if self.mem_facts.len() < MAX_MEM_FACTS {
            self.mem_facts.push(fact);
            if self.record_undo {
                self.undo.push(UndoEntry::MemPush);
            }
        }
    }

    /// Looks up a dominating `Load` or `Store` fact that can bit-exactly forward to `load_kind`.
    fn find_forward_val(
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
                        && self.non_wrap_bound[fact.val.0 as usize].is_some_and(|b| b <= 255) =>
                {
                    return Some(fact.val);
                }
                (MemFactKind::Store(StoreKind::I16), LoadKind::I32Load16U)
                    if fact.val_ty == Ty::I32
                        && self.non_wrap_bound[fact.val.0 as usize]
                            .is_some_and(|b| b <= 65_535) =>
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
    fn find_exact_lane_fact(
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
    fn kill_aliasing_mem_facts(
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
                    self.undo.push(UndoEntry::MemRemove(i, removed));
                }
            }
        }
    }

    fn try_fold_addr(&self, addr: Val, offset: u64) -> (Val, u64) {
        if !self.module.memory64
            && let Some((base, k)) = self.add_const[addr.0 as usize]
            && let Some(bound) = self.non_wrap_bound[base.0 as usize]
            && bound.saturating_add(u64::from(k)) <= u32::MAX as u64
            && offset.saturating_add(u64::from(k)) <= i32::MAX as u64
        {
            return (base, offset + u64::from(k));
        }
        (addr, offset)
    }

    fn rollback(&mut self, mark: usize) {
        while self.undo.len() > mark {
            match self.undo.pop().unwrap() {
                UndoEntry::Expr(k, Some(v)) => {
                    self.exprs.insert(k, v);
                }
                UndoEntry::Expr(k, None) => {
                    self.exprs.remove(&k);
                }
                UndoEntry::Const32(k, prev) => {
                    self.const32[k.0 as usize] = prev;
                }
                UndoEntry::Const64(k, Some(prev)) => {
                    self.const64.insert(k, prev);
                }
                UndoEntry::Const64(k, None) => {
                    self.const64.remove(&k);
                }
                UndoEntry::AddConst(k, prev) => {
                    self.add_const[k.0 as usize] = prev;
                }
                UndoEntry::Bound(k, prev) => {
                    self.non_wrap_bound[k.0 as usize] = prev;
                }
                UndoEntry::CheckedMax(k, prev) => {
                    self.checked_max[k.0 as usize] = prev;
                }
                UndoEntry::NonZero(k, prev) => {
                    self.non_zero[k.0 as usize] = prev;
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
                UndoEntry::MemRemove(idx, fact) => {
                    self.mem_facts.insert(idx, fact);
                }
                UndoEntry::MemClear(old) => {
                    self.mem_facts = old;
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

/// Evaluates a pure non-trapping 32-bit binary op on known constants.
fn fold_i32_bin_const(op: IntBinOp, ca: i32, cb: i32) -> Option<i32> {
    match op {
        IntBinOp::Add => Some(ca.wrapping_add(cb)),
        IntBinOp::Sub => Some(ca.wrapping_sub(cb)),
        IntBinOp::Mul => Some(ca.wrapping_mul(cb)),
        IntBinOp::DivS if cb != 0 && !(ca == i32::MIN && cb == -1) => Some(ca.wrapping_div(cb)),
        IntBinOp::DivU | IntBinOp::DivUNz if cb != 0 => Some(((ca as u32) / (cb as u32)) as i32),
        IntBinOp::RemS if cb != 0 => Some(if ca == i32::MIN && cb == -1 {
            0
        } else {
            ca.wrapping_rem(cb)
        }),
        IntBinOp::RemU | IntBinOp::RemUNz if cb != 0 => Some(((ca as u32) % (cb as u32)) as i32),
        IntBinOp::And => Some(ca & cb),
        IntBinOp::Or => Some(ca | cb),
        IntBinOp::Xor => Some(ca ^ cb),
        IntBinOp::Shl => Some(ca.wrapping_shl(cb as u32)),
        IntBinOp::ShrS => Some(ca.wrapping_shr(cb as u32)),
        IntBinOp::ShrU => Some(((ca as u32).wrapping_shr(cb as u32)) as i32),
        IntBinOp::Rotl => Some((ca as u32).rotate_left((cb as u32) & 31) as i32),
        IntBinOp::Rotr => Some((ca as u32).rotate_right((cb as u32) & 31) as i32),
        _ => None,
    }
}

fn fold_i32_cmp_const(op: CmpOp, ca: i32, cb: i32) -> bool {
    match op {
        CmpOp::Eq => ca == cb,
        CmpOp::Ne => ca != cb,
        CmpOp::LtS => ca < cb,
        CmpOp::LtU => (ca as u32) < (cb as u32),
        CmpOp::GtS => ca > cb,
        CmpOp::GtU => (ca as u32) > (cb as u32),
        CmpOp::LeS => ca <= cb,
        CmpOp::LeU => (ca as u32) <= (cb as u32),
        CmpOp::GeS => ca >= cb,
        CmpOp::GeU => (ca as u32) >= (cb as u32),
    }
}

/// Evaluates a pure non-trapping 64-bit binary op on known constants.
fn fold_i64_bin_const(op: IntBinOp, ca: i64, cb: i64) -> Option<i64> {
    match op {
        IntBinOp::Add => Some(ca.wrapping_add(cb)),
        IntBinOp::Sub => Some(ca.wrapping_sub(cb)),
        IntBinOp::Mul => Some(ca.wrapping_mul(cb)),
        IntBinOp::DivS if cb != 0 && !(ca == i64::MIN && cb == -1) => Some(ca.wrapping_div(cb)),
        IntBinOp::DivU | IntBinOp::DivUNz if cb != 0 => Some(((ca as u64) / (cb as u64)) as i64),
        IntBinOp::RemS if cb != 0 => Some(if ca == i64::MIN && cb == -1 {
            0
        } else {
            ca.wrapping_rem(cb)
        }),
        IntBinOp::RemU | IntBinOp::RemUNz if cb != 0 => Some(((ca as u64) % (cb as u64)) as i64),
        IntBinOp::And => Some(ca & cb),
        IntBinOp::Or => Some(ca | cb),
        IntBinOp::Xor => Some(ca ^ cb),
        IntBinOp::Shl => Some(ca.wrapping_shl(cb as u32)),
        IntBinOp::ShrS => Some(ca.wrapping_shr(cb as u32)),
        IntBinOp::ShrU => Some(((ca as u64).wrapping_shr(cb as u32)) as i64),
        IntBinOp::Rotl => Some((ca as u64).rotate_left((cb as u32) & 63) as i64),
        IntBinOp::Rotr => Some((ca as u64).rotate_right((cb as u32) & 63) as i64),
        _ => None,
    }
}

fn fold_i64_cmp_const(op: CmpOp, ca: i64, cb: i64) -> bool {
    match op {
        CmpOp::Eq => ca == cb,
        CmpOp::Ne => ca != cb,
        CmpOp::LtS => ca < cb,
        CmpOp::LtU => (ca as u64) < (cb as u64),
        CmpOp::GtS => ca > cb,
        CmpOp::GtU => (ca as u64) > (cb as u64),
        CmpOp::LeS => ca <= cb,
        CmpOp::LeU => (ca as u64) <= (cb as u64),
        CmpOp::GeS => ca >= cb,
        CmpOp::GeU => (ca as u64) >= (cb as u64),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SchoolbookMulHi {
    Vals(Val, Val),
    ValConst(Val, u64),
}

/// Recognizes schoolbook 64x64->128 unsigned high-word multiplication (`mul_hi_u(a, b)`)
/// split into 32-bit halves (`a_lo = a & 0xffffffff`, `a_hi = a >>u 32`, `b_lo`, `b_hi`):
///
/// 1. Full 4-term form (runtime `(a, b)`, squaring `a == b`, or 64-bit constant `b`):
///    `(((a_lo*b_lo)>>32 + (p1 & mask) + (p2 & mask)) >> 32) + (p1>>32) + (p2>>32) + (a_hi*b_hi)`
///    where `{p1, p2} = {a_lo*b_hi, a_hi*b_lo}`.
/// 2. Collapsed 2-term form (`b_hi == 0`, e.g. small constant `b <= 0xffffffff` or zero-extended `u32`):
///    `(((a_lo*b_lo)>>32 + (p2 & mask)) >> 32) + (p2>>32)` where `p2 = a_hi*b_lo`.
///
/// Exact for all 64-bit unsigned inputs because intermediate sums never overflow `u64`.
fn try_fold_schoolbook_mul_hi_u(st: &GvnState, lhs: Val, rhs: Val) -> Option<SchoolbookMulHi> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Factor {
        Val(Val),
        Const(u64),
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Orig64 {
        Val(Val),
        Const(u64),
    }

    let factor_of = |v: Val| -> Factor {
        match st.get_const64(v) {
            Some(c) => Factor::Const(c as u64),
            None => Factor::Val(v),
        }
    };
    let extract_shr32 = |v: Val| -> Option<Val> {
        match st.def_op[v.0 as usize] {
            Some(Op::I64BinImm(IntBinOp::ShrU, x, 32)) => Some(x),
            Some(Op::I64Bin(IntBinOp::ShrU, x, sh)) if st.get_const64(sh) == Some(32) => Some(x),
            _ => None,
        }
    };
    let extract_low32 = |v: Val| -> Option<Val> {
        match st.def_op[v.0 as usize] {
            Some(Op::I64Bin(IntBinOp::And, x, y)) => {
                if st.get_const64(y) == Some(0xffff_ffff) {
                    Some(x)
                } else if st.get_const64(x) == Some(0xffff_ffff) {
                    Some(y)
                } else {
                    None
                }
            }
            Some(Op::I64ExtendI32U(w)) => match st.def_op[w.0 as usize] {
                Some(Op::I32WrapI64(orig)) => Some(orig),
                _ => None,
            },
            _ => None,
        }
    };
    let extract_mul_pair = |v: Val| -> Option<(Factor, Factor)> {
        match st.def_op[v.0 as usize] {
            Some(Op::I64Bin(IntBinOp::Mul, x, y)) => Some((factor_of(x), factor_of(y))),
            Some(Op::I64BinImm(IntBinOp::Mul, x, imm)) if imm >= 0 => {
                Some((factor_of(x), Factor::Const(imm as u64)))
            }
            Some(Op::I64BinImm(IntBinOp::Shl, x, sh)) if (1..=31).contains(&sh) => {
                Some((factor_of(x), Factor::Const(1u64 << (sh as u32))))
            }
            _ => None,
        }
    };
    let pair_matches = |p: (Factor, Factor), f1: Factor, f2: Factor| -> bool {
        (p.0 == f1 && p.1 == f2) || (p.0 == f2 && p.1 == f1)
    };
    let match_lo_hi_origin = |lo_f: Factor, hi_f: Factor| -> Option<Orig64> {
        match (lo_f, hi_f) {
            (Factor::Val(lo_v), Factor::Val(hi_v)) => {
                let o1 = extract_low32(lo_v)?;
                let o2 = extract_shr32(hi_v)?;
                (o1 == o2).then_some(Orig64::Val(o1))
            }
            (Factor::Const(lo_c), Factor::Const(hi_c))
                if lo_c <= 0xffff_ffff && hi_c <= 0xffff_ffff =>
            {
                Some(Orig64::Const((hi_c << 32) | lo_c))
            }
            _ => None,
        }
    };
    let flatten_add = |a: Val, b: Val, max_leaves: usize| -> Option<([Val; 4], usize)> {
        let mut leaves = [Val(0); 4];
        let mut len = 0usize;
        let mut stack = [Val(0); 8];
        let mut sp = 0usize;
        stack[sp] = b;
        sp += 1;
        stack[sp] = a;
        sp += 1;
        while sp > 0 {
            sp -= 1;
            let cur = stack[sp];
            match st.def_op[cur.0 as usize] {
                Some(Op::I64Bin(IntBinOp::Add, x, y)) => {
                    if len + sp + 2 > max_leaves || sp + 2 > stack.len() {
                        return None;
                    }
                    stack[sp] = y;
                    sp += 1;
                    stack[sp] = x;
                    sp += 1;
                }
                Some(Op::I64BinImm(IntBinOp::Shl, x, 1)) => {
                    if len + sp + 2 > max_leaves || sp + 2 > stack.len() {
                        return None;
                    }
                    stack[sp] = x;
                    sp += 1;
                    stack[sp] = x;
                    sp += 1;
                }
                _ => {
                    if len >= max_leaves {
                        return None;
                    }
                    leaves[len] = cur;
                    len += 1;
                }
            }
        }
        Some((leaves, len))
    };

    let (top, top_len) = flatten_add(lhs, rhs, 4)?;
    if top_len == 4 {
        // Form 1: 1 high-high product (`p3 = a_hi * b_hi`) + 3 `>>u 32` terms (`mid`, `p1`, `p2`).
        let mut p3_idx = None;
        let mut shr_vals = [Val(0); 3];
        let mut shr_len = 0usize;
        for (i, &lv) in top.iter().enumerate() {
            if let Some(u) = extract_shr32(lv) {
                if shr_len >= 3 {
                    return None;
                }
                shr_vals[shr_len] = u;
                shr_len += 1;
            } else if p3_idx.is_none() {
                p3_idx = Some(i);
            } else {
                return None;
            }
        }
        if shr_len != 3 {
            return None;
        }
        let p3_pair = extract_mul_pair(top[p3_idx?])?;
        // Among `shr_vals[0..3]`, identify `mid` (`Add` of 3 leaves) and `{p1, p2}` (two `Mul`s).
        for mi in 0..3 {
            let mid_v = shr_vals[mi];
            let Some(Op::I64Bin(IntBinOp::Add, ma, mb)) = st.def_op[mid_v.0 as usize] else {
                continue;
            };
            let p1 = shr_vals[(mi + 1) % 3];
            let p2 = shr_vals[(mi + 2) % 3];
            let (Some(p1_pair), Some(p2_pair)) = (extract_mul_pair(p1), extract_mul_pair(p2))
            else {
                continue;
            };
            let Some((ml, 3)) = flatten_add(ma, mb, 3) else {
                continue;
            };
            // `mid` leaves must be `{p0 >> 32, p1 & mask, p2 & mask}`.
            let mut p0_opt = None;
            let mut m_lows = [Val(0); 2];
            let mut m_low_len = 0usize;
            for &mv in &ml[..3] {
                if let Some(u) = extract_shr32(mv) {
                    if p0_opt.is_some() {
                        p0_opt = None;
                        break;
                    }
                    p0_opt = Some(u);
                } else if let Some(u) = extract_low32(mv) {
                    if m_low_len >= 2 {
                        m_low_len = 3;
                        break;
                    }
                    m_lows[m_low_len] = u;
                    m_low_len += 1;
                } else {
                    m_low_len = 3;
                    break;
                }
            }
            if m_low_len != 2 {
                continue;
            }
            let Some(p0) = p0_opt else {
                continue;
            };
            if !((m_lows[0] == p1 && m_lows[1] == p2) || (m_lows[0] == p2 && m_lows[1] == p1)) {
                continue;
            }
            let Some(p0_pair) = extract_mul_pair(p0) else {
                continue;
            };
            let (ah, bh) = p3_pair;
            for (a_lo, b_lo) in [(p0_pair.0, p0_pair.1), (p0_pair.1, p0_pair.0)] {
                let (Some(a_orig), Some(b_orig)) =
                    (match_lo_hi_origin(a_lo, ah), match_lo_hi_origin(b_lo, bh))
                else {
                    continue;
                };
                let cross_ok = (pair_matches(p1_pair, a_lo, bh) && pair_matches(p2_pair, ah, b_lo))
                    || (pair_matches(p1_pair, ah, b_lo) && pair_matches(p2_pair, a_lo, bh));
                if !cross_ok {
                    continue;
                }
                return match (a_orig, b_orig) {
                    (Orig64::Val(av), Orig64::Val(bv)) => Some(SchoolbookMulHi::Vals(av, bv)),
                    (Orig64::Val(av), Orig64::Const(bc)) => Some(SchoolbookMulHi::ValConst(av, bc)),
                    (Orig64::Const(ac), Orig64::Val(bv)) => Some(SchoolbookMulHi::ValConst(bv, ac)),
                    (Orig64::Const(_), Orig64::Const(_)) => None,
                };
            }
        }
        None
    } else if top_len == 2 {
        // Form 2 (`b_hi == 0`): `(mid >>u 32) + (p2 >>u 32)` where `mid = (p0 >>u 32) + (p2 & mask)`.
        let u0 = extract_shr32(top[0])?;
        let u1 = extract_shr32(top[1])?;
        for (mid_v, p2) in [(u0, u1), (u1, u0)] {
            let Some(Op::I64Bin(IntBinOp::Add, ma, mb)) = st.def_op[mid_v.0 as usize] else {
                continue;
            };
            let Some(p2_pair) = extract_mul_pair(p2) else {
                continue;
            };
            let Some((ml, 2)) = flatten_add(ma, mb, 2) else {
                continue;
            };
            let p0 = if let (Some(u), Some(lo)) = (extract_shr32(ml[0]), extract_low32(ml[1]))
                && lo == p2
            {
                u
            } else if let (Some(u), Some(lo)) = (extract_shr32(ml[1]), extract_low32(ml[0]))
                && lo == p2
            {
                u
            } else {
                continue;
            };
            let Some(p0_pair) = extract_mul_pair(p0) else {
                continue;
            };
            for (a_lo, b_lo) in [(p0_pair.0, p0_pair.1), (p0_pair.1, p0_pair.0)] {
                for (a_hi, b_lo2) in [(p2_pair.0, p2_pair.1), (p2_pair.1, p2_pair.0)] {
                    if b_lo != b_lo2 {
                        continue;
                    }
                    let Some(Orig64::Val(av)) = match_lo_hi_origin(a_lo, a_hi) else {
                        continue;
                    };
                    match b_lo {
                        Factor::Const(bc) if bc <= 0xffff_ffff => {
                            return Some(SchoolbookMulHi::ValConst(av, bc));
                        }
                        Factor::Val(bv)
                            if extract_low32(bv).is_some()
                                || st.non_wrap_bound[bv.0 as usize]
                                    .is_some_and(|hi| hi <= u64::from(u32::MAX)) =>
                        {
                            return Some(SchoolbookMulHi::Vals(av, bv));
                        }
                        _ => {}
                    }
                }
            }
        }
        None
    } else {
        None
    }
}

/// Runs dominator-tree scoped GVN/CSE, post-inlining `const32` folding, `GlobalGet`/`MemSize`/`TableGet`/
/// alias-safe `Load` CSE, cross-block dominator `checked_max` bounds-check elimination, and wrap-safe
/// addressing-mode folding. Returns `(folded_any_branch, ir_mutated)`.
pub(super) fn run_dom_gvn_and_bce_with_scratch(
    ir: &mut IrFunc,
    dom: &CfgDom,
    module: &X64Module,
    effects: &ModuleEffects,
    allow_bce: bool,
    budget: Option<&CompileBudget>,
    scratch: &mut Stage2Scratch,
) -> Res<(bool, bool)> {
    if dom.rpo.is_empty() {
        return Ok((false, false));
    }
    let mut folded_any_branch = false;
    let mut ir_mutated = false;
    let mut deferred_const_mul_hi: Vec<(u32, Val, Val, i64)> = Vec::new();

    let fixed_mem = module.fixed32.is_some();
    let mem_min_bytes = module
        .memory
        .map_or(0u64, |(min_p, _)| min_p.saturating_mul(65_536));
    let mem_max_bytes = module
        .memory
        .map_or(0u64, |(_, max_p)| max_p.saturating_mul(65_536));

    // Precompute exact function-level write/grow flags (so read-only globals, fixed memories, and
    // non-mutating functions keep facts valid across the ENTIRE dominator tree including joins & loops!).
    let mut fn_may_grow = false;
    let mut fn_writes_mem = false;
    let mut block_writes_mem = vec![false; ir.blocks.len()];
    let mut fn_writes_all_globals = false;
    let mut fn_writes_any_global = false;
    let mut fn_written_globals = std::mem::take(&mut scratch.fn_written_globals);
    fn_written_globals.clear();
    fn_written_globals.resize(effects.global_words, 0u64);
    let mut fn_writes_all_tables = false;
    let mut fn_written_tables = 0u64;
    let mut op_flags = 0u8;
    for &b in &dom.rpo {
        let mut blk_writes_mem = false;
        for inst in &ir.blocks[b as usize].insts {
            match inst.op {
                Op::Load { kind, checked, .. } => {
                    if !checked {
                        op_flags |= OP_FLAG_UNCHECKED_MEM;
                    }
                    match kind {
                        LoadKind::F64 => op_flags |= OP_FLAG_F64_LOAD,
                        LoadKind::V128 => op_flags |= OP_FLAG_V128_MEM,
                        LoadKind::I32Load8U => op_flags |= OP_FLAG_BYTE_LOAD,
                        _ => {}
                    }
                }
                Op::LoadMem {
                    kind: LoadKind::V128,
                    ..
                } => {
                    op_flags |= OP_FLAG_V128_MEM;
                }
                Op::Store { kind, checked, .. } => {
                    fn_writes_mem = true;
                    blk_writes_mem = true;
                    if !checked {
                        op_flags |= OP_FLAG_UNCHECKED_MEM;
                    }
                    match kind {
                        StoreKind::V128 => op_flags |= OP_FLAG_V128_MEM,
                        StoreKind::I8 => op_flags |= OP_FLAG_BYTE_STORE,
                        _ => {}
                    }
                }
                Op::StoreScaled { .. } => {
                    fn_writes_mem = true;
                    blk_writes_mem = true;
                }
                Op::V128StoreLane { checked, .. } => {
                    fn_writes_mem = true;
                    blk_writes_mem = true;
                    if !checked {
                        op_flags |= OP_FLAG_UNCHECKED_MEM;
                    }
                }
                Op::V128LoadLane { checked: false, .. } | Op::BoundsCheck { .. } => {
                    op_flags |= OP_FLAG_UNCHECKED_MEM;
                }
                Op::MemCopyConst {
                    dst_checked,
                    src_checked,
                    ..
                } => {
                    fn_writes_mem = true;
                    blk_writes_mem = true;
                    if !dst_checked || !src_checked {
                        op_flags |= OP_FLAG_UNCHECKED_MEM;
                    }
                }
                Op::MemFillConst { checked, .. } => {
                    fn_writes_mem = true;
                    blk_writes_mem = true;
                    if !checked {
                        op_flags |= OP_FLAG_UNCHECKED_MEM;
                    }
                }
                Op::MemCopy { .. }
                | Op::MemCopyIdx { .. }
                | Op::MemFill { .. }
                | Op::MemFillIdx { .. }
                | Op::MemInit { .. }
                | Op::StoreMem { .. }
                | Op::V128StoreLaneMem { .. }
                | Op::MemByteBlur3Div { .. }
                | Op::AtomicFence
                | Op::AtomicLoad { .. }
                | Op::AtomicStore { .. }
                | Op::AtomicRmw { .. }
                | Op::AtomicCmpxchg { .. }
                | Op::AtomicWait { .. }
                | Op::AtomicNotify { .. }
                | Op::F64x4BinMem { .. }
                | Op::SlpWideChain { .. }
                | Op::F64AxpyLoop { .. }
                | Op::VecElemLoop { .. } => {
                    fn_writes_mem = true;
                    blk_writes_mem = true;
                }
                Op::I32Bin(IntBinOp::DivU | IntBinOp::RemU, ..)
                | Op::I32BinImm(IntBinOp::DivU | IntBinOp::RemU, ..) => {
                    op_flags |= OP_FLAG_DIV_REM;
                }
                Op::Select { .. } | Op::CmpSelect { .. } => {
                    op_flags |= OP_FLAG_SELECT;
                }
                Op::MemGrow(_) | Op::MemGrowIdx { .. } => {
                    fn_writes_mem = true;
                    blk_writes_mem = true;
                    if !fixed_mem || !module.extra_memories.is_empty() {
                        fn_may_grow = true;
                    }
                }
                Op::GlobalSet(g, _) => {
                    let gi = g as usize;
                    if (gi >> 6) < fn_written_globals.len() {
                        fn_written_globals[gi >> 6] |= 1u64 << (gi & 63);
                        fn_writes_any_global = true;
                    }
                }
                Op::TableSet { table, .. }
                | Op::TableInit { table, .. }
                | Op::TableCopy {
                    dst_table: table, ..
                }
                | Op::TableGrow { table, .. }
                | Op::TableFill { table, .. } => {
                    if table < 64 {
                        fn_written_tables |= 1u64 << table;
                    } else {
                        fn_writes_all_tables = true;
                    }
                }
                Op::CallIndirect { .. } => {
                    fn_writes_mem = true;
                    blk_writes_mem = true;
                    if !fixed_mem || !module.extra_memories.is_empty() {
                        fn_may_grow = true;
                    }
                    fn_writes_all_globals = true;
                    fn_writes_any_global = true;
                    fn_writes_all_tables = true;
                }
                Op::Call { func, .. } => {
                    let f = func as usize;
                    if effects.writes_mem[f] {
                        fn_writes_mem = true;
                        blk_writes_mem = true;
                    }
                    if effects.grows_mem[f] {
                        fn_may_grow = true;
                        blk_writes_mem = true;
                    }
                    if effects.writes_all_globals[f] {
                        fn_writes_all_globals = true;
                        fn_writes_any_global = true;
                    } else {
                        for (dst, &src) in fn_written_globals
                            .iter_mut()
                            .zip(effects.written_globals_slice(f).iter())
                        {
                            if src != 0 {
                                *dst |= src;
                                fn_writes_any_global = true;
                            }
                        }
                    }
                    if effects.writes_all_tables[f] {
                        fn_writes_all_tables = true;
                    } else {
                        fn_written_tables |= effects.written_tables[f];
                    }
                }
                _ => {}
            }
        }
        match ir.blocks[b as usize].term {
            Term::CallIndirectCatch { .. } => {
                fn_writes_mem = true;
                blk_writes_mem = true;
                if !fixed_mem || !module.extra_memories.is_empty() {
                    fn_may_grow = true;
                }
                fn_writes_all_globals = true;
                fn_writes_any_global = true;
                fn_writes_all_tables = true;
            }
            Term::CallCatch { func, .. } => {
                let f = func as usize;
                if effects.writes_mem[f] {
                    fn_writes_mem = true;
                    blk_writes_mem = true;
                }
                if effects.grows_mem[f] {
                    fn_may_grow = true;
                    blk_writes_mem = true;
                }
                if effects.writes_all_globals[f] {
                    fn_writes_all_globals = true;
                    fn_writes_any_global = true;
                } else {
                    for (dst, &src) in fn_written_globals
                        .iter_mut()
                        .zip(effects.written_globals_slice(f).iter())
                    {
                        if src != 0 {
                            *dst |= src;
                            fn_writes_any_global = true;
                        }
                    }
                }
                if effects.writes_all_tables[f] {
                    fn_writes_all_tables = true;
                } else {
                    fn_written_tables |= effects.written_tables[f];
                }
            }
            _ => {}
        }
        block_writes_mem[b as usize] = blk_writes_mem;
    }

    scratch.op_flags = op_flags;

    let n_vals = ir.val_tys.len();
    let mut subst = std::mem::take(&mut scratch.subst);
    if subst.capacity() > 16_384 && n_vals <= 4096 {
        subst = Vec::new();
    }
    // Cap `exprs` and `tables` bucket arrays after giant LPT-first functions so `clear()` on
    // hundreds of subsequent tiny functions never memsets 64 KiB+ of empty hashbrown ctrl bytes!
    let mut exprs = std::mem::take(&mut scratch.exprs);
    if exprs.capacity() > 2048 && n_vals <= 512 {
        exprs = fx_map_cap(n_vals.min(256));
    } else if exprs.capacity() > 16_384 && n_vals <= 4096 {
        exprs = fx_map_cap(n_vals);
    } else {
        exprs.clear();
    }
    let mut const32 = std::mem::take(&mut scratch.const32);
    const32.clear();
    if const32.capacity() > 16_384 && n_vals <= 4096 {
        const32.shrink_to(4096);
    }
    const32.resize(n_vals, None);
    let mut const64 = std::mem::take(&mut scratch.const64);
    if const64.capacity() > 1024 && n_vals <= 512 {
        const64 = fx_map();
    } else {
        const64.clear();
    }
    scratch.reduced_div_rem = false;
    let mut add_const = std::mem::take(&mut scratch.add_const);
    add_const.clear();
    if add_const.capacity() > 16_384 && n_vals <= 4096 {
        add_const.shrink_to(4096);
    }
    add_const.resize(n_vals, None);
    let mut non_wrap_bound = std::mem::take(&mut scratch.non_wrap_bound);
    non_wrap_bound.clear();
    if non_wrap_bound.capacity() > 16_384 && n_vals <= 4096 {
        non_wrap_bound.shrink_to(4096);
    }
    non_wrap_bound.resize(n_vals, None);
    let mut checked_max = std::mem::take(&mut scratch.checked_max);
    checked_max.clear();
    if checked_max.capacity() > 16_384 && n_vals <= 4096 {
        checked_max.shrink_to(4096);
    }
    checked_max.resize(n_vals, None);
    let mut non_zero = std::mem::take(&mut scratch.non_zero);
    non_zero.clear();
    if non_zero.capacity() > 16_384 && n_vals <= 4096 {
        non_zero.shrink_to(4096);
    }
    non_zero.resize(n_vals, false);
    let mut globals = std::mem::take(&mut scratch.globals);
    globals.clear();
    globals.resize(module.globals.len(), None);
    let mut tables = std::mem::take(&mut scratch.tables);
    if tables.capacity() > 1024 && n_vals <= 512 {
        tables = fx_map();
    } else {
        tables.clear();
    }
    let mut mem_facts = std::mem::take(&mut scratch.mem_facts);
    mem_facts.clear();
    let mut rel_facts = std::mem::take(&mut scratch.rel_facts);
    rel_facts.clear();
    let mut gc_exact_types = std::mem::take(&mut scratch.gc_exact_types);
    gc_exact_types.clear();
    if gc_exact_types.capacity() > 16_384 && n_vals <= 4096 {
        gc_exact_types.shrink_to(4096);
    }
    gc_exact_types.resize(n_vals, None);
    let mut gc_type_facts = std::mem::take(&mut scratch.gc_type_facts);
    gc_type_facts.clear();
    let mut gc_field_epochs = std::mem::take(&mut scratch.gc_field_epochs);
    if gc_field_epochs.capacity() > 1024 && n_vals <= 512 {
        gc_field_epochs = fx_map();
    } else {
        gc_field_epochs.clear();
    }
    let mut undo = std::mem::take(&mut scratch.undo);
    undo.clear();
    if undo.capacity() > 16_384 && n_vals <= 4096 {
        undo.shrink_to(4096);
    }
    let mut def_op = std::mem::take(&mut scratch.gvn_def_op);
    def_op.clear();
    if def_op.capacity() > 16_384 && n_vals <= 4096 {
        def_op.shrink_to(4096);
    }
    def_op.resize(n_vals, None);

    let mut st = GvnState {
        module,
        effects,
        fn_may_grow,
        fn_writes_mem,
        fn_writes_all_globals,
        fn_writes_any_global,
        fn_written_globals,
        fn_writes_all_tables,
        fn_written_tables,
        mem_min_bytes,
        mem_max_bytes,
        n_vals,
        subst,
        any_subst: false,
        record_undo: false,
        exprs,
        const32,
        const64,
        add_const,
        non_wrap_bound,
        checked_max,
        non_zero,
        globals,
        mem_size: None,
        tables,
        mem_facts,
        rel_facts,
        gc_exact_types,
        gc_type_facts,
        gc_field_epochs,
        undo,
        def_op,
        grow_epoch: 1,
        glob_epoch: 1,
        tbl_epoch: 1,
        gc_write_epoch: 1,
        gc_alloc_epoch: 1,
    };

    #[derive(Clone, Copy)]
    enum EdgeFact {
        None,
        Bound(Val, u64),
        LtU(Val, Val),
        LeU(Val, Val),
        NonZero(Val),
        RefTest(Val, bool, crate::x64::ir::GcHeapTarget, bool),
    }

    // Iterative DFS over dominator tree: `(block_id, edge_fact)` / `Exit { mark, epochs }`.
    // Track how many sibling `Enter` actions remain below us on `stack`: when `pending_enters == 0`
    // (always true for 1-block functions and along the final rightmost path of any dom tree),
    // no later sibling will ever read rolled-back state, so skip pushing `Exit` and `undo` entries!
    enum DfsAction {
        Enter(u32, EdgeFact),
        Exit {
            mark: usize,
            epochs: (u32, u32, u32, u32, u32),
        },
    }
    let mut stack: Vec<DfsAction> = vec![DfsAction::Enter(0, EdgeFact::None)];
    let mut pending_enters: usize = 1;
    let mut steps = 0usize;
    let mut pool = std::mem::take(&mut ir.val_pool);

    let mut out_insts = std::mem::take(&mut scratch.out_insts);
    while let Some(act) = stack.pop() {
        steps += 1;
        if let Some(bg) = budget
            && (steps & 255) == 0
        {
            ir.val_pool = pool;
            bg.check_deadline()?;
            pool = std::mem::take(&mut ir.val_pool);
        }
        match act {
            DfsAction::Exit { mark, epochs } => {
                st.rollback(mark);
                st.grow_epoch = epochs.0;
                st.glob_epoch = epochs.1;
                st.tbl_epoch = epochs.2;
                st.gc_write_epoch = epochs.3;
                st.gc_alloc_epoch = epochs.4;
            }
            DfsAction::Enter(bid, edge_fact) => {
                pending_enters -= 1;
                let need_undo = pending_enters > 0;
                st.record_undo = need_undo;
                if need_undo {
                    let mark = st.undo.len();
                    let saved_epochs = (
                        st.grow_epoch,
                        st.glob_epoch,
                        st.tbl_epoch,
                        st.gc_write_epoch,
                        st.gc_alloc_epoch,
                    );
                    stack.push(DfsAction::Exit {
                        mark,
                        epochs: saved_epochs,
                    });
                }

                // Apply branch-refined range & non-zero facts when this block is uniquely dominated by one branch edge.
                match edge_fact {
                    EdgeFact::None => {}
                    EdgeFact::Bound(v, b) => st.tighten_bound(v, b),
                    EdgeFact::LtU(x, y) => {
                        st.mark_non_zero(y);
                        st.push_rel_fact(x, y, true);
                        if ir.val_tys[x.0 as usize] == Ty::I32 {
                            if let Some(by) = st.non_wrap_bound[y.0 as usize]
                                && by > 0
                            {
                                st.tighten_bound(x, by - 1);
                            }
                            if let Some(cy) = st.checked_max[y.0 as usize] {
                                st.record_checked(x, cy.saturating_add(1));
                            }
                        }
                    }
                    EdgeFact::LeU(x, y) => {
                        st.push_rel_fact(x, y, false);
                        if ir.val_tys[x.0 as usize] == Ty::I32 {
                            if let Some(by) = st.non_wrap_bound[y.0 as usize] {
                                st.tighten_bound(x, by);
                            }
                            if let Some(cy) = st.checked_max[y.0 as usize] {
                                st.record_checked(x, cy);
                            }
                        }
                    }
                    EdgeFact::NonZero(v) => st.mark_non_zero(v),
                    EdgeFact::RefTest(v, nullable, heap, is_true) => {
                        if is_true && !nullable {
                            st.mark_non_zero(v);
                        }
                        st.push_gc_type_fact(v, nullable, heap, is_true);
                    }
                }

                // For multi-predecessor joins / loop headers, prove inductive `u32` upper bounds
                // on `Ty::I32` block parameters when EVERY non-self incoming edge proves an upper
                // bound (via dominating bounds, constants, or up to 4 single-pred branch guards).
                if dom.preds(bid).len() > 1 && !ir.blocks[bid as usize].params.is_empty() {
                    refine_join_param_bounds(bid, ir, &pool, dom, &mut st);
                }

                // At multi-predecessor joins/loops, conservatively invalidate mutable state (read-only facts persist!).
                // Preserve `mem_facts` across pure read-only 1-level diamonds (`if cond { load ... }`) where
                // every predecessor is either `idom` itself or a single-pred read-only child of `idom`.
                if dom.preds(bid).len() > 1 {
                    if st.fn_may_grow {
                        st.grow_epoch = st.grow_epoch.wrapping_add(1);
                    }
                    if st.fn_writes_mem {
                        let idom_b = dom.idom[bid as usize];
                        let mem_clean_join = idom_b != u32::MAX
                            && dom.preds(bid).iter().all(|&p| {
                                p == idom_b
                                    || (!block_writes_mem[p as usize]
                                        && dom.preds(p).len() == 1
                                        && dom.preds(p)[0] == idom_b)
                            });
                        if !mem_clean_join {
                            st.clear_mem_facts();
                        }
                    }
                    if st.fn_writes_all_globals || st.fn_writes_any_global {
                        st.glob_epoch = st.glob_epoch.wrapping_add(1);
                    }
                    if st.fn_writes_all_tables || st.fn_written_tables != 0 {
                        st.tbl_epoch = st.tbl_epoch.wrapping_add(1);
                    }
                    if ir.uses_gc {
                        st.gc_write_epoch = st.gc_write_epoch.wrapping_add(1);
                        st.gc_alloc_epoch = st.gc_alloc_epoch.wrapping_add(1);
                    }
                }

                let bb = &mut ir.blocks[bid as usize];
                out_insts.clear();
                for mut inst in bb.insts.drain(..) {
                    if st.any_subst {
                        rewrite_op_uses(&mut inst.op, &mut pool, &st.subst);
                    }

                    // Promote newly-known constant `MemCopy`/`MemFill` lengths (<= 128) after inlining/GVN.
                    if !module.memory64 {
                        match inst.op {
                            Op::MemCopy { dst, src, len } => {
                                if let Some(c) = st.const32[len.0 as usize]
                                    && (c as u32) <= 128
                                {
                                    inst.op = Op::MemCopyConst {
                                        dst,
                                        src,
                                        len: c as u32,
                                        dst_checked: false,
                                        src_checked: false,
                                    };
                                    ir_mutated = true;
                                }
                            }
                            Op::MemFill { dst, val, len } => {
                                if let Some(c) = st.const32[len.0 as usize]
                                    && (c as u32) <= 128
                                {
                                    inst.op = Op::MemFillConst {
                                        dst,
                                        val,
                                        len: c as u32,
                                        checked: false,
                                    };
                                    ir_mutated = true;
                                }
                            }
                            _ => {}
                        }
                    }

                    // Wrap-safe addressing-mode folding + cross-block dominator BCE + alias-aware Load/Store forwarding.
                    match &mut inst.op {
                        Op::BoundsCheck { addr, end_off, .. } => {
                            if allow_bce && st.is_checked(*addr, *end_off) {
                                ir_mutated = true;
                                continue;
                            }
                            st.record_checked(*addr, *end_off);
                            if let Some(res) = inst.res {
                                st.def_op[res.0 as usize] = Some(inst.op);
                            }
                            out_insts.push(inst);
                            continue;
                        }
                        Op::Load {
                            kind,
                            addr,
                            offset,
                            checked,
                        } => {
                            let (na, noff) = st.try_fold_addr(*addr, *offset);
                            if na != *addr || noff != *offset {
                                *addr = na;
                                *offset = noff;
                                ir_mutated = true;
                            }
                            let sz = kind.bytes();
                            let end = (*offset).saturating_add(sz);
                            let is_safe = *checked || st.is_checked(*addr, end);
                            if allow_bce && is_safe {
                                *checked = true;
                            }
                            let const_addr = if module.memory64 {
                                None
                            } else {
                                st.const32[addr.0 as usize]
                                    .map(|c| u64::from(c as u32).saturating_add(*offset))
                            };
                            if is_safe
                                && let Some(res) = inst.res
                                && let Some(prev_v) =
                                    st.find_forward_val(*addr, const_addr, *offset, *kind)
                            {
                                // Dominated by an identical load or exact-width store with no aliasing write -> forward!
                                st.record_checked(*addr, end);
                                st.set_subst(res, prev_v);
                                continue;
                            }
                            st.record_checked(*addr, end);
                            if let Some(res) = inst.res {
                                st.push_mem_fact(MemFact {
                                    addr: *addr,
                                    const_addr,
                                    offset: *offset,
                                    size: sz,
                                    kind: MemFactKind::Load(*kind),
                                    val: res,
                                    val_ty: ir.val_tys[res.0 as usize],
                                });
                                match *kind {
                                    LoadKind::I32Load8U | LoadKind::I64Load8U => {
                                        st.tighten_bound(res, 255)
                                    }
                                    LoadKind::I32Load16U | LoadKind::I64Load16U => {
                                        st.tighten_bound(res, 65_535)
                                    }
                                    LoadKind::I64Load32U => {
                                        st.tighten_bound(res, u64::from(u32::MAX))
                                    }
                                    _ => {}
                                }
                            }
                            if let Some(res) = inst.res {
                                st.def_op[res.0 as usize] = Some(inst.op);
                            }
                            out_insts.push(inst);
                            continue;
                        }
                        Op::Store {
                            kind,
                            addr,
                            val,
                            offset,
                            checked,
                        } => {
                            // Narrow stores (`i32.store8`, `i32.store16`) already truncate to 8/16 bits.
                            match *kind {
                                StoreKind::I8 => {
                                    if let Some(Op::I32BinImm(IntBinOp::And, x, m)) =
                                        st.def_op[val.0 as usize]
                                        && (m & 0xff) == 0xff
                                    {
                                        *val = x;
                                        ir_mutated = true;
                                    }
                                }
                                StoreKind::I16 => {
                                    if let Some(Op::I32BinImm(IntBinOp::And, x, m)) =
                                        st.def_op[val.0 as usize]
                                        && (m & 0xffff) == 0xffff
                                    {
                                        *val = x;
                                        ir_mutated = true;
                                    }
                                }
                                _ => {}
                            }
                            let (na, noff) = st.try_fold_addr(*addr, *offset);
                            if na != *addr || noff != *offset {
                                *addr = na;
                                *offset = noff;
                                ir_mutated = true;
                            }
                            let sz = kind.bytes();
                            let end = (*offset).saturating_add(sz);
                            if allow_bce && (*checked || st.is_checked(*addr, end)) {
                                *checked = true;
                            }
                            st.record_checked(*addr, end);
                            let const_addr = if module.memory64 {
                                None
                            } else {
                                st.const32[addr.0 as usize]
                                    .map(|c| u64::from(c as u32).saturating_add(*offset))
                            };
                            st.kill_aliasing_mem_facts(*addr, const_addr, *offset, sz);
                            st.push_mem_fact(MemFact {
                                addr: *addr,
                                const_addr,
                                offset: *offset,
                                size: sz,
                                kind: MemFactKind::Store(*kind),
                                val: *val,
                                val_ty: ir.val_tys[val.0 as usize],
                            });
                            if let Some(res) = inst.res {
                                st.def_op[res.0 as usize] = Some(inst.op);
                            }
                            out_insts.push(inst);
                            continue;
                        }
                        Op::V128LoadLane {
                            width,
                            addr,
                            offset,
                            checked,
                            ..
                        } => {
                            let (na, noff) = st.try_fold_addr(*addr, *offset);
                            if na != *addr || noff != *offset {
                                *addr = na;
                                *offset = noff;
                                ir_mutated = true;
                            }
                            let end = (*offset).saturating_add(u64::from(*width));
                            if allow_bce && (*checked || st.is_checked(*addr, end)) {
                                *checked = true;
                            }
                            st.record_checked(*addr, end);
                            if let Some(res) = inst.res {
                                st.def_op[res.0 as usize] = Some(inst.op);
                            }
                            out_insts.push(inst);
                            continue;
                        }
                        Op::V128StoreLane {
                            width,
                            addr,
                            offset,
                            checked,
                            ..
                        } => {
                            let (na, noff) = st.try_fold_addr(*addr, *offset);
                            if na != *addr || noff != *offset {
                                *addr = na;
                                *offset = noff;
                                ir_mutated = true;
                            }
                            let sz = u64::from(*width);
                            let end = (*offset).saturating_add(sz);
                            if allow_bce && (*checked || st.is_checked(*addr, end)) {
                                *checked = true;
                            }
                            st.record_checked(*addr, end);
                            let const_addr = if module.memory64 {
                                None
                            } else {
                                st.const32[addr.0 as usize]
                                    .map(|c| u64::from(c as u32).saturating_add(*offset))
                            };
                            st.kill_aliasing_mem_facts(*addr, const_addr, *offset, sz);
                            if let Some(res) = inst.res {
                                st.def_op[res.0 as usize] = Some(inst.op);
                            }
                            out_insts.push(inst);
                            continue;
                        }
                        Op::MemCopyConst {
                            dst,
                            src,
                            len,
                            dst_checked,
                            src_checked,
                        } => {
                            let end = u64::from(*len);
                            let dst_ok = *dst_checked || st.is_checked(*dst, end);
                            let src_ok = *src_checked || st.is_checked(*src, end);

                            // If every lane of `src[0..len]` is already live in dominating SSA
                            // `mem_facts` (`Load`/`Store` of exact 4/8-byte lanes, <= 4 stores),
                            // lower `MemCopyConst` directly to `BoundsCheck`(s) + checked `Store`s.
                            // This eliminates store-to-load forwarding (STLF) stalls and redundant
                            // loads while preserving exact overlap (`memmove`) and zero-write OOB
                            // trap semantics (all source values are already snapped in SSA regs
                            // and both bounds checks execute before any store).
                            let mut forwarded_lanes: [(u32, Val, StoreKind); 4] =
                                [(0, Val(0), StoreKind::I64); 4];
                            let mut n_lanes = 0usize;
                            if allow_bce && *len > 0 && *len <= 32 && (*len & 3) == 0 {
                                let (mut s_base, mut s_off) = st.try_fold_addr(*src, 0);
                                if s_off.saturating_add(end) > i32::MAX as u64 {
                                    s_base = *src;
                                    s_off = 0;
                                }
                                let s_const_base = if module.memory64 {
                                    None
                                } else {
                                    st.const32[s_base.0 as usize].map(|c| u64::from(c as u32))
                                };
                                let mut cur = 0u32;
                                let mut ok = true;
                                while cur < *len {
                                    if n_lanes >= 4 {
                                        ok = false;
                                        break;
                                    }
                                    let off = s_off + u64::from(cur);
                                    let ca = s_const_base.map(|cb| cb.saturating_add(off));
                                    if cur + 8 <= *len
                                        && let Some((v, sk)) =
                                            st.find_exact_lane_fact(s_base, ca, off, 8)
                                    {
                                        forwarded_lanes[n_lanes] = (cur, v, sk);
                                        n_lanes += 1;
                                        cur += 8;
                                    } else if let Some((v, sk)) =
                                        st.find_exact_lane_fact(s_base, ca, off, 4)
                                    {
                                        forwarded_lanes[n_lanes] = (cur, v, sk);
                                        n_lanes += 1;
                                        cur += 4;
                                    } else {
                                        ok = false;
                                        break;
                                    }
                                }
                                if !ok {
                                    n_lanes = 0;
                                }
                            }

                            if n_lanes > 0 {
                                ir_mutated = true;
                                if !dst_ok {
                                    out_insts.push(Inst {
                                        res: None,
                                        op: Op::BoundsCheck {
                                            addr: *dst,
                                            end_off: end,
                                            for_bulk: true,
                                        },
                                    });
                                }
                                if !src_ok {
                                    out_insts.push(Inst {
                                        res: None,
                                        op: Op::BoundsCheck {
                                            addr: *src,
                                            end_off: end,
                                            for_bulk: true,
                                        },
                                    });
                                }
                                st.record_checked(*dst, end);
                                st.record_checked(*src, end);
                                let (mut d_base, mut d_off) = st.try_fold_addr(*dst, 0);
                                if d_off.saturating_add(end) > i32::MAX as u64 {
                                    d_base = *dst;
                                    d_off = 0;
                                }
                                for &(lane_off, val, store_kind) in &forwarded_lanes[..n_lanes] {
                                    let off = d_off + u64::from(lane_off);
                                    let sz = store_kind.bytes();
                                    let ca = if module.memory64 {
                                        None
                                    } else {
                                        st.const32[d_base.0 as usize]
                                            .map(|c| u64::from(c as u32).saturating_add(off))
                                    };
                                    st.kill_aliasing_mem_facts(d_base, ca, off, sz);
                                    st.push_mem_fact(MemFact {
                                        addr: d_base,
                                        const_addr: ca,
                                        offset: off,
                                        size: sz,
                                        kind: MemFactKind::Store(store_kind),
                                        val,
                                        val_ty: ir.val_tys[val.0 as usize],
                                    });
                                    out_insts.push(Inst {
                                        res: None,
                                        op: Op::Store {
                                            kind: store_kind,
                                            addr: d_base,
                                            val,
                                            offset: off,
                                            checked: true,
                                        },
                                    });
                                }
                                continue;
                            }

                            if allow_bce && dst_ok {
                                *dst_checked = true;
                            }
                            if allow_bce && src_ok {
                                *src_checked = true;
                            }
                            st.record_checked(*dst, end);
                            st.record_checked(*src, end);
                            st.clear_mem_facts();
                            if let Some(res) = inst.res {
                                st.def_op[res.0 as usize] = Some(inst.op);
                            }
                            out_insts.push(inst);
                            continue;
                        }
                        Op::MemFillConst {
                            dst, len, checked, ..
                        } => {
                            let end = u64::from(*len);
                            if allow_bce && (*checked || st.is_checked(*dst, end)) {
                                *checked = true;
                            }
                            st.record_checked(*dst, end);
                            st.clear_mem_facts();
                            if let Some(res) = inst.res {
                                st.def_op[res.0 as usize] = Some(inst.op);
                            }
                            out_insts.push(inst);
                            continue;
                        }
                        Op::MemCopy { .. }
                        | Op::MemCopyIdx { .. }
                        | Op::MemFill { .. }
                        | Op::MemFillIdx { .. }
                        | Op::MemInit { .. }
                        | Op::StoreMem { .. }
                        | Op::V128StoreLaneMem { .. }
                        | Op::MemByteBlur3Div { .. }
                        | Op::AtomicFence
                        | Op::AtomicLoad { .. }
                        | Op::AtomicStore { .. }
                        | Op::AtomicRmw { .. }
                        | Op::AtomicCmpxchg { .. }
                        | Op::AtomicWait { .. }
                        | Op::AtomicNotify { .. }
                        | Op::F64x4BinMem { .. }
                        | Op::SlpWideChain { .. }
                        | Op::F64AxpyLoop { .. }
                        | Op::VecElemLoop { .. } => {
                            st.clear_mem_facts();
                            if let Some(res) = inst.res {
                                st.def_op[res.0 as usize] = Some(inst.op);
                            }
                            out_insts.push(inst);
                            continue;
                        }
                        Op::StructNew { ty, fields } => {
                            st.gc_alloc_epoch = st.gc_alloc_epoch.wrapping_add(1);
                            if let Some(res) = inst.res {
                                let ty_u = *ty;
                                let fields_r = *fields;
                                st.gc_exact_types[res.0 as usize] = Some(GcExactType::Concrete(
                                    st.module.type_canon[ty_u as usize],
                                ));
                                st.mark_non_zero(res);
                                if let crate::x64::module::GcCompositeInfo::Struct {
                                    fields: ref sfields,
                                    ..
                                } = st.module.gc_type(ty_u).composite
                                {
                                    let fvals = &pool[fields_r.start as usize
                                        ..fields_r.start as usize + fields_r.len as usize];
                                    for (fi, (sf, &fv)) in
                                        sfields.iter().zip(fvals.iter()).enumerate()
                                    {
                                        let exact_kind = match sf.storage {
                                            crate::x64::module::GcStorageKind::I32 => {
                                                Some(crate::x64::ir::GcFieldLoadKind::Val(Ty::I32))
                                            }
                                            crate::x64::module::GcStorageKind::I64
                                            | crate::x64::module::GcStorageKind::GcRef
                                            | crate::x64::module::GcStorageKind::ExternRef
                                            | crate::x64::module::GcStorageKind::OtherRef => {
                                                Some(crate::x64::ir::GcFieldLoadKind::Val(Ty::I64))
                                            }
                                            crate::x64::module::GcStorageKind::F32 => {
                                                Some(crate::x64::ir::GcFieldLoadKind::Val(Ty::F32))
                                            }
                                            crate::x64::module::GcStorageKind::F64 => {
                                                Some(crate::x64::ir::GcFieldLoadKind::Val(Ty::F64))
                                            }
                                            crate::x64::module::GcStorageKind::V128 => {
                                                Some(crate::x64::ir::GcFieldLoadKind::Val(Ty::V128))
                                            }
                                            crate::x64::module::GcStorageKind::I8
                                            | crate::x64::module::GcStorageKind::I16 => None,
                                        };
                                        if let Some(lk) = exact_kind {
                                            let is_traced =
                                                X64Module::storage_ref_kind(sf.storage).is_traced();
                                            let key = if !sf.mutable && !is_traced {
                                                GvnKey::ImmStructGet(ty_u, fi as u32, lk, res)
                                            } else {
                                                let w_ep = if sf.mutable {
                                                    st.gc_struct_write_epoch(ty_u, fi as u32)
                                                } else {
                                                    0
                                                };
                                                let a_ep =
                                                    if is_traced { st.gc_alloc_epoch } else { 0 };
                                                GvnKey::MutStructGet(
                                                    ty_u, fi as u32, lk, res, w_ep, a_ep,
                                                )
                                            };
                                            st.insert_expr(key, fv);
                                        }
                                    }
                                }
                                st.def_op[res.0 as usize] = Some(inst.op);
                            }
                            out_insts.push(inst);
                            continue;
                        }
                        Op::StructNewDefault(ty) => {
                            st.gc_alloc_epoch = st.gc_alloc_epoch.wrapping_add(1);
                            if let Some(res) = inst.res {
                                st.gc_exact_types[res.0 as usize] =
                                    Some(GcExactType::Concrete(st.module.type_canon[*ty as usize]));
                                st.mark_non_zero(res);
                                st.def_op[res.0 as usize] = Some(inst.op);
                            }
                            out_insts.push(inst);
                            continue;
                        }
                        Op::ArrayNew { ty, .. }
                        | Op::ArrayNewDefault { ty, .. }
                        | Op::ArrayNewFixed { ty, .. }
                        | Op::ArrayNewData { ty, .. }
                        | Op::ArrayNewElem { ty, .. } => {
                            st.gc_alloc_epoch = st.gc_alloc_epoch.wrapping_add(1);
                            if let Some(res) = inst.res {
                                st.gc_exact_types[res.0 as usize] =
                                    Some(GcExactType::Concrete(st.module.type_canon[*ty as usize]));
                                st.mark_non_zero(res);
                                st.def_op[res.0 as usize] = Some(inst.op);
                            }
                            out_insts.push(inst);
                            continue;
                        }
                        Op::AnyConvertExtern(_) => {
                            st.gc_alloc_epoch = st.gc_alloc_epoch.wrapping_add(1);
                            if let Some(res) = inst.res {
                                st.def_op[res.0 as usize] = Some(inst.op);
                            }
                            out_insts.push(inst);
                            continue;
                        }
                        Op::GcNull => {
                            if let Some(res) = inst.res {
                                st.gc_exact_types[res.0 as usize] = Some(GcExactType::Null);
                            }
                        }
                        Op::RefI31(_) | Op::GcConstI31(_) => {
                            if let Some(res) = inst.res {
                                st.gc_exact_types[res.0 as usize] = Some(GcExactType::I31);
                                st.mark_non_zero(res);
                            }
                        }
                        Op::I64Eqz(v) if ir.uses_gc => {
                            let val_v = *v;
                            if st.gc_exact_types[val_v.0 as usize] == Some(GcExactType::Null) {
                                inst.op = Op::ConstI32(1);
                                ir_mutated = true;
                            } else if st.non_zero[val_v.0 as usize]
                                || matches!(
                                    st.gc_exact_types[val_v.0 as usize],
                                    Some(GcExactType::I31 | GcExactType::Concrete(_))
                                )
                            {
                                inst.op = Op::ConstI32(0);
                                ir_mutated = true;
                            }
                        }
                        Op::StructSet {
                            ty,
                            field,
                            obj,
                            val,
                        } => {
                            let ty_u = *ty;
                            let field_u = *field;
                            let obj_v = *obj;
                            let val_v = *val;
                            st.mark_non_zero(obj_v);
                            st.bump_gc_field_epoch(ty_u, field_u);
                            if let crate::x64::module::GcCompositeInfo::Struct {
                                ref fields, ..
                            } = st.module.gc_type(ty_u).composite
                                && let Some(sf) = fields.get(field_u as usize)
                            {
                                let exact_kind = match sf.storage {
                                    crate::x64::module::GcStorageKind::I32 => {
                                        Some(crate::x64::ir::GcFieldLoadKind::Val(Ty::I32))
                                    }
                                    crate::x64::module::GcStorageKind::I64
                                    | crate::x64::module::GcStorageKind::GcRef
                                    | crate::x64::module::GcStorageKind::ExternRef
                                    | crate::x64::module::GcStorageKind::OtherRef => {
                                        Some(crate::x64::ir::GcFieldLoadKind::Val(Ty::I64))
                                    }
                                    crate::x64::module::GcStorageKind::F32 => {
                                        Some(crate::x64::ir::GcFieldLoadKind::Val(Ty::F32))
                                    }
                                    crate::x64::module::GcStorageKind::F64 => {
                                        Some(crate::x64::ir::GcFieldLoadKind::Val(Ty::F64))
                                    }
                                    crate::x64::module::GcStorageKind::V128 => {
                                        Some(crate::x64::ir::GcFieldLoadKind::Val(Ty::V128))
                                    }
                                    crate::x64::module::GcStorageKind::I8
                                    | crate::x64::module::GcStorageKind::I16 => None,
                                };
                                if let Some(lk) = exact_kind {
                                    let is_traced =
                                        X64Module::storage_ref_kind(sf.storage).is_traced();
                                    let a_ep = if is_traced { st.gc_alloc_epoch } else { 0 };
                                    let w_ep = st.gc_struct_write_epoch(ty_u, field_u);
                                    st.insert_expr(
                                        GvnKey::MutStructGet(ty_u, field_u, lk, obj_v, w_ep, a_ep),
                                        val_v,
                                    );
                                }
                            }
                            out_insts.push(inst);
                            continue;
                        }
                        Op::StructGet {
                            ty,
                            field,
                            kind,
                            obj,
                        } => {
                            let obj_v = *obj;
                            st.mark_non_zero(obj_v);
                            if let Some(res) = inst.res {
                                let ty_u = *ty;
                                let field_u = *field;
                                let kind_v = *kind;
                                if let crate::x64::module::GcCompositeInfo::Struct {
                                    ref fields,
                                    ..
                                } = st.module.gc_type(ty_u).composite
                                    && let Some(sf) = fields.get(field_u as usize)
                                {
                                    let is_traced =
                                        X64Module::storage_ref_kind(sf.storage).is_traced();
                                    let key = if !sf.mutable && !is_traced {
                                        GvnKey::ImmStructGet(ty_u, field_u, kind_v, obj_v)
                                    } else {
                                        let w_ep = if sf.mutable {
                                            st.gc_struct_write_epoch(ty_u, field_u)
                                        } else {
                                            0
                                        };
                                        let a_ep = if is_traced { st.gc_alloc_epoch } else { 0 };
                                        GvnKey::MutStructGet(
                                            ty_u, field_u, kind_v, obj_v, w_ep, a_ep,
                                        )
                                    };
                                    if let Some(&prev_v) = st.exprs.get(&key) {
                                        st.set_subst(res, prev_v);
                                        ir_mutated = true;
                                        continue;
                                    }
                                    st.insert_expr(key, res);
                                }
                                st.def_op[res.0 as usize] = Some(inst.op);
                            }
                            out_insts.push(inst);
                            continue;
                        }
                        Op::ArrayLen(arr) => {
                            st.mark_non_zero(*arr);
                        }
                        Op::ArrayGet {
                            arr, idx, checked, ..
                        }
                        | Op::ArraySet {
                            arr, idx, checked, ..
                        } => {
                            let arr_v = *arr;
                            let idx_v = *idx;
                            if allow_bce && !*checked {
                                let proven_in_bounds = st
                                    .exprs
                                    .get(&GvnKey::ArrayLen(arr_v))
                                    .is_some_and(|&len_v| {
                                        st.eval_rel_u(CmpOp::LtU, idx_v, len_v) == Some(true)
                                    })
                                    || matches!(
                                        st.def_op[arr_v.0 as usize],
                                        Some(Op::ArrayNewFixed { elems, .. })
                                            if st.const32[idx_v.0 as usize]
                                                .is_some_and(|c| (c as u32) < elems.len)
                                                || st.non_wrap_bound[idx_v.0 as usize]
                                                    .is_some_and(|b| b < u64::from(elems.len))
                                    );
                                if proven_in_bounds {
                                    *checked = true;
                                    ir_mutated = true;
                                }
                            }
                            st.mark_non_zero(arr_v);
                            if let Some(res) = inst.res {
                                st.def_op[res.0 as usize] = Some(inst.op);
                            }
                            out_insts.push(inst);
                            continue;
                        }
                        Op::RefCast {
                            val,
                            nullable,
                            heap,
                        } => {
                            if let Some(res) = inst.res {
                                let val_v = *val;
                                let null_b = *nullable;
                                let heap_t = *heap;
                                let redundant = st
                                    .exprs
                                    .contains_key(&GvnKey::RefCast(val_v, false, heap_t))
                                    || (null_b
                                        && st
                                            .exprs
                                            .contains_key(&GvnKey::RefCast(val_v, true, heap_t)))
                                    || st.eval_gc_ref_test(val_v, null_b, heap_t) == Some(true);
                                if redundant {
                                    st.set_subst(res, val_v);
                                    ir_mutated = true;
                                    continue;
                                }
                                st.insert_expr(GvnKey::RefCast(val_v, null_b, heap_t), val_v);
                                st.push_gc_type_fact(val_v, null_b, heap_t, true);
                                st.push_gc_type_fact(res, null_b, heap_t, true);
                                if !null_b {
                                    st.mark_non_zero(val_v);
                                    st.mark_non_zero(res);
                                    st.insert_expr(GvnKey::RefCast(val_v, true, heap_t), val_v);
                                }
                                if let Some(ex) = st.gc_exact_types[val_v.0 as usize] {
                                    st.gc_exact_types[res.0 as usize] = Some(ex);
                                }
                                st.def_op[res.0 as usize] = Some(inst.op);
                            }
                            out_insts.push(inst);
                            continue;
                        }
                        Op::RefTest {
                            val,
                            nullable,
                            heap,
                        } => {
                            let val_v = *val;
                            let null_b = *nullable;
                            let heap_t = *heap;
                            let known = if st
                                .exprs
                                .contains_key(&GvnKey::RefCast(val_v, false, heap_t))
                                || (null_b
                                    && st.exprs.contains_key(&GvnKey::RefCast(val_v, true, heap_t)))
                            {
                                Some(true)
                            } else {
                                st.eval_gc_ref_test(val_v, null_b, heap_t)
                            };
                            if let Some(b) = known {
                                inst.op = Op::ConstI32(i32::from(b));
                                ir_mutated = true;
                            }
                        }
                        Op::MemGrow(_) | Op::MemGrowIdx { .. } => {
                            st.clear_mem_facts();
                            if st.module.fixed32.is_none() || !st.module.extra_memories.is_empty() {
                                st.grow_epoch = st.grow_epoch.wrapping_add(1);
                            }
                            if let Some(res) = inst.res {
                                st.def_op[res.0 as usize] = Some(inst.op);
                            }
                            out_insts.push(inst);
                            continue;
                        }
                        Op::MemSize => {
                            if let Some(res) = inst.res {
                                let ep = if st.fn_may_grow { st.grow_epoch } else { 0 };
                                if let Some((sep, sv)) = st.mem_size
                                    && sep == ep
                                {
                                    st.set_subst(res, sv);
                                    continue;
                                }
                                let prev = st.mem_size;
                                st.mem_size = Some((ep, res));
                                if st.record_undo {
                                    st.undo.push(UndoEntry::MemSize(prev));
                                }
                            }
                            if let Some(res) = inst.res {
                                st.def_op[res.0 as usize] = Some(inst.op);
                            }
                            out_insts.push(inst);
                            continue;
                        }
                        Op::GlobalGet(g) => {
                            if let Some(res) = inst.res {
                                let gi = *g as usize;
                                if gi < st.globals.len() {
                                    let ep = if st.fn_writes_global(*g) {
                                        st.glob_epoch
                                    } else {
                                        0
                                    };
                                    if let Some((gep, gv)) = st.globals[gi]
                                        && gep == ep
                                    {
                                        st.set_subst(res, gv);
                                        continue;
                                    }
                                    let prev = st.globals[gi].replace((ep, res));
                                    if st.record_undo {
                                        st.undo.push(UndoEntry::Global(*g, prev));
                                    }
                                }
                            }
                            if let Some(res) = inst.res {
                                st.def_op[res.0 as usize] = Some(inst.op);
                            }
                            out_insts.push(inst);
                            continue;
                        }
                        Op::GlobalSet(g, v) => {
                            let gi = *g as usize;
                            if gi < st.globals.len() {
                                let ep = if st.fn_writes_global(*g) {
                                    st.glob_epoch
                                } else {
                                    0
                                };
                                // Eliminate redundant no-op `global.set` writing the exact value
                                // already known to reside in `g` along the dominating path.
                                if let Some((gep, gv)) = st.globals[gi]
                                    && gep == ep
                                    && gv == *v
                                {
                                    ir_mutated = true;
                                    continue;
                                }
                                let prev = st.globals[gi].replace((ep, *v));
                                if st.record_undo {
                                    st.undo.push(UndoEntry::Global(*g, prev));
                                }
                            }
                            if let Some(res) = inst.res {
                                st.def_op[res.0 as usize] = Some(inst.op);
                            }
                            out_insts.push(inst);
                            continue;
                        }
                        Op::TableGet { table, idx } => {
                            if let Some(res) = inst.res {
                                let ep = if st.fn_writes_table(*table) {
                                    st.tbl_epoch
                                } else {
                                    0
                                };
                                let tkey = (*table, *idx);
                                if let Some(&(tep, tv)) = st.tables.get(&tkey)
                                    && tep == ep
                                {
                                    st.set_subst(res, tv);
                                    continue;
                                }
                                let prev = st.tables.insert(tkey, (ep, res));
                                if st.record_undo {
                                    st.undo.push(UndoEntry::Table(tkey, prev));
                                }
                            }
                            if let Some(res) = inst.res {
                                st.def_op[res.0 as usize] = Some(inst.op);
                            }
                            out_insts.push(inst);
                            continue;
                        }
                        Op::TableSet { .. }
                        | Op::TableInit { .. }
                        | Op::TableCopy { .. }
                        | Op::TableGrow { .. }
                        | Op::TableFill { .. } => {
                            st.tbl_epoch = st.tbl_epoch.wrapping_add(1);
                            if let Some(res) = inst.res {
                                st.def_op[res.0 as usize] = Some(inst.op);
                            }
                            out_insts.push(inst);
                            continue;
                        }
                        Op::Call { func, .. } => {
                            let f = *func as usize;
                            if st.effects.writes_mem[f] {
                                st.clear_mem_facts();
                            }
                            if st.effects.grows_mem[f] {
                                st.grow_epoch = st.grow_epoch.wrapping_add(1);
                            }
                            if st.effects.writes_all_globals[f]
                                || st.effects.written_globals_slice(f).iter().any(|&w| w != 0)
                            {
                                st.glob_epoch = st.glob_epoch.wrapping_add(1);
                            }
                            if st.effects.writes_all_tables[f] || st.effects.written_tables[f] != 0
                            {
                                st.tbl_epoch = st.tbl_epoch.wrapping_add(1);
                            }
                            if ir.uses_gc {
                                st.gc_write_epoch = st.gc_write_epoch.wrapping_add(1);
                                st.gc_alloc_epoch = st.gc_alloc_epoch.wrapping_add(1);
                            }
                            if let Some(res) = inst.res {
                                st.def_op[res.0 as usize] = Some(inst.op);
                            }
                            out_insts.push(inst);
                            continue;
                        }
                        Op::CallIndirect { .. } => {
                            st.clear_mem_facts();
                            if st.module.fixed32.is_none() || !st.module.extra_memories.is_empty() {
                                st.grow_epoch = st.grow_epoch.wrapping_add(1);
                            }
                            st.glob_epoch = st.glob_epoch.wrapping_add(1);
                            st.tbl_epoch = st.tbl_epoch.wrapping_add(1);
                            if ir.uses_gc {
                                st.gc_write_epoch = st.gc_write_epoch.wrapping_add(1);
                                st.gc_alloc_epoch = st.gc_alloc_epoch.wrapping_add(1);
                            }
                            if let Some(res) = inst.res {
                                st.def_op[res.0 as usize] = Some(inst.op);
                            }
                            out_insts.push(inst);
                            continue;
                        }
                        _ => {}
                    }

                    // Post-inlining `const32`/`const64` constant folding, single-const strength
                    // reduction (`I32Bin`/`I64Bin` -> `*BinImm`), and select folding.
                    if let Some(res) = inst.res {
                        match inst.op {
                            Op::I32Eqz(a) => {
                                if let Some(ca) = st.const32[a.0 as usize] {
                                    inst.op = Op::ConstI32(i32::from(ca == 0));
                                    ir_mutated = true;
                                }
                            }
                            Op::I64Eqz(a) => {
                                if let Some(ca) = st.get_const64(a) {
                                    inst.op = Op::ConstI32(i32::from(ca == 0));
                                    ir_mutated = true;
                                }
                            }
                            Op::I32WrapI64(a) => {
                                if let Some(ca) = st.get_const64(a) {
                                    inst.op = Op::ConstI32(ca as i32);
                                    ir_mutated = true;
                                } else {
                                    // Unwrap `(zext32(x) | (hi << 32))` and `wrap(ext32(x))` -> `x`.
                                    let mut cur = a;
                                    if let Some(Op::I64Bin(
                                        IntBinOp::Or | IntBinOp::Xor | IntBinOp::Add,
                                        x,
                                        y,
                                    )) = st.def_op[cur.0 as usize]
                                    {
                                        if st.get_const64(y).is_some_and(|c| (c as u32) == 0) {
                                            cur = x;
                                            inst.op = Op::I32WrapI64(cur);
                                            ir_mutated = true;
                                        } else if st.get_const64(x).is_some_and(|c| (c as u32) == 0)
                                        {
                                            cur = y;
                                            inst.op = Op::I32WrapI64(cur);
                                            ir_mutated = true;
                                        }
                                    }
                                    if let Some(Op::I64ExtendI32U(x) | Op::I64ExtendI32S(x)) =
                                        st.def_op[cur.0 as usize]
                                    {
                                        st.set_subst(res, x);
                                        ir_mutated = true;
                                        continue;
                                    }
                                }
                            }
                            Op::I64ExtendI32S(a) => {
                                if let Some(ca) = st.const32[a.0 as usize] {
                                    inst.op = Op::ConstI64(i64::from(ca));
                                    ir_mutated = true;
                                }
                            }
                            Op::I64ExtendI32U(a) => {
                                if let Some(ca) = st.const32[a.0 as usize] {
                                    inst.op = Op::ConstI64(i64::from(ca as u32));
                                    ir_mutated = true;
                                }
                            }
                            Op::I32BinImm(bop, a, imm) => {
                                if let Some(ca) = st.const32[a.0 as usize]
                                    && let Some(v) = fold_i32_bin_const(bop, ca, imm)
                                {
                                    inst.op = Op::ConstI32(v);
                                    ir_mutated = true;
                                } else if bop == IntBinOp::And {
                                    match st.def_op[a.0 as usize] {
                                        Some(Op::I32BinImm(IntBinOp::And, x, m1)) => {
                                            let m = m1 & imm;
                                            if m == m1 {
                                                st.set_subst(res, a);
                                                ir_mutated = true;
                                                continue;
                                            }
                                            inst.op = Op::I32BinImm(IntBinOp::And, x, m);
                                            ir_mutated = true;
                                        }
                                        Some(Op::Load {
                                            kind: LoadKind::I32Load8U,
                                            ..
                                        }) if (imm & 0xff) == 0xff => {
                                            st.set_subst(res, a);
                                            ir_mutated = true;
                                            continue;
                                        }
                                        Some(Op::Load {
                                            kind: LoadKind::I32Load16U,
                                            ..
                                        }) if (imm & 0xffff) == 0xffff => {
                                            st.set_subst(res, a);
                                            ir_mutated = true;
                                            continue;
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            Op::I64BinImm(bop, a, imm) => {
                                if let Some(ca) = st.get_const64(a) {
                                    let cb = if matches!(bop, IntBinOp::DivU | IntBinOp::RemU) {
                                        u64::from(imm as u32) as i64
                                    } else {
                                        i64::from(imm)
                                    };
                                    if let Some(v) = fold_i64_bin_const(bop, ca, cb) {
                                        inst.op = Op::ConstI64(v);
                                        ir_mutated = true;
                                    }
                                } else if bop == IntBinOp::And {
                                    if let Some(Op::I64BinImm(IntBinOp::And, x, m1)) =
                                        st.def_op[a.0 as usize]
                                    {
                                        let m = m1 & imm;
                                        if m == m1 {
                                            st.set_subst(res, a);
                                            ir_mutated = true;
                                            continue;
                                        }
                                        inst.op = Op::I64BinImm(IntBinOp::And, x, m);
                                        ir_mutated = true;
                                    }
                                } else if bop == IntBinOp::ShrU
                                    && ((imm as u32) & 63) >= 32
                                    && let Some(Op::I64Bin(IntBinOp::Or | IntBinOp::Xor, x, y)) =
                                        st.def_op[a.0 as usize]
                                {
                                    let sh = (imm as u32) & 63;
                                    if matches!(st.def_op[x.0 as usize], Some(Op::I64ExtendI32U(_)))
                                        && let Some(c) = st.get_const64(y)
                                    {
                                        inst.op = Op::ConstI64(((c as u64) >> sh) as i64);
                                        ir_mutated = true;
                                    } else if matches!(
                                        st.def_op[y.0 as usize],
                                        Some(Op::I64ExtendI32U(_))
                                    ) && let Some(c) = st.get_const64(x)
                                    {
                                        inst.op = Op::ConstI64(((c as u64) >> sh) as i64);
                                        ir_mutated = true;
                                    }
                                }
                            }
                            Op::I32Bin(bop, mut a, mut b) => {
                                if let (Some(ca), Some(cb)) =
                                    (st.const32[a.0 as usize], st.const32[b.0 as usize])
                                    && let Some(v) = fold_i32_bin_const(bop, ca, cb)
                                {
                                    inst.op = Op::ConstI32(v);
                                    ir_mutated = true;
                                } else {
                                    if matches!(
                                        bop,
                                        IntBinOp::Add
                                            | IntBinOp::Mul
                                            | IntBinOp::And
                                            | IntBinOp::Or
                                            | IntBinOp::Xor
                                    ) && st.const32[a.0 as usize].is_some()
                                        && st.const32[b.0 as usize].is_none()
                                    {
                                        std::mem::swap(&mut a, &mut b);
                                    }
                                    if let Some(cb) = st.const32[b.0 as usize] {
                                        match bop {
                                            IntBinOp::Add
                                            | IntBinOp::Sub
                                            | IntBinOp::Or
                                            | IntBinOp::Xor
                                                if cb == 0 =>
                                            {
                                                st.set_subst(res, a);
                                                ir_mutated = true;
                                                continue;
                                            }
                                            IntBinOp::And if cb == -1 => {
                                                st.set_subst(res, a);
                                                ir_mutated = true;
                                                continue;
                                            }
                                            IntBinOp::And | IntBinOp::Mul if cb == 0 => {
                                                inst.op = Op::ConstI32(0);
                                                ir_mutated = true;
                                            }
                                            IntBinOp::Mul
                                            | IntBinOp::DivS
                                            | IntBinOp::DivU
                                            | IntBinOp::DivUNz
                                                if cb == 1 =>
                                            {
                                                if matches!(
                                                    bop,
                                                    IntBinOp::DivS
                                                        | IntBinOp::DivU
                                                        | IntBinOp::DivUNz
                                                ) {
                                                    scratch.reduced_div_rem = true;
                                                }
                                                st.set_subst(res, a);
                                                ir_mutated = true;
                                                continue;
                                            }
                                            IntBinOp::RemS if cb == 1 || cb == -1 => {
                                                inst.op = Op::ConstI32(0);
                                                ir_mutated = true;
                                                scratch.reduced_div_rem = true;
                                            }
                                            IntBinOp::RemU | IntBinOp::RemUNz if cb == 1 => {
                                                inst.op = Op::ConstI32(0);
                                                ir_mutated = true;
                                                scratch.reduced_div_rem = true;
                                            }
                                            IntBinOp::Mul if (cb as u32).is_power_of_two() => {
                                                inst.op = Op::I32BinImm(
                                                    IntBinOp::Shl,
                                                    a,
                                                    (cb as u32).trailing_zeros() as i32,
                                                );
                                                ir_mutated = true;
                                            }
                                            IntBinOp::DivU | IntBinOp::DivUNz
                                                if (cb as u32).is_power_of_two() =>
                                            {
                                                inst.op = Op::I32BinImm(
                                                    IntBinOp::ShrU,
                                                    a,
                                                    (cb as u32).trailing_zeros() as i32,
                                                );
                                                ir_mutated = true;
                                                scratch.reduced_div_rem = true;
                                            }
                                            IntBinOp::RemU | IntBinOp::RemUNz
                                                if (cb as u32).is_power_of_two() =>
                                            {
                                                inst.op = Op::I32BinImm(
                                                    IntBinOp::And,
                                                    a,
                                                    ((cb as u32) - 1) as i32,
                                                );
                                                ir_mutated = true;
                                                scratch.reduced_div_rem = true;
                                            }
                                            IntBinOp::DivU | IntBinOp::DivUNz if cb != 0 => {
                                                inst.op = Op::I32BinImm(IntBinOp::DivU, a, cb);
                                                ir_mutated = true;
                                                scratch.reduced_div_rem = true;
                                            }
                                            IntBinOp::RemU | IntBinOp::RemUNz if cb != 0 => {
                                                inst.op = Op::I32BinImm(IntBinOp::RemU, a, cb);
                                                ir_mutated = true;
                                                scratch.reduced_div_rem = true;
                                            }
                                            IntBinOp::DivS | IntBinOp::RemS
                                                if cb != 0 && cb != -1 =>
                                            {
                                                inst.op = Op::I32BinImm(bop, a, cb);
                                                ir_mutated = true;
                                                scratch.reduced_div_rem = true;
                                            }
                                            IntBinOp::Shl
                                            | IntBinOp::ShrS
                                            | IntBinOp::ShrU
                                            | IntBinOp::Rotl
                                            | IntBinOp::Rotr => {
                                                let sh = (cb as u32) & 31;
                                                if sh == 0 {
                                                    st.set_subst(res, a);
                                                    ir_mutated = true;
                                                    continue;
                                                }
                                                inst.op = Op::I32BinImm(bop, a, sh as i32);
                                                ir_mutated = true;
                                            }
                                            IntBinOp::Add
                                            | IntBinOp::Sub
                                            | IntBinOp::Mul
                                            | IntBinOp::And
                                            | IntBinOp::Or
                                            | IntBinOp::Xor => {
                                                inst.op = Op::I32BinImm(bop, a, cb);
                                                ir_mutated = true;
                                            }
                                            _ => {}
                                        }
                                    } else if matches!(
                                        bop,
                                        IntBinOp::Shl
                                            | IntBinOp::ShrS
                                            | IntBinOp::ShrU
                                            | IntBinOp::Rotl
                                            | IntBinOp::Rotr
                                    ) && let Some(Op::I32BinImm(IntBinOp::And, c, m)) =
                                        st.def_op[b.0 as usize]
                                        && (m & 31) == 31
                                    {
                                        inst.op = Op::I32Bin(bop, a, c);
                                        ir_mutated = true;
                                    } else if matches!(bop, IntBinOp::DivU | IntBinOp::RemU)
                                        && st.non_zero[b.0 as usize]
                                    {
                                        let nz_op = if bop == IntBinOp::DivU {
                                            IntBinOp::DivUNz
                                        } else {
                                            IntBinOp::RemUNz
                                        };
                                        inst.op = Op::I32Bin(nz_op, a, b);
                                        ir_mutated = true;
                                    }
                                }
                            }
                            Op::I64Bin(bop, mut a, mut b) => {
                                let ca_opt = st.get_const64(a);
                                let cb_opt = st.get_const64(b);
                                if let (Some(ca), Some(cb)) = (ca_opt, cb_opt)
                                    && let Some(v) = fold_i64_bin_const(bop, ca, cb)
                                {
                                    inst.op = Op::ConstI64(v);
                                    ir_mutated = true;
                                } else {
                                    let eff_cb = if matches!(
                                        bop,
                                        IntBinOp::Add
                                            | IntBinOp::Mul
                                            | IntBinOp::And
                                            | IntBinOp::Or
                                            | IntBinOp::Xor
                                    ) && ca_opt.is_some()
                                        && cb_opt.is_none()
                                    {
                                        std::mem::swap(&mut a, &mut b);
                                        ca_opt
                                    } else {
                                        cb_opt
                                    };
                                    if let Some(cb) = eff_cb {
                                        match bop {
                                            IntBinOp::Add
                                            | IntBinOp::Sub
                                            | IntBinOp::Or
                                            | IntBinOp::Xor
                                                if cb == 0 =>
                                            {
                                                st.set_subst(res, a);
                                                ir_mutated = true;
                                                continue;
                                            }
                                            IntBinOp::And if cb == -1 => {
                                                st.set_subst(res, a);
                                                ir_mutated = true;
                                                continue;
                                            }
                                            IntBinOp::And | IntBinOp::Mul if cb == 0 => {
                                                inst.op = Op::ConstI64(0);
                                                ir_mutated = true;
                                            }
                                            IntBinOp::Mul
                                            | IntBinOp::DivS
                                            | IntBinOp::DivU
                                            | IntBinOp::DivUNz
                                                if cb == 1 =>
                                            {
                                                if matches!(
                                                    bop,
                                                    IntBinOp::DivS
                                                        | IntBinOp::DivU
                                                        | IntBinOp::DivUNz
                                                ) {
                                                    scratch.reduced_div_rem = true;
                                                }
                                                st.set_subst(res, a);
                                                ir_mutated = true;
                                                continue;
                                            }
                                            IntBinOp::RemS if cb == 1 || cb == -1 => {
                                                inst.op = Op::ConstI64(0);
                                                ir_mutated = true;
                                                scratch.reduced_div_rem = true;
                                            }
                                            IntBinOp::RemU | IntBinOp::RemUNz if cb == 1 => {
                                                inst.op = Op::ConstI64(0);
                                                ir_mutated = true;
                                                scratch.reduced_div_rem = true;
                                            }
                                            IntBinOp::Mul if (cb as u64).is_power_of_two() => {
                                                inst.op = Op::I64BinImm(
                                                    IntBinOp::Shl,
                                                    a,
                                                    (cb as u64).trailing_zeros() as i32,
                                                );
                                                ir_mutated = true;
                                            }
                                            IntBinOp::DivU | IntBinOp::DivUNz
                                                if (cb as u64).is_power_of_two() =>
                                            {
                                                inst.op = Op::I64BinImm(
                                                    IntBinOp::ShrU,
                                                    a,
                                                    (cb as u64).trailing_zeros() as i32,
                                                );
                                                ir_mutated = true;
                                                scratch.reduced_div_rem = true;
                                            }
                                            IntBinOp::RemU | IntBinOp::RemUNz
                                                if (cb as u64).is_power_of_two()
                                                    && ((cb as u64) - 1) <= i32::MAX as u64 =>
                                            {
                                                inst.op = Op::I64BinImm(
                                                    IntBinOp::And,
                                                    a,
                                                    ((cb as u64) - 1) as i32,
                                                );
                                                ir_mutated = true;
                                                scratch.reduced_div_rem = true;
                                            }
                                            IntBinOp::DivU | IntBinOp::DivUNz
                                                if cb >= 2 && cb <= i32::MAX as i64 =>
                                            {
                                                inst.op =
                                                    Op::I64BinImm(IntBinOp::DivU, a, cb as i32);
                                                ir_mutated = true;
                                                scratch.reduced_div_rem = true;
                                            }
                                            IntBinOp::RemU | IntBinOp::RemUNz
                                                if cb >= 2 && cb <= i32::MAX as i64 =>
                                            {
                                                inst.op =
                                                    Op::I64BinImm(IntBinOp::RemU, a, cb as i32);
                                                ir_mutated = true;
                                                scratch.reduced_div_rem = true;
                                            }
                                            IntBinOp::DivS | IntBinOp::RemS
                                                if cb != 0
                                                    && cb != -1
                                                    && i32::try_from(cb).is_ok() =>
                                            {
                                                inst.op = Op::I64BinImm(bop, a, cb as i32);
                                                ir_mutated = true;
                                                scratch.reduced_div_rem = true;
                                            }
                                            IntBinOp::Shl
                                            | IntBinOp::ShrS
                                            | IntBinOp::ShrU
                                            | IntBinOp::Rotl
                                            | IntBinOp::Rotr => {
                                                let sh = (cb as u32) & 63;
                                                if sh == 0 {
                                                    st.set_subst(res, a);
                                                    ir_mutated = true;
                                                    continue;
                                                }
                                                inst.op = Op::I64BinImm(bop, a, sh as i32);
                                                ir_mutated = true;
                                            }
                                            IntBinOp::Add
                                            | IntBinOp::Sub
                                            | IntBinOp::Mul
                                            | IntBinOp::And
                                            | IntBinOp::Or
                                            | IntBinOp::Xor
                                                if i32::try_from(cb).is_ok() =>
                                            {
                                                inst.op = Op::I64BinImm(bop, a, cb as i32);
                                                ir_mutated = true;
                                            }
                                            _ => {}
                                        }
                                    } else if matches!(
                                        bop,
                                        IntBinOp::Shl
                                            | IntBinOp::ShrS
                                            | IntBinOp::ShrU
                                            | IntBinOp::Rotl
                                            | IntBinOp::Rotr
                                    ) && let Some(Op::I64BinImm(IntBinOp::And, c, m)) =
                                        st.def_op[b.0 as usize]
                                        && (m & 63) == 63
                                    {
                                        inst.op = Op::I64Bin(bop, a, c);
                                        ir_mutated = true;
                                    } else if matches!(bop, IntBinOp::DivU | IntBinOp::RemU)
                                        && st.non_zero[b.0 as usize]
                                    {
                                        let nz_op = if bop == IntBinOp::DivU {
                                            IntBinOp::DivUNz
                                        } else {
                                            IntBinOp::RemUNz
                                        };
                                        inst.op = Op::I64Bin(nz_op, a, b);
                                        ir_mutated = true;
                                    } else if bop == IntBinOp::Add
                                        && let Some(mh) = try_fold_schoolbook_mul_hi_u(&st, a, b)
                                    {
                                        match mh {
                                            SchoolbookMulHi::Vals(ma, mb) => {
                                                inst.op = Op::I64Bin(IntBinOp::MulHiU, ma, mb);
                                                ir_mutated = true;
                                            }
                                            SchoolbookMulHi::ValConst(ma, bc) => {
                                                deferred_const_mul_hi
                                                    .push((bid, res, ma, bc as i64));
                                            }
                                        }
                                    }
                                }
                            }
                            Op::I32CmpImm(cop, a, imm) => {
                                if let Some(ca) = st.const32[a.0 as usize] {
                                    inst.op =
                                        Op::ConstI32(i32::from(fold_i32_cmp_const(cop, ca, imm)));
                                    ir_mutated = true;
                                } else if let Some(bval) = fold_taut_i32_cmp_imm(cop, imm)
                                    .or_else(|| st.eval_bound_i32(cop, a, imm))
                                {
                                    inst.op = Op::ConstI32(i32::from(bval));
                                    ir_mutated = true;
                                }
                            }
                            Op::I32Cmp(mut cop, mut a, mut b) => {
                                if let (Some(ca), Some(cb)) =
                                    (st.const32[a.0 as usize], st.const32[b.0 as usize])
                                {
                                    inst.op =
                                        Op::ConstI32(i32::from(fold_i32_cmp_const(cop, ca, cb)));
                                    ir_mutated = true;
                                } else if a == b {
                                    inst.op = Op::ConstI32(i32::from(fold_taut_cmp_same(cop)));
                                    ir_mutated = true;
                                } else if let Some(bval) = st.eval_rel_u(cop, a, b) {
                                    inst.op = Op::ConstI32(i32::from(bval));
                                    ir_mutated = true;
                                } else {
                                    if st.const32[a.0 as usize].is_some()
                                        && st.const32[b.0 as usize].is_none()
                                    {
                                        std::mem::swap(&mut a, &mut b);
                                        cop = cop.swap();
                                    }
                                    if let Some(cb) = st.const32[b.0 as usize] {
                                        if let Some(bval) = fold_taut_i32_cmp_imm(cop, cb)
                                            .or_else(|| st.eval_bound_i32(cop, a, cb))
                                        {
                                            inst.op = Op::ConstI32(i32::from(bval));
                                        } else {
                                            inst.op = Op::I32CmpImm(cop, a, cb);
                                        }
                                        ir_mutated = true;
                                    }
                                }
                            }
                            Op::I64CmpImm(cop, a, imm) => {
                                if let Some(ca) = st.get_const64(a) {
                                    inst.op = Op::ConstI32(i32::from(fold_i64_cmp_const(
                                        cop,
                                        ca,
                                        i64::from(imm),
                                    )));
                                    ir_mutated = true;
                                } else if let Some(bval) =
                                    fold_taut_i64_cmp_imm(cop, i64::from(imm))
                                {
                                    inst.op = Op::ConstI32(i32::from(bval));
                                    ir_mutated = true;
                                }
                            }
                            Op::I64Cmp(mut cop, mut a, mut b) => {
                                let ca_opt = st.get_const64(a);
                                let cb_opt = st.get_const64(b);
                                if let (Some(ca), Some(cb)) = (ca_opt, cb_opt) {
                                    inst.op =
                                        Op::ConstI32(i32::from(fold_i64_cmp_const(cop, ca, cb)));
                                    ir_mutated = true;
                                } else if a == b {
                                    inst.op = Op::ConstI32(i32::from(fold_taut_cmp_same(cop)));
                                    ir_mutated = true;
                                } else if let Some(bval) = st.eval_rel_u(cop, a, b) {
                                    inst.op = Op::ConstI32(i32::from(bval));
                                    ir_mutated = true;
                                } else {
                                    let eff_cb = if ca_opt.is_some() && cb_opt.is_none() {
                                        std::mem::swap(&mut a, &mut b);
                                        cop = cop.swap();
                                        ca_opt
                                    } else {
                                        cb_opt
                                    };
                                    if let Some(cb) = eff_cb {
                                        if let Some(bval) = fold_taut_i64_cmp_imm(cop, cb) {
                                            inst.op = Op::ConstI32(i32::from(bval));
                                            ir_mutated = true;
                                        } else if let Ok(imm32) = i32::try_from(cb) {
                                            inst.op = Op::I64CmpImm(cop, a, imm32);
                                            ir_mutated = true;
                                        }
                                    }
                                }
                            }
                            Op::Select { cond, a, b } => {
                                if let Some(c) = st.const32[cond.0 as usize] {
                                    st.set_subst(res, if c != 0 { a } else { b });
                                    continue;
                                } else if a == b {
                                    st.set_subst(res, a);
                                    continue;
                                } else if st.non_wrap_bound[cond.0 as usize]
                                    .is_some_and(|hi| hi <= 1)
                                {
                                    if st.const32[a.0 as usize] == Some(1)
                                        && st.const32[b.0 as usize] == Some(0)
                                    {
                                        st.set_subst(res, cond);
                                        ir_mutated = true;
                                        continue;
                                    } else if st.get_const64(a) == Some(1)
                                        && st.get_const64(b) == Some(0)
                                    {
                                        inst.op = Op::I64ExtendI32U(cond);
                                        ir_mutated = true;
                                    }
                                }
                            }
                            Op::CmpSelect { kind, a, b, tv, fv } => {
                                let known = match kind {
                                    CmpBranchKind::I32(cop) => st.const32[a.0 as usize]
                                        .zip(st.const32[b.0 as usize])
                                        .map(|(ca, cb)| fold_i32_cmp_const(cop, ca, cb)),
                                    CmpBranchKind::I32Imm(cop, imm) => st.const32[a.0 as usize]
                                        .map(|ca| fold_i32_cmp_const(cop, ca, imm)),
                                    CmpBranchKind::I64(cop) => st
                                        .get_const64(a)
                                        .zip(st.get_const64(b))
                                        .map(|(ca, cb)| fold_i64_cmp_const(cop, ca, cb)),
                                    CmpBranchKind::I64Imm(cop, imm) => st
                                        .get_const64(a)
                                        .map(|ca| fold_i64_cmp_const(cop, ca, i64::from(imm))),
                                    _ => None,
                                };
                                if let Some(take_tv) = known {
                                    st.set_subst(res, if take_tv { tv } else { fv });
                                    continue;
                                } else if tv == fv {
                                    st.set_subst(res, tv);
                                    continue;
                                } else if st.const32[tv.0 as usize] == Some(1)
                                    && st.const32[fv.0 as usize] == Some(0)
                                {
                                    inst.op = match kind {
                                        CmpBranchKind::I32(cop) => Op::I32Cmp(cop, a, b),
                                        CmpBranchKind::I32Imm(cop, imm) => {
                                            Op::I32CmpImm(cop, a, imm)
                                        }
                                        CmpBranchKind::I64(cop) => Op::I64Cmp(cop, a, b),
                                        CmpBranchKind::I64Imm(cop, imm) => {
                                            Op::I64CmpImm(cop, a, imm)
                                        }
                                        CmpBranchKind::F32(cop) => Op::F32Cmp(cop, a, b),
                                        CmpBranchKind::F64(cop) => Op::F64Cmp(cop, a, b),
                                    };
                                    ir_mutated = true;
                                } else if st.const32[tv.0 as usize] == Some(0)
                                    && st.const32[fv.0 as usize] == Some(1)
                                {
                                    match kind {
                                        CmpBranchKind::I32(cop) => {
                                            inst.op = Op::I32Cmp(cop.invert_int(), a, b);
                                            ir_mutated = true;
                                        }
                                        CmpBranchKind::I32Imm(cop, imm) => {
                                            inst.op = Op::I32CmpImm(cop.invert_int(), a, imm);
                                            ir_mutated = true;
                                        }
                                        CmpBranchKind::I64(cop) => {
                                            inst.op = Op::I64Cmp(cop.invert_int(), a, b);
                                            ir_mutated = true;
                                        }
                                        CmpBranchKind::I64Imm(cop, imm) => {
                                            inst.op = Op::I64CmpImm(cop.invert_int(), a, imm);
                                            ir_mutated = true;
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            Op::V128Un { op: 0xfda9, a } => {
                                // `i32x4.extend_low_i16x8_u(i16x8.extend_low_i8x16_u(x))` ->
                                // single `pmovzxbd` / `vpmovzxbd` (`V128_UN_I32X4_EXTEND_LOW_I8X16_U`).
                                if let Some(Op::V128Un { op: 0xfd89, a: src }) =
                                    st.def_op[a.0 as usize]
                                {
                                    inst.op = Op::V128Un {
                                        op: crate::x64::ir::V128_UN_I32X4_EXTEND_LOW_I8X16_U,
                                        a: src,
                                    };
                                    ir_mutated = true;
                                }
                            }
                            Op::V128ReplaceLane {
                                kind: SimdLaneKind::I32x4,
                                v: v2,
                                x: x3,
                                lane: 3,
                            } => {
                                // Fuse 4-lane byte-extract + i32x4 rebuild
                                // (`splat/replace0` + `replace 1,2,3` of `extract_lane_u(src, 0..3)`)
                                // into single `V128_UN_I32X4_EXTEND_LOW_I8X16_U` (`vpmovzxbd`).
                                if let Some(Op::V128ReplaceLane {
                                    kind: SimdLaneKind::I32x4,
                                    v: v1,
                                    x: x2,
                                    lane: 2,
                                }) = st.def_op[v2.0 as usize]
                                    && let Some(Op::V128ReplaceLane {
                                        kind: SimdLaneKind::I32x4,
                                        v: v0,
                                        x: x1,
                                        lane: 1,
                                    }) = st.def_op[v1.0 as usize]
                                {
                                    let x0_opt = match st.def_op[v0.0 as usize] {
                                        Some(Op::V128Splat {
                                            kind: SimdSplatKind::I32x4,
                                            val,
                                        }) => Some(val),
                                        Some(Op::V128ReplaceLane {
                                            kind: SimdLaneKind::I32x4,
                                            x,
                                            lane: 0,
                                            ..
                                        }) => Some(x),
                                        _ => None,
                                    };
                                    if let Some(x0) = x0_opt
                                        && let (
                                            Some(Op::V128ExtractLane {
                                                kind: SimdLaneKind::I8x16U,
                                                v: s0,
                                                lane: 0,
                                            }),
                                            Some(Op::V128ExtractLane {
                                                kind: SimdLaneKind::I8x16U,
                                                v: s1,
                                                lane: 1,
                                            }),
                                            Some(Op::V128ExtractLane {
                                                kind: SimdLaneKind::I8x16U,
                                                v: s2,
                                                lane: 2,
                                            }),
                                            Some(Op::V128ExtractLane {
                                                kind: SimdLaneKind::I8x16U,
                                                v: s3,
                                                lane: 3,
                                            }),
                                        ) = (
                                            st.def_op[x0.0 as usize],
                                            st.def_op[x1.0 as usize],
                                            st.def_op[x2.0 as usize],
                                            st.def_op[x3.0 as usize],
                                        )
                                        && s0 == s1
                                        && s0 == s2
                                        && s0 == s3
                                    {
                                        inst.op = Op::V128Un {
                                            op: crate::x64::ir::V128_UN_I32X4_EXTEND_LOW_I8X16_U,
                                            a: s0,
                                        };
                                        ir_mutated = true;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }

                    // Pure expression GVN + constant / non-wrap-bound tracking.
                    if let Some(res) = inst.res {
                        if let Some(key) = canonical_gvn_key(inst.op) {
                            if let Some(&prev_v) = st.exprs.get(&key) {
                                st.set_subst(res, prev_v);
                                continue;
                            }
                            st.insert_expr(key, res);
                        }
                        let bit_mask_u64 = |v: u64| -> u64 {
                            if v == 0 {
                                0
                            } else {
                                u64::MAX >> v.leading_zeros()
                            }
                        };
                        match inst.op {
                            Op::ConstI32(c) => {
                                st.insert_const32(res, c);
                                st.tighten_bound(res, u64::from(c as u32));
                                if c != 0 {
                                    st.mark_non_zero(res);
                                }
                            }
                            Op::ConstI64(c) => {
                                st.insert_const64(res, c);
                                st.tighten_bound(res, c as u64);
                                if c != 0 {
                                    st.mark_non_zero(res);
                                }
                            }
                            Op::I32BinImm(IntBinOp::Or, base, m) => {
                                if m != 0 {
                                    st.mark_non_zero(res);
                                }
                                if let Some(b) = st.non_wrap_bound[base.0 as usize] {
                                    let mu = u64::from(m as u32);
                                    let hi = b.saturating_add(mu).min(bit_mask_u64(b | mu));
                                    if hi <= u64::from(u32::MAX) {
                                        st.tighten_bound(res, hi);
                                    }
                                }
                            }
                            Op::I64BinImm(IntBinOp::Or, base, m) => {
                                if m != 0 {
                                    st.mark_non_zero(res);
                                }
                                if let Some(b) = st.non_wrap_bound[base.0 as usize] {
                                    let mu = m as i64 as u64;
                                    let hi = b.saturating_add(mu).min(bit_mask_u64(b | mu));
                                    st.tighten_bound(res, hi);
                                }
                            }
                            Op::I32BinImm(IntBinOp::Xor, base, m) => {
                                if let Some(b) = st.non_wrap_bound[base.0 as usize] {
                                    let mu = u64::from(m as u32);
                                    let hi = b.saturating_add(mu).min(bit_mask_u64(b | mu));
                                    if hi <= u64::from(u32::MAX) {
                                        st.tighten_bound(res, hi);
                                    }
                                }
                            }
                            Op::I32BinImm(IntBinOp::Add, base, k) if k > 0 => {
                                st.insert_add_const(res, base, k as u32);
                                if let Some(b) = st.non_wrap_bound[base.0 as usize]
                                    && b.saturating_add(u64::from(k as u32)) <= u32::MAX as u64
                                {
                                    st.tighten_bound(res, b + u64::from(k as u32));
                                    st.mark_non_zero(res);
                                }
                            }
                            Op::I64BinImm(IntBinOp::Add, base, k) if k > 0 => {
                                if let Some(b) = st.non_wrap_bound[base.0 as usize]
                                    && let Some(hi) = b.checked_add(k as u64)
                                {
                                    st.tighten_bound(res, hi);
                                    st.mark_non_zero(res);
                                }
                            }
                            Op::I32BinImm(IntBinOp::Mul, base, k) => {
                                let ku = u64::from(k as u32);
                                if ku == 0 {
                                    st.tighten_bound(res, 0);
                                } else if let Some(b) = st.non_wrap_bound[base.0 as usize]
                                    && let Some(hi) = b.checked_mul(ku)
                                    && hi <= u64::from(u32::MAX)
                                {
                                    st.tighten_bound(res, hi);
                                }
                            }
                            Op::I64BinImm(IntBinOp::Mul, base, k) if k >= 0 => {
                                let ku = k as u64;
                                if ku == 0 {
                                    st.tighten_bound(res, 0);
                                } else if let Some(b) = st.non_wrap_bound[base.0 as usize]
                                    && let Some(hi) = b.checked_mul(ku)
                                {
                                    st.tighten_bound(res, hi);
                                }
                            }
                            Op::I32BinImm(IntBinOp::And, base, m) => {
                                let mu = u64::from(m as u32);
                                let b =
                                    st.non_wrap_bound[base.0 as usize].map_or(mu, |x| x.min(mu));
                                st.tighten_bound(res, b);
                            }
                            Op::I64BinImm(IntBinOp::And, base, m) => {
                                let mu = m as i64 as u64;
                                let b =
                                    st.non_wrap_bound[base.0 as usize].map_or(mu, |x| x.min(mu));
                                st.tighten_bound(res, b);
                            }
                            Op::I32BinImm(IntBinOp::ShrU, base, sh) if (1..32).contains(&sh) => {
                                let sh_u = sh as u32;
                                let hi = st.non_wrap_bound[base.0 as usize]
                                    .map_or(u64::from(u32::MAX >> sh_u), |b| b >> sh_u);
                                st.tighten_bound(res, hi);
                            }
                            Op::I64BinImm(IntBinOp::ShrU, base, sh) if (1..64).contains(&sh) => {
                                let sh_u = sh as u32;
                                let hi = st.non_wrap_bound[base.0 as usize]
                                    .map_or(u64::MAX >> sh_u, |b| b >> sh_u);
                                st.tighten_bound(res, hi);
                            }
                            Op::I32BinImm(IntBinOp::Shl, base, sh) if (1..32).contains(&sh) => {
                                if let Some(b) = st.non_wrap_bound[base.0 as usize]
                                    && b <= u64::from(u32::MAX >> (sh as u32))
                                {
                                    st.tighten_bound(res, b << (sh as u32));
                                }
                            }
                            Op::I64BinImm(IntBinOp::Shl, base, sh) if (1..64).contains(&sh) => {
                                if let Some(b) = st.non_wrap_bound[base.0 as usize]
                                    && b <= (u64::MAX >> (sh as u32))
                                {
                                    st.tighten_bound(res, b << (sh as u32));
                                }
                            }
                            Op::I32BinImm(IntBinOp::RemU, _, d) if d != 0 => {
                                st.tighten_bound(res, u64::from((d as u32) - 1));
                            }
                            Op::I64BinImm(IntBinOp::RemU, _, d) if d != 0 => {
                                st.tighten_bound(res, (d as i64 as u64) - 1);
                            }
                            Op::I32Bin(IntBinOp::And, a, b) => {
                                let hi = match (
                                    st.non_wrap_bound[a.0 as usize],
                                    st.non_wrap_bound[b.0 as usize],
                                ) {
                                    (Some(ba), Some(bb)) => Some(ba.min(bb)),
                                    (Some(ba), None) => Some(ba),
                                    (None, Some(bb)) => Some(bb),
                                    (None, None) => None,
                                };
                                if let Some(h) = hi {
                                    st.tighten_bound(res, h);
                                }
                            }
                            Op::I64Bin(IntBinOp::And, a, b) => {
                                let hi = match (
                                    st.non_wrap_bound[a.0 as usize],
                                    st.non_wrap_bound[b.0 as usize],
                                ) {
                                    (Some(ba), Some(bb)) => Some(ba.min(bb)),
                                    (Some(ba), None) => Some(ba),
                                    (None, Some(bb)) => Some(bb),
                                    (None, None) => None,
                                };
                                if let Some(h) = hi {
                                    st.tighten_bound(res, h);
                                }
                            }
                            Op::I32Bin(IntBinOp::Add, a, b) => {
                                if let (Some(ba), Some(bb)) = (
                                    st.non_wrap_bound[a.0 as usize],
                                    st.non_wrap_bound[b.0 as usize],
                                ) && let Some(hi) = ba.checked_add(bb)
                                    && hi <= u64::from(u32::MAX)
                                {
                                    st.tighten_bound(res, hi);
                                }
                            }
                            Op::I64Bin(IntBinOp::Add, a, b) => {
                                if let (Some(ba), Some(bb)) = (
                                    st.non_wrap_bound[a.0 as usize],
                                    st.non_wrap_bound[b.0 as usize],
                                ) && let Some(hi) = ba.checked_add(bb)
                                {
                                    st.tighten_bound(res, hi);
                                }
                            }
                            Op::I32Bin(IntBinOp::Mul, a, b) => {
                                if let (Some(ba), Some(bb)) = (
                                    st.non_wrap_bound[a.0 as usize],
                                    st.non_wrap_bound[b.0 as usize],
                                ) && let Some(hi) = ba.checked_mul(bb)
                                    && hi <= u64::from(u32::MAX)
                                {
                                    st.tighten_bound(res, hi);
                                }
                            }
                            Op::I64Bin(IntBinOp::Mul, a, b) => {
                                if let (Some(ba), Some(bb)) = (
                                    st.non_wrap_bound[a.0 as usize],
                                    st.non_wrap_bound[b.0 as usize],
                                ) && let Some(hi) = ba.checked_mul(bb)
                                {
                                    st.tighten_bound(res, hi);
                                }
                            }
                            Op::I32Bin(IntBinOp::Or | IntBinOp::Xor, a, b) => {
                                if let (Some(ba), Some(bb)) = (
                                    st.non_wrap_bound[a.0 as usize],
                                    st.non_wrap_bound[b.0 as usize],
                                ) {
                                    let hi = ba.saturating_add(bb).min(bit_mask_u64(ba | bb));
                                    if hi <= u64::from(u32::MAX) {
                                        st.tighten_bound(res, hi);
                                    }
                                }
                            }
                            Op::I32Bin(IntBinOp::ShrU, a, _) | Op::I64Bin(IntBinOp::ShrU, a, _) => {
                                if let Some(ba) = st.non_wrap_bound[a.0 as usize] {
                                    st.tighten_bound(res, ba);
                                }
                            }
                            Op::I32Bin(IntBinOp::RemU | IntBinOp::RemUNz, _, d)
                            | Op::I64Bin(IntBinOp::RemU | IntBinOp::RemUNz, _, d) => {
                                if let Some(bd) = st.non_wrap_bound[d.0 as usize]
                                    && bd > 0
                                {
                                    st.tighten_bound(res, bd - 1);
                                }
                            }
                            Op::I32Bin(IntBinOp::DivU | IntBinOp::DivUNz, a, _)
                            | Op::I64Bin(IntBinOp::DivU | IntBinOp::DivUNz, a, _) => {
                                if let Some(ba) = st.non_wrap_bound[a.0 as usize] {
                                    st.tighten_bound(res, ba);
                                }
                            }
                            Op::I32Cmp(..)
                            | Op::I64Cmp(..)
                            | Op::F32Cmp(..)
                            | Op::F64Cmp(..)
                            | Op::I32Eqz(_)
                            | Op::I64Eqz(_) => {
                                st.tighten_bound(res, 1);
                            }
                            Op::I32Clz(_) | Op::I32Ctz(_) | Op::I32Popcnt(_) => {
                                st.tighten_bound(res, 32);
                            }
                            Op::I64Clz(_) | Op::I64Ctz(_) | Op::I64Popcnt(_) => {
                                st.tighten_bound(res, 64);
                            }
                            Op::I64ExtendI32U(a) => {
                                st.tighten_bound(
                                    res,
                                    st.non_wrap_bound[a.0 as usize].unwrap_or(u64::from(u32::MAX)),
                                );
                            }
                            Op::AddScaled {
                                base,
                                idx,
                                shift,
                                disp,
                                is64,
                            } if disp >= 0 && shift < 64 => {
                                if let (Some(bb), Some(bi)) = (
                                    st.non_wrap_bound[base.0 as usize],
                                    st.non_wrap_bound[idx.0 as usize],
                                ) && let Some(scaled) = bi.checked_mul(1u64 << shift)
                                    && let Some(s1) = bb.checked_add(scaled)
                                    && let Some(hi) = s1.checked_add(disp as u64)
                                    && (is64 || hi <= u64::from(u32::MAX))
                                {
                                    st.tighten_bound(res, hi);
                                }
                            }
                            Op::Select { a, b, .. } => {
                                if let (Some(ba), Some(bb)) = (
                                    st.non_wrap_bound[a.0 as usize],
                                    st.non_wrap_bound[b.0 as usize],
                                ) {
                                    st.tighten_bound(res, ba.max(bb));
                                }
                            }
                            Op::CmpSelect { kind, a, b, tv, fv } => {
                                // Detect unsigned upper-bounded clamps on BOTH register-register
                                // (`I32`/`I64`) and register-immediate (`I32Imm`/`I64Imm`) selects:
                                // e.g. `x <u k ? x : k`, `x <u k ? x : 0`, `x >=u k ? (k-1) : x`.
                                let tv_b = st.non_wrap_bound[tv.0 as usize];
                                let fv_b = st.non_wrap_bound[fv.0 as usize];
                                let refined_tv = match kind {
                                    CmpBranchKind::I32Imm(CmpOp::LtU, imm) if tv == a => {
                                        let lim = u64::from(imm as u32).saturating_sub(1);
                                        Some(tv_b.map_or(lim, |x| x.min(lim)))
                                    }
                                    CmpBranchKind::I32Imm(CmpOp::LeU, imm) if tv == a => {
                                        let lim = u64::from(imm as u32);
                                        Some(tv_b.map_or(lim, |x| x.min(lim)))
                                    }
                                    CmpBranchKind::I64Imm(CmpOp::LtU, imm) if tv == a => {
                                        let lim = (imm as i64 as u64).saturating_sub(1);
                                        Some(tv_b.map_or(lim, |x| x.min(lim)))
                                    }
                                    CmpBranchKind::I64Imm(CmpOp::LeU, imm) if tv == a => {
                                        let lim = imm as i64 as u64;
                                        Some(tv_b.map_or(lim, |x| x.min(lim)))
                                    }
                                    CmpBranchKind::I32(CmpOp::LtU)
                                    | CmpBranchKind::I64(CmpOp::LtU)
                                        if tv == a =>
                                    {
                                        match (tv_b, st.non_wrap_bound[b.0 as usize]) {
                                            (Some(x), Some(y)) => Some(x.min(y.saturating_sub(1))),
                                            (None, Some(y)) => Some(y.saturating_sub(1)),
                                            (Some(x), None) => Some(x),
                                            (None, None) => None,
                                        }
                                    }
                                    CmpBranchKind::I32(CmpOp::LeU)
                                    | CmpBranchKind::I64(CmpOp::LeU)
                                        if tv == a =>
                                    {
                                        match (tv_b, st.non_wrap_bound[b.0 as usize]) {
                                            (Some(x), Some(y)) => Some(x.min(y)),
                                            (None, Some(y)) => Some(y),
                                            (Some(x), None) => Some(x),
                                            (None, None) => None,
                                        }
                                    }
                                    CmpBranchKind::I32(CmpOp::GtU)
                                    | CmpBranchKind::I64(CmpOp::GtU)
                                        if tv == b =>
                                    {
                                        match (tv_b, st.non_wrap_bound[a.0 as usize]) {
                                            (Some(x), Some(y)) => Some(x.min(y.saturating_sub(1))),
                                            (None, Some(y)) => Some(y.saturating_sub(1)),
                                            (Some(x), None) => Some(x),
                                            (None, None) => None,
                                        }
                                    }
                                    CmpBranchKind::I32(CmpOp::GeU)
                                    | CmpBranchKind::I64(CmpOp::GeU)
                                        if tv == b =>
                                    {
                                        match (tv_b, st.non_wrap_bound[a.0 as usize]) {
                                            (Some(x), Some(y)) => Some(x.min(y)),
                                            (None, Some(y)) => Some(y),
                                            (Some(x), None) => Some(x),
                                            (None, None) => None,
                                        }
                                    }
                                    _ => tv_b,
                                };
                                let refined_fv = match kind {
                                    CmpBranchKind::I32Imm(CmpOp::GeU, imm) if fv == a => {
                                        let lim = u64::from(imm as u32).saturating_sub(1);
                                        Some(fv_b.map_or(lim, |x| x.min(lim)))
                                    }
                                    CmpBranchKind::I32Imm(CmpOp::GtU, imm) if fv == a => {
                                        let lim = u64::from(imm as u32);
                                        Some(fv_b.map_or(lim, |x| x.min(lim)))
                                    }
                                    CmpBranchKind::I64Imm(CmpOp::GeU, imm) if fv == a => {
                                        let lim = (imm as i64 as u64).saturating_sub(1);
                                        Some(fv_b.map_or(lim, |x| x.min(lim)))
                                    }
                                    CmpBranchKind::I64Imm(CmpOp::GtU, imm) if fv == a => {
                                        let lim = imm as i64 as u64;
                                        Some(fv_b.map_or(lim, |x| x.min(lim)))
                                    }
                                    CmpBranchKind::I32(CmpOp::GeU)
                                    | CmpBranchKind::I64(CmpOp::GeU)
                                        if fv == a =>
                                    {
                                        match (fv_b, st.non_wrap_bound[b.0 as usize]) {
                                            (Some(x), Some(y)) => Some(x.min(y.saturating_sub(1))),
                                            (None, Some(y)) => Some(y.saturating_sub(1)),
                                            (Some(x), None) => Some(x),
                                            (None, None) => None,
                                        }
                                    }
                                    CmpBranchKind::I32(CmpOp::GtU)
                                    | CmpBranchKind::I64(CmpOp::GtU)
                                        if fv == a =>
                                    {
                                        match (fv_b, st.non_wrap_bound[b.0 as usize]) {
                                            (Some(x), Some(y)) => Some(x.min(y)),
                                            (None, Some(y)) => Some(y),
                                            (Some(x), None) => Some(x),
                                            (None, None) => None,
                                        }
                                    }
                                    CmpBranchKind::I32(CmpOp::LeU)
                                    | CmpBranchKind::I64(CmpOp::LeU)
                                        if fv == b =>
                                    {
                                        match (fv_b, st.non_wrap_bound[a.0 as usize]) {
                                            (Some(x), Some(y)) => Some(x.min(y.saturating_sub(1))),
                                            (None, Some(y)) => Some(y.saturating_sub(1)),
                                            (Some(x), None) => Some(x),
                                            (None, None) => None,
                                        }
                                    }
                                    CmpBranchKind::I32(CmpOp::LtU)
                                    | CmpBranchKind::I64(CmpOp::LtU)
                                        if fv == b =>
                                    {
                                        match (fv_b, st.non_wrap_bound[a.0 as usize]) {
                                            (Some(x), Some(y)) => Some(x.min(y)),
                                            (None, Some(y)) => Some(y),
                                            (Some(x), None) => Some(x),
                                            (None, None) => None,
                                        }
                                    }
                                    _ => fv_b,
                                };
                                if let (Some(ba), Some(bb)) = (refined_tv, refined_fv) {
                                    st.tighten_bound(res, ba.max(bb));
                                }
                            }
                            _ => {}
                        }
                    }
                    if let Some(res) = inst.res {
                        st.def_op[res.0 as usize] = Some(inst.op);
                    }
                    out_insts.push(inst);
                }
                std::mem::swap(&mut bb.insts, &mut out_insts);
                out_insts.clear();
                if st.any_subst {
                    rewrite_term_uses(&mut bb.term, &mut pool, &ir.br_tables, &st.subst);
                }
                // Constant-fold newly known conditional branches after inlining/GVN.
                match bb.term {
                    Term::BranchIf {
                        cond,
                        then_bb,
                        then_args,
                        else_bb,
                        else_args,
                    } => {
                        if let Some(c) = st.const32[cond.0 as usize] {
                            bb.term = if c != 0 {
                                Term::Jump {
                                    target: then_bb,
                                    args: then_args,
                                }
                            } else {
                                Term::Jump {
                                    target: else_bb,
                                    args: else_args,
                                }
                            };
                            folded_any_branch = true;
                        }
                    }
                    Term::CmpBranch {
                        kind,
                        a,
                        b,
                        then_bb,
                        then_args,
                        else_bb,
                        else_args,
                    } => {
                        let known = match kind {
                            CmpBranchKind::I32(cop) => st.const32[a.0 as usize]
                                .zip(st.const32[b.0 as usize])
                                .map(|(ca, cb)| fold_i32_cmp_const(cop, ca, cb))
                                .or_else(|| (a == b).then(|| fold_taut_cmp_same(cop)))
                                .or_else(|| st.eval_rel_u(cop, a, b))
                                .or_else(|| {
                                    st.const32[b.0 as usize].and_then(|cb| {
                                        fold_taut_i32_cmp_imm(cop, cb)
                                            .or_else(|| st.eval_bound_i32(cop, a, cb))
                                    })
                                })
                                .or_else(|| {
                                    st.const32[a.0 as usize].and_then(|ca| {
                                        let sc = cop.swap();
                                        fold_taut_i32_cmp_imm(sc, ca)
                                            .or_else(|| st.eval_bound_i32(sc, b, ca))
                                    })
                                }),
                            CmpBranchKind::I32Imm(cop, imm) => st.const32[a.0 as usize]
                                .map(|ca| fold_i32_cmp_const(cop, ca, imm))
                                .or_else(|| fold_taut_i32_cmp_imm(cop, imm))
                                .or_else(|| st.eval_bound_i32(cop, a, imm)),
                            CmpBranchKind::I64(cop) => st
                                .get_const64(a)
                                .zip(st.get_const64(b))
                                .map(|(ca, cb)| fold_i64_cmp_const(cop, ca, cb))
                                .or_else(|| (a == b).then(|| fold_taut_cmp_same(cop)))
                                .or_else(|| st.eval_rel_u(cop, a, b))
                                .or_else(|| {
                                    st.get_const64(b)
                                        .and_then(|cb| fold_taut_i64_cmp_imm(cop, cb))
                                })
                                .or_else(|| {
                                    st.get_const64(a)
                                        .and_then(|ca| fold_taut_i64_cmp_imm(cop.swap(), ca))
                                }),
                            CmpBranchKind::I64Imm(cop, imm) => st
                                .get_const64(a)
                                .map(|ca| fold_i64_cmp_const(cop, ca, i64::from(imm)))
                                .or_else(|| fold_taut_i64_cmp_imm(cop, i64::from(imm))),
                            _ => None,
                        };
                        if let Some(take_then) = known {
                            bb.term = if take_then {
                                Term::Jump {
                                    target: then_bb,
                                    args: then_args,
                                }
                            } else {
                                Term::Jump {
                                    target: else_bb,
                                    args: else_args,
                                }
                            };
                            folded_any_branch = true;
                        }
                    }
                    _ => {}
                }

                // Compute optional branch-refined range facts for uniquely dominated children.
                let term_snap = bb.term;
                // Invalidate memory/global/table/grow GVN facts across catching call terminators
                // before descending into `ok_bb` / `catch_bb` dominated children (rolled back by `Exit`).
                match term_snap {
                    Term::CallCatch { func, .. } => {
                        let f = func as usize;
                        if st.effects.writes_mem[f] {
                            st.clear_mem_facts();
                        }
                        if st.effects.grows_mem[f] {
                            st.grow_epoch = st.grow_epoch.wrapping_add(1);
                        }
                        if st.effects.writes_all_globals[f]
                            || st.effects.written_globals_slice(f).iter().any(|&w| w != 0)
                        {
                            st.glob_epoch = st.glob_epoch.wrapping_add(1);
                        }
                        if st.effects.writes_all_tables[f] || st.effects.written_tables[f] != 0 {
                            st.tbl_epoch = st.tbl_epoch.wrapping_add(1);
                        }
                        if ir.uses_gc {
                            st.gc_write_epoch = st.gc_write_epoch.wrapping_add(1);
                            st.gc_alloc_epoch = st.gc_alloc_epoch.wrapping_add(1);
                        }
                    }
                    Term::CallIndirectCatch { .. } => {
                        st.clear_mem_facts();
                        if st.module.fixed32.is_none() || !st.module.extra_memories.is_empty() {
                            st.grow_epoch = st.grow_epoch.wrapping_add(1);
                        }
                        st.glob_epoch = st.glob_epoch.wrapping_add(1);
                        st.tbl_epoch = st.tbl_epoch.wrapping_add(1);
                        if ir.uses_gc {
                            st.gc_write_epoch = st.gc_write_epoch.wrapping_add(1);
                            st.gc_alloc_epoch = st.gc_alloc_epoch.wrapping_add(1);
                        }
                    }
                    _ => {}
                }
                // Push dom_children in reverse so they visit in forward order.
                for &child in dom.dom_children(bid).iter().rev() {
                    let mut ef = EdgeFact::None;
                    let cpreds = dom.preds(child);
                    if cpreds.len() == 1 && cpreds[0] == bid {
                        match term_snap {
                            Term::CmpBranch {
                                kind,
                                a,
                                b,
                                then_bb,
                                else_bb,
                                ..
                            } if then_bb != else_bb => {
                                let on_then = child == then_bb.0;
                                let on_else = child == else_bb.0;
                                if on_then || on_else {
                                    match kind {
                                        CmpBranchKind::I32Imm(cop, imm) => {
                                            let eff = if on_then { cop } else { cop.invert_int() };
                                            let ku = imm as u32;
                                            match eff {
                                                CmpOp::LtU if ku > 0 => {
                                                    ef = EdgeFact::Bound(a, u64::from(ku - 1));
                                                }
                                                CmpOp::LeU => {
                                                    ef = EdgeFact::Bound(a, u64::from(ku));
                                                }
                                                CmpOp::Ne if imm == 0 => {
                                                    ef = EdgeFact::NonZero(a);
                                                }
                                                CmpOp::GtU => {
                                                    ef = EdgeFact::NonZero(a);
                                                }
                                                CmpOp::GeU if ku >= 1 => {
                                                    ef = EdgeFact::NonZero(a);
                                                }
                                                CmpOp::GtS if imm >= 0 => {
                                                    ef = EdgeFact::NonZero(a);
                                                }
                                                CmpOp::LtS if imm <= 0 => {
                                                    ef = EdgeFact::NonZero(a);
                                                }
                                                _ => {}
                                            }
                                        }
                                        CmpBranchKind::I32(cop) => {
                                            let eff = if on_then { cop } else { cop.invert_int() };
                                            let non_neg = |v: Val| {
                                                st.non_wrap_bound[v.0 as usize]
                                                    .is_some_and(|ub| ub <= i32::MAX as u64)
                                            };
                                            match eff {
                                                CmpOp::LtU => ef = EdgeFact::LtU(a, b),
                                                CmpOp::GtU => ef = EdgeFact::LtU(b, a),
                                                CmpOp::LeU => ef = EdgeFact::LeU(a, b),
                                                CmpOp::GeU => ef = EdgeFact::LeU(b, a),
                                                CmpOp::LtS if non_neg(a) => {
                                                    ef = EdgeFact::LtU(a, b);
                                                }
                                                CmpOp::GtS if non_neg(b) => {
                                                    ef = EdgeFact::LtU(b, a);
                                                }
                                                CmpOp::LeS if non_neg(a) => {
                                                    ef = EdgeFact::LeU(a, b);
                                                }
                                                CmpOp::GeS if non_neg(b) => {
                                                    ef = EdgeFact::LeU(b, a);
                                                }
                                                _ => {}
                                            }
                                        }
                                        CmpBranchKind::I64Imm(cop, imm) => {
                                            let eff = if on_then { cop } else { cop.invert_int() };
                                            match eff {
                                                CmpOp::Ne if imm == 0 => ef = EdgeFact::NonZero(a),
                                                CmpOp::GtU => ef = EdgeFact::NonZero(a),
                                                CmpOp::GeU if imm != 0 => ef = EdgeFact::NonZero(a),
                                                CmpOp::GtS if imm >= 0 => ef = EdgeFact::NonZero(a),
                                                CmpOp::LtS if imm <= 0 => ef = EdgeFact::NonZero(a),
                                                _ => {}
                                            }
                                        }
                                        CmpBranchKind::I64(cop) => {
                                            let eff = if on_then { cop } else { cop.invert_int() };
                                            match eff {
                                                CmpOp::LtU => ef = EdgeFact::LtU(a, b),
                                                CmpOp::GtU => ef = EdgeFact::LtU(b, a),
                                                CmpOp::LeU => ef = EdgeFact::LeU(a, b),
                                                CmpOp::GeU => ef = EdgeFact::LeU(b, a),
                                                _ => {}
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            Term::BranchIf {
                                cond,
                                then_bb,
                                else_bb,
                                ..
                            } if ir.uses_gc && then_bb != else_bb => {
                                let on_then = child == then_bb.0;
                                let on_else = child == else_bb.0;
                                if on_then || on_else {
                                    let (eff_cond, inverted) = match st.def_op[cond.0 as usize] {
                                        Some(Op::I32Eqz(inner)) => (inner, true),
                                        _ => (cond, false),
                                    };
                                    let truth = on_then ^ inverted;
                                    match st.def_op[eff_cond.0 as usize] {
                                        Some(Op::RefTest {
                                            val,
                                            nullable,
                                            heap,
                                        }) => {
                                            ef = EdgeFact::RefTest(val, nullable, heap, truth);
                                        }
                                        Some(Op::I64Eqz(val)) if !truth => {
                                            ef = EdgeFact::NonZero(val);
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    stack.push(DfsAction::Enter(child, ef));
                    pending_enters += 1;
                }
            }
        }
    }
    ir.val_pool = pool;
    // Materialize constant multipliers for collapsed/constant schoolbook `mul_hi_u` matches.
    for (bid, res_v, ma, bc) in deferred_const_mul_hi {
        if ir.val_tys.len() >= MAX_IR_VALS_PER_FN {
            break;
        }
        let b_insts = &ir.blocks[bid as usize].insts;
        if let Some(pos) = b_insts.iter().position(|ins| ins.res == Some(res_v)) {
            let cv = ir.push_val(Ty::I64);
            ir.blocks[bid as usize].insts[pos].op = Op::I64Bin(IntBinOp::MulHiU, ma, cv);
            ir.blocks[bid as usize].insts.insert(
                pos,
                Inst {
                    res: Some(cv),
                    op: Op::ConstI64(bc),
                },
            );
            ir_mutated = true;
        }
    }
    // Return scratch buffers for reuse across functions on this worker thread.
    scratch.subst = st.subst;
    scratch.exprs = st.exprs;
    scratch.const32 = st.const32;
    scratch.const64 = st.const64;
    scratch.add_const = st.add_const;
    scratch.non_wrap_bound = st.non_wrap_bound;
    scratch.checked_max = st.checked_max;
    scratch.non_zero = st.non_zero;
    scratch.globals = st.globals;
    scratch.tables = st.tables;
    scratch.mem_facts = st.mem_facts;
    scratch.rel_facts = st.rel_facts;
    scratch.gc_exact_types = st.gc_exact_types;
    scratch.gc_type_facts = st.gc_type_facts;
    scratch.gc_field_epochs = st.gc_field_epochs;
    scratch.undo = st.undo;
    scratch.gvn_def_op = st.def_op;
    scratch.fn_written_globals = st.fn_written_globals;
    scratch.out_insts = out_insts;
    Ok((
        folded_any_branch,
        ir_mutated || st.any_subst || folded_any_branch,
    ))
}

/// Returns `x` if `v` is defined by an unsigned minimum `CmpSelect` clamping `x` (`min_u(x, _) <=u x`).
fn unwrap_min_u_src(v: Val, def_op: &[Option<Op>], const32: &[Option<i32>]) -> Option<Val> {
    let op = def_op.get(v.0 as usize).copied().flatten()?;
    let Op::CmpSelect { kind, a, b, tv, fv } = op else {
        return None;
    };
    let const_u32 = |val: Val| -> Option<u32> {
        const32
            .get(val.0 as usize)
            .copied()
            .flatten()
            .or_else(|| match def_op.get(val.0 as usize).copied().flatten() {
                Some(Op::ConstI32(c)) => Some(c),
                _ => None,
            })
            .map(|c| c as u32)
    };
    match kind {
        CmpBranchKind::I32Imm(CmpOp::LtU | CmpOp::LeU, imm)
            if tv == a && const_u32(fv).is_some_and(|c| c <= (imm as u32)) =>
        {
            Some(a)
        }
        CmpBranchKind::I32Imm(CmpOp::GtU | CmpOp::GeU, imm)
            if fv == a && const_u32(tv).is_some_and(|c| c <= (imm as u32)) =>
        {
            Some(a)
        }
        CmpBranchKind::I32(CmpOp::LtU | CmpOp::LeU) if tv == a && fv == b => Some(a),
        CmpBranchKind::I32(CmpOp::GtU | CmpOp::GeU) if tv == b && fv == a => Some(a),
        _ => None,
    }
}

/// Extracts `(CmpBranchKind, a, b)` from a `Term::CmpBranch` or a `Term::BranchIf` fed by an
/// `I32Cmp`/`I32CmpImm` instruction (looking up `def_op` or walking `cur_bb`'s dominator chain).
fn extract_term_i32_cmp(
    cur_bb: u32,
    ir: &IrFunc,
    dom: &CfgDom,
    def_op: &[Option<Op>],
) -> Option<(CmpBranchKind, Val, Val, BlockId, BlockId)> {
    let pred_bb = &ir.blocks[cur_bb as usize];
    match pred_bb.term {
        Term::CmpBranch {
            kind: kind @ (CmpBranchKind::I32(_) | CmpBranchKind::I32Imm(..)),
            a,
            b,
            then_bb,
            else_bb,
            ..
        } if then_bb != else_bb => Some((kind, a, b, then_bb, else_bb)),
        Term::BranchIf {
            cond,
            then_bb,
            else_bb,
            ..
        } if then_bb != else_bb => {
            let op = def_op.get(cond.0 as usize).copied().flatten().or_else(|| {
                let mut b = cur_bb;
                for _ in 0..16 {
                    if let Some(found) = ir.blocks[b as usize]
                        .insts
                        .iter()
                        .rev()
                        .find(|ins| ins.res == Some(cond))
                        .map(|ins| ins.op)
                    {
                        return Some(found);
                    }
                    let parent = dom.idom[b as usize];
                    if parent == b || parent == u32::MAX {
                        break;
                    }
                    b = parent;
                }
                None
            })?;
            match op {
                Op::I32Cmp(cop, a, b) => Some((CmpBranchKind::I32(cop), a, b, then_bb, else_bb)),
                Op::I32CmpImm(cop, a, imm) => {
                    Some((CmpBranchKind::I32Imm(cop, imm), a, a, then_bb, else_bb))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Proves non-circular `u32` upper bounds on `Ty::I32` block parameters of join / loop-header
/// block `bid` by intersecting bounds proven across ALL non-self incoming edges.
///
/// Soundness: during dominator-tree DFS entry into `bid`, `st.non_wrap_bound` and `st.const32`
/// ONLY contain facts for values strictly dominating `bid`. On backedges, bounds are extracted
/// solely from explicit dominating-limit comparisons (`arg <u lim` where `lim` strictly dominates
/// `bid` and has a known upper bound) or immediate bounds (`arg <u C` / `arg <=u C`).
fn refine_join_param_bounds(
    bid: u32,
    ir: &IrFunc,
    pool: &[Val],
    dom: &CfgDom,
    st: &mut GvnState<'_>,
) {
    let bb = &ir.blocks[bid as usize];
    if bb.params.is_empty() || bb.params.len() > 16 {
        return;
    }
    let preds = dom.preds(bid);
    if preds.len() < 2 || preds.len() > 8 {
        return;
    }
    // Collect every distinct incoming edge `(pred, args, target_matches_then_opt)`.
    let mut incoming: Vec<(u32, ValRange)> = Vec::with_capacity(preds.len());
    for &p in preds {
        let pb = &ir.blocks[p as usize];
        match pb.term {
            Term::Jump { target, args } if target.0 == bid => {
                incoming.push((p, args));
            }
            Term::BranchIf {
                then_bb,
                then_args,
                else_bb,
                else_args,
                ..
            }
            | Term::CmpBranch {
                then_bb,
                then_args,
                else_bb,
                else_args,
                ..
            } => {
                if then_bb.0 == bid {
                    incoming.push((p, then_args));
                }
                if else_bb.0 == bid {
                    incoming.push((p, else_args));
                }
            }
            _ => return,
        }
    }
    if incoming.is_empty() || incoming.len() > 8 {
        return;
    }

    let edge_bound_for = |pred: u32, arg: Val, st: &GvnState<'_>| -> Option<u64> {
        let mut best: Option<u64> = None;
        let mut tighten = |b: u64| {
            best = Some(best.map_or(b, |old| old.min(b)));
        };
        if let Some(b) = st.non_wrap_bound[arg.0 as usize] {
            tighten(b);
        }
        if let Some(c) = st.const32[arg.0 as usize] {
            tighten(u64::from(c as u32));
        } else {
            // Check if `arg` is defined by `ConstI32` inside `pred` itself.
            for ins in &ir.blocks[pred as usize].insts {
                if ins.res == Some(arg) {
                    if let Op::ConstI32(c) = ins.op {
                        tighten(u64::from(c as u32));
                    }
                    break;
                }
            }
        }
        // `arg <=u min_src` when `arg = min_u(min_src, C)` (always true for unsigned u32).
        let min_src = unwrap_min_u_src(arg, &st.def_op, &st.const32);
        if let Some(ms) = min_src
            && let Some(b) = st.non_wrap_bound[ms.0 as usize]
        {
            tighten(b);
        }
        // Walk up to 4 single-predecessor branch edges ending at `(pred -> bid)`.
        let mut child = bid;
        let mut cur = pred;
        for _hop in 0..4 {
            if let Some((kind, a, b, then_bb, else_bb)) =
                extract_term_i32_cmp(cur, ir, dom, &st.def_op)
            {
                let on_then = then_bb.0 == child;
                let on_else = else_bb.0 == child;
                if on_then ^ on_else {
                    let matches_arg = |v: Val| v == arg || min_src == Some(v);
                    match kind {
                        CmpBranchKind::I32Imm(cop, imm) if matches_arg(a) => {
                            let eff = if on_then { cop } else { cop.invert_int() };
                            let ku = u64::from(imm as u32);
                            match eff {
                                CmpOp::LtU if ku > 0 => tighten(ku - 1),
                                CmpOp::LeU => tighten(ku),
                                _ => {}
                            }
                        }
                        CmpBranchKind::I32(cop) => {
                            let eff = if on_then { cop } else { cop.invert_int() };
                            let check_lim =
                                |lim: Val, strict: bool, tighten: &mut dyn FnMut(u64)| {
                                    if bb.params.contains(&lim) {
                                        return;
                                    }
                                    if let Some(bl) = st.non_wrap_bound[lim.0 as usize] {
                                        if strict {
                                            if bl > 0 {
                                                tighten(bl - 1);
                                            }
                                        } else {
                                            tighten(bl);
                                        }
                                    }
                                };
                            match eff {
                                CmpOp::LtU if matches_arg(a) => check_lim(b, true, &mut tighten),
                                CmpOp::GtU if matches_arg(b) => check_lim(a, true, &mut tighten),
                                CmpOp::LeU if matches_arg(a) => check_lim(b, false, &mut tighten),
                                CmpOp::GeU if matches_arg(b) => check_lim(a, false, &mut tighten),
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                }
            }
            if cur == bid {
                break;
            }
            let cpreds = dom.preds(cur);
            if cpreds.len() != 1 || cpreds[0] == cur {
                break;
            }
            child = cur;
            cur = cpreds[0];
        }
        best
    };

    for (p_idx, &p) in bb.params.iter().enumerate() {
        if ir.val_tys[p.0 as usize] != Ty::I32 {
            continue;
        }
        let mut joined: Option<u64> = None;
        let mut all_bounded = true;
        for &(pred, args) in &incoming {
            let arg = pool[args.start as usize + p_idx];
            if arg == p {
                continue;
            }
            if let Some(eb) = edge_bound_for(pred, arg, st) {
                joined = Some(joined.map_or(eb, |old| old.max(eb)));
                continue;
            }
            // Inductive non-negative signed counter (`p` enters `>= 0` and backedge passes
            // `p + 1` along a path guarded by `p <s _`, so `0 <= p <= i32::MAX - 1` => `p + 1 <= i32::MAX`).
            let is_p_plus_1 = ir.blocks[pred as usize].insts.iter().any(|ins| {
                ins.res == Some(arg)
                    && matches!(ins.op, Op::I32BinImm(IntBinOp::Add, x, 1) if x == p)
            });
            let mut guarded_lt_s = false;
            if is_p_plus_1 {
                let mut child = bid;
                let mut cur = pred;
                for _hop in 0..4 {
                    if let Some((CmpBranchKind::I32(cop), a, b, then_bb, else_bb)) =
                        extract_term_i32_cmp(cur, ir, dom, &st.def_op)
                    {
                        let on_then = then_bb.0 == child;
                        let on_else = else_bb.0 == child;
                        if on_then ^ on_else {
                            let eff = if on_then { cop } else { cop.invert_int() };
                            if matches!(eff, CmpOp::LtS if a == p)
                                || matches!(eff, CmpOp::GtS if b == p)
                            {
                                guarded_lt_s = true;
                                break;
                            }
                        }
                    }
                    if cur == bid {
                        break;
                    }
                    let cpreds = dom.preds(cur);
                    if cpreds.len() != 1 || cpreds[0] == cur {
                        break;
                    }
                    child = cur;
                    cur = cpreds[0];
                }
            }
            if guarded_lt_s {
                joined = Some(joined.map_or(i32::MAX as u64, |old| old.max(i32::MAX as u64)));
                continue;
            }
            all_bounded = false;
            break;
        }
        if all_bounded
            && let Some(bound) = joined
            && bound <= u64::from(u32::MAX)
        {
            st.tighten_bound(p, bound);
        }
    }
}

#[inline]
fn fold_taut_cmp_same(op: CmpOp) -> bool {
    matches!(
        op,
        CmpOp::Eq | CmpOp::LeS | CmpOp::LeU | CmpOp::GeS | CmpOp::GeU
    )
}

#[inline]
fn fold_taut_i32_cmp_imm(op: CmpOp, imm: i32) -> Option<bool> {
    match (op, imm) {
        (CmpOp::LtU, 0) | (CmpOp::GtU, -1) | (CmpOp::LtS, i32::MIN) | (CmpOp::GtS, i32::MAX) => {
            Some(false)
        }
        (CmpOp::GeU, 0) | (CmpOp::LeU, -1) | (CmpOp::GeS, i32::MIN) | (CmpOp::LeS, i32::MAX) => {
            Some(true)
        }
        _ => None,
    }
}

#[inline]
fn fold_taut_i64_cmp_imm(op: CmpOp, imm: i64) -> Option<bool> {
    match (op, imm) {
        (CmpOp::LtU, 0) | (CmpOp::GtU, -1) | (CmpOp::LtS, i64::MIN) | (CmpOp::GtS, i64::MAX) => {
            Some(false)
        }
        (CmpOp::GeU, 0) | (CmpOp::LeU, -1) | (CmpOp::GeS, i64::MIN) | (CmpOp::LeS, i64::MAX) => {
            Some(true)
        }
        _ => None,
    }
}
