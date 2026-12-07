//! Memory/BCE/forwarding, GC type & field CSE, global/table/call effect tracking.

use super::super::{CfgDom, ModuleEffects};
use super::state::{
    GcExactType, GvnKey, GvnState, MemFact, MemFactKind, OP_FLAG_BYTE_LOAD, OP_FLAG_BYTE_STORE,
    OP_FLAG_DIV_REM, OP_FLAG_F64_LOAD, OP_FLAG_SELECT, OP_FLAG_UNCHECKED_MEM, OP_FLAG_V128_MEM,
    UndoEntry,
};
use crate::x64::ir::{CmpOp, Inst, IntBinOp, IrFunc, LoadKind, Op, StoreKind, Term, Ty, Val};
use crate::x64::module::X64Module;

pub(super) struct FnEffectSummary {
    pub(super) fn_may_grow: bool,
    pub(super) fn_writes_mem: bool,
    pub(super) block_writes_mem: Vec<bool>,
    pub(super) fn_writes_all_globals: bool,
    pub(super) fn_writes_any_global: bool,
    pub(super) fn_written_globals: Vec<u64>,
    pub(super) fn_writes_all_tables: bool,
    pub(super) fn_written_tables: u64,
    pub(super) op_flags: u8,
}

pub(super) fn scan_fn_effects(
    ir: &IrFunc,
    dom: &CfgDom,
    module: &X64Module,
    effects: &ModuleEffects,
    mut fn_written_globals: Vec<u64>,
) -> FnEffectSummary {
    let fixed_mem = module.fixed32.is_some();
    // Precompute exact function-level write/grow flags (so read-only globals, fixed memories, and
    // non-mutating functions keep facts valid across the ENTIRE dominator tree including joins & loops!).
    let mut fn_may_grow = false;
    let mut fn_writes_mem = false;
    let mut block_writes_mem = vec![false; ir.blocks.len()];
    let mut fn_writes_all_globals = false;
    let mut fn_writes_any_global = false;
    // Reuse caller-supplied `fn_written_globals` scratch buffer.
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
                Op::CallIndirect { .. }
                | Op::ContNew { .. }
                | Op::ContBind { .. }
                | Op::ContSuspend { .. }
                | Op::ContSwitch { .. }
                | Op::ContResume { .. } => {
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

    FnEffectSummary {
        fn_may_grow,
        fn_writes_mem,
        block_writes_mem,
        fn_writes_all_globals,
        fn_writes_any_global,
        fn_written_globals,
        fn_writes_all_tables,
        fn_written_tables,
        op_flags,
    }
}

/// Handles memory/BCE/forwarding, GC, `MemSize`, `Global*`, `Table*`, and `Call*` instructions.
/// Returns `None` when the instruction was either eliminated or finalized into `out_insts`, or
/// `Some(inst)` when it should fall through to pure constant folding, GVN, and bound tracking.
#[allow(clippy::too_many_arguments)]
pub(super) fn process_mem_gc_inst(
    mut inst: Inst,
    st: &mut GvnState<'_>,
    val_tys: &[Ty],
    uses_gc: bool,
    pool: &[Val],
    allow_bce: bool,
    out_insts: &mut Vec<Inst>,
    ir_mutated: &mut bool,
) -> Option<Inst> {
    // Promote newly-known constant `MemCopy`/`MemFill` lengths (<= 128) after inlining/GVN.
    if !st.module.memory64 {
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
                    *ir_mutated = true;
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
                    *ir_mutated = true;
                }
            }
            _ => {}
        }
    }

    // Wrap-safe addressing-mode folding + cross-block dominator BCE + alias-aware Load/Store forwarding.
    match &mut inst.op {
        Op::BoundsCheck { addr, end_off, .. } => {
            if allow_bce && st.is_checked(*addr, *end_off) {
                *ir_mutated = true;
                return None;
            }
            st.record_checked(*addr, *end_off);
            if let Some(res) = inst.res {
                st.def_op[res.0 as usize] = Some(inst.op);
            }
            out_insts.push(inst);
            return None;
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
                *ir_mutated = true;
            }
            let sz = kind.bytes();
            let end = (*offset).saturating_add(sz);
            let is_safe = *checked || st.is_checked(*addr, end);
            if allow_bce && is_safe {
                *checked = true;
            }
            let const_addr = if st.module.memory64 {
                None
            } else {
                st.const32[addr.0 as usize].map(|c| u64::from(c as u32).saturating_add(*offset))
            };
            if is_safe
                && let Some(res) = inst.res
                && let Some(prev_v) = st.find_forward_val(*addr, const_addr, *offset, *kind)
            {
                // Dominated by an identical load or exact-width store with no aliasing write -> forward!
                st.record_checked(*addr, end);
                st.set_subst(res, prev_v);
                return None;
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
                    val_ty: val_tys[res.0 as usize],
                });
                match *kind {
                    LoadKind::I32Load8U | LoadKind::I64Load8U => st.tighten_bound(res, 255),
                    LoadKind::I32Load16U | LoadKind::I64Load16U => st.tighten_bound(res, 65_535),
                    LoadKind::I64Load32U => st.tighten_bound(res, u64::from(u32::MAX)),
                    _ => {}
                }
            }
            if let Some(res) = inst.res {
                st.def_op[res.0 as usize] = Some(inst.op);
            }
            out_insts.push(inst);
            return None;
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
                    if let Some(Op::I32BinImm(IntBinOp::And, x, m)) = st.def_op[val.0 as usize]
                        && (m & 0xff) == 0xff
                    {
                        *val = x;
                        *ir_mutated = true;
                    }
                }
                StoreKind::I16 => {
                    if let Some(Op::I32BinImm(IntBinOp::And, x, m)) = st.def_op[val.0 as usize]
                        && (m & 0xffff) == 0xffff
                    {
                        *val = x;
                        *ir_mutated = true;
                    }
                }
                _ => {}
            }
            let (na, noff) = st.try_fold_addr(*addr, *offset);
            if na != *addr || noff != *offset {
                *addr = na;
                *offset = noff;
                *ir_mutated = true;
            }
            let sz = kind.bytes();
            let end = (*offset).saturating_add(sz);
            if allow_bce && (*checked || st.is_checked(*addr, end)) {
                *checked = true;
            }
            st.record_checked(*addr, end);
            let const_addr = if st.module.memory64 {
                None
            } else {
                st.const32[addr.0 as usize].map(|c| u64::from(c as u32).saturating_add(*offset))
            };
            st.kill_aliasing_mem_facts(*addr, const_addr, *offset, sz);
            st.push_mem_fact(MemFact {
                addr: *addr,
                const_addr,
                offset: *offset,
                size: sz,
                kind: MemFactKind::Store(*kind),
                val: *val,
                val_ty: val_tys[val.0 as usize],
            });
            if let Some(res) = inst.res {
                st.def_op[res.0 as usize] = Some(inst.op);
            }
            out_insts.push(inst);
            return None;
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
                *ir_mutated = true;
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
            return None;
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
                *ir_mutated = true;
            }
            let sz = u64::from(*width);
            let end = (*offset).saturating_add(sz);
            if allow_bce && (*checked || st.is_checked(*addr, end)) {
                *checked = true;
            }
            st.record_checked(*addr, end);
            let const_addr = if st.module.memory64 {
                None
            } else {
                st.const32[addr.0 as usize].map(|c| u64::from(c as u32).saturating_add(*offset))
            };
            st.kill_aliasing_mem_facts(*addr, const_addr, *offset, sz);
            if let Some(res) = inst.res {
                st.def_op[res.0 as usize] = Some(inst.op);
            }
            out_insts.push(inst);
            return None;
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
            let mut forwarded_lanes: [(u32, Val, StoreKind); 4] = [(0, Val(0), StoreKind::I64); 4];
            let mut n_lanes = 0usize;
            if allow_bce && *len > 0 && *len <= 32 && (*len & 3) == 0 {
                let (mut s_base, mut s_off) = st.try_fold_addr(*src, 0);
                if s_off.saturating_add(end) > i32::MAX as u64 {
                    s_base = *src;
                    s_off = 0;
                }
                let s_const_base = if st.module.memory64 {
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
                        && let Some((v, sk)) = st.find_exact_lane_fact(s_base, ca, off, 8)
                    {
                        forwarded_lanes[n_lanes] = (cur, v, sk);
                        n_lanes += 1;
                        cur += 8;
                    } else if let Some((v, sk)) = st.find_exact_lane_fact(s_base, ca, off, 4) {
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
                *ir_mutated = true;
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
                    let ca = if st.module.memory64 {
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
                        val_ty: val_tys[val.0 as usize],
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
                return None;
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
            return None;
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
            return None;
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
            return None;
        }
        Op::StructNew { ty, fields } => {
            st.gc_alloc_epoch = st.gc_alloc_epoch.wrapping_add(1);
            if let Some(res) = inst.res {
                let ty_u = *ty;
                let fields_r = *fields;
                st.gc_exact_types[res.0 as usize] =
                    Some(GcExactType::Concrete(st.module.type_canon[ty_u as usize]));
                st.mark_non_zero(res);
                if let crate::x64::module::GcCompositeInfo::Struct {
                    fields: ref sfields,
                    ..
                } = st.module.gc_type(ty_u).composite
                {
                    let fvals = &pool
                        [fields_r.start as usize..fields_r.start as usize + fields_r.len as usize];
                    for (fi, (sf, &fv)) in sfields.iter().zip(fvals.iter()).enumerate() {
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
                            let is_traced = X64Module::storage_ref_kind(sf.storage).is_traced();
                            let key = if !sf.mutable && !is_traced {
                                GvnKey::ImmStructGet(ty_u, fi as u32, lk, res)
                            } else {
                                let w_ep = if sf.mutable {
                                    st.gc_struct_write_epoch(ty_u, fi as u32)
                                } else {
                                    0
                                };
                                let a_ep = if is_traced { st.gc_alloc_epoch } else { 0 };
                                GvnKey::MutStructGet(ty_u, fi as u32, lk, res, w_ep, a_ep)
                            };
                            st.insert_expr(key, fv);
                        }
                    }
                }
                st.def_op[res.0 as usize] = Some(inst.op);
            }
            out_insts.push(inst);
            return None;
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
            return None;
        }
        Op::StructNewDesc { ty, desc, fields } => {
            let desc_v = *desc;
            let ty_u = *ty;
            let fields_r = *fields;
            st.mark_non_zero(desc_v);
            st.gc_alloc_epoch = st.gc_alloc_epoch.wrapping_add(1);
            if let Some(res) = inst.res {
                st.gc_exact_types[res.0 as usize] =
                    Some(GcExactType::Concrete(st.module.type_canon[ty_u as usize]));
                st.mark_non_zero(res);
                st.insert_expr(GvnKey::RefGetDesc(res, st.gc_alloc_epoch), desc_v);
                if let crate::x64::module::GcCompositeInfo::Struct {
                    fields: ref sfields,
                    ..
                } = st.module.gc_type(ty_u).composite
                {
                    let fvals = &pool
                        [fields_r.start as usize..fields_r.start as usize + fields_r.len as usize];
                    for (fi, (sf, &fv)) in sfields.iter().zip(fvals.iter()).enumerate() {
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
                            let is_traced = X64Module::storage_ref_kind(sf.storage).is_traced();
                            let key = if !sf.mutable && !is_traced {
                                GvnKey::ImmStructGet(ty_u, fi as u32, lk, res)
                            } else {
                                let w_ep = if sf.mutable {
                                    st.gc_struct_write_epoch(ty_u, fi as u32)
                                } else {
                                    0
                                };
                                let a_ep = if is_traced { st.gc_alloc_epoch } else { 0 };
                                GvnKey::MutStructGet(ty_u, fi as u32, lk, res, w_ep, a_ep)
                            };
                            st.insert_expr(key, fv);
                        }
                    }
                }
                st.def_op[res.0 as usize] = Some(inst.op);
            }
            out_insts.push(inst);
            return None;
        }
        Op::StructNewDefaultDesc { ty, desc } => {
            let desc_v = *desc;
            st.mark_non_zero(desc_v);
            st.gc_alloc_epoch = st.gc_alloc_epoch.wrapping_add(1);
            if let Some(res) = inst.res {
                st.gc_exact_types[res.0 as usize] =
                    Some(GcExactType::Concrete(st.module.type_canon[*ty as usize]));
                st.mark_non_zero(res);
                st.insert_expr(GvnKey::RefGetDesc(res, st.gc_alloc_epoch), desc_v);
                st.def_op[res.0 as usize] = Some(inst.op);
            }
            out_insts.push(inst);
            return None;
        }
        Op::RefGetDesc { obj, .. } => {
            let obj_v = *obj;
            st.mark_non_zero(obj_v);
            if let Some(res) = inst.res {
                let key = GvnKey::RefGetDesc(obj_v, st.gc_alloc_epoch);
                if let Some(&prev_v) = st.exprs.get(&key) {
                    st.set_subst(res, prev_v);
                    *ir_mutated = true;
                    return None;
                }
                st.insert_expr(key, res);
                st.mark_non_zero(res);
                st.def_op[res.0 as usize] = Some(inst.op);
            }
            out_insts.push(inst);
            return None;
        }
        Op::RefTestDescEq { desc, .. } => {
            st.mark_non_zero(*desc);
            if let Some(res) = inst.res {
                st.def_op[res.0 as usize] = Some(inst.op);
            }
            out_insts.push(inst);
            return None;
        }
        Op::RefCastDescEq {
            val,
            desc,
            nullable,
            heap,
        } => {
            let val_v = *val;
            let desc_v = *desc;
            let null_b = *nullable;
            let heap_t = *heap;
            st.mark_non_zero(desc_v);
            if let Some(res) = inst.res {
                st.push_gc_type_fact(val_v, null_b, heap_t, true);
                st.push_gc_type_fact(res, null_b, heap_t, true);
                if !null_b {
                    st.mark_non_zero(val_v);
                    st.mark_non_zero(res);
                }
                if let Some(ex) = st.gc_exact_types[val_v.0 as usize] {
                    st.gc_exact_types[res.0 as usize] = Some(ex);
                }
                st.def_op[res.0 as usize] = Some(inst.op);
            }
            out_insts.push(inst);
            return None;
        }
        Op::ArrayNew { ty, len, .. }
        | Op::ArrayNewDefault { ty, len }
        | Op::ArrayNewData { ty, len, .. }
        | Op::ArrayNewElem { ty, len, .. } => {
            let len_v = *len;
            st.gc_alloc_epoch = st.gc_alloc_epoch.wrapping_add(1);
            if let Some(res) = inst.res {
                st.gc_exact_types[res.0 as usize] =
                    Some(GcExactType::Concrete(st.module.type_canon[*ty as usize]));
                st.mark_non_zero(res);
                st.insert_expr(GvnKey::ArrayLen(res), len_v);
                st.def_op[res.0 as usize] = Some(inst.op);
            }
            out_insts.push(inst);
            return None;
        }
        Op::ArrayNewFixed { ty, .. } => {
            st.gc_alloc_epoch = st.gc_alloc_epoch.wrapping_add(1);
            if let Some(res) = inst.res {
                st.gc_exact_types[res.0 as usize] =
                    Some(GcExactType::Concrete(st.module.type_canon[*ty as usize]));
                st.mark_non_zero(res);
                st.def_op[res.0 as usize] = Some(inst.op);
            }
            out_insts.push(inst);
            return None;
        }
        Op::AnyConvertExtern(_) => {
            st.gc_alloc_epoch = st.gc_alloc_epoch.wrapping_add(1);
            if let Some(res) = inst.res {
                st.def_op[res.0 as usize] = Some(inst.op);
            }
            out_insts.push(inst);
            return None;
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
        Op::I64Eqz(v) if uses_gc => {
            let val_v = *v;
            if st.gc_exact_types[val_v.0 as usize] == Some(GcExactType::Null) {
                inst.op = Op::ConstI32(1);
                *ir_mutated = true;
            } else if st.non_zero[val_v.0 as usize]
                || matches!(
                    st.gc_exact_types[val_v.0 as usize],
                    Some(GcExactType::I31 | GcExactType::Concrete(_))
                )
            {
                inst.op = Op::ConstI32(0);
                *ir_mutated = true;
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
            if let crate::x64::module::GcCompositeInfo::Struct { ref fields, .. } =
                st.module.gc_type(ty_u).composite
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
                    let is_traced = X64Module::storage_ref_kind(sf.storage).is_traced();
                    let a_ep = if is_traced { st.gc_alloc_epoch } else { 0 };
                    let w_ep = st.gc_struct_write_epoch(ty_u, field_u);
                    st.insert_expr(
                        GvnKey::MutStructGet(ty_u, field_u, lk, obj_v, w_ep, a_ep),
                        val_v,
                    );
                }
            }
            out_insts.push(inst);
            return None;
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
                if let crate::x64::module::GcCompositeInfo::Struct { ref fields, .. } =
                    st.module.gc_type(ty_u).composite
                    && let Some(sf) = fields.get(field_u as usize)
                {
                    if !sf.mutable
                        && matches!(
                            st.def_op[obj_v.0 as usize],
                            Some(Op::StructNewDefault(_) | Op::StructNewDefaultDesc { .. })
                        )
                    {
                        let zero_op = match sf.storage {
                            crate::x64::module::GcStorageKind::I8
                            | crate::x64::module::GcStorageKind::I16
                            | crate::x64::module::GcStorageKind::I32 => Some(Op::ConstI32(0)),
                            crate::x64::module::GcStorageKind::I64 => Some(Op::ConstI64(0)),
                            crate::x64::module::GcStorageKind::F32 => Some(Op::ConstF32(0)),
                            crate::x64::module::GcStorageKind::F64 => Some(Op::ConstF64(0)),
                            _ => None,
                        };
                        if let Some(zop) = zero_op {
                            inst.op = zop;
                            *ir_mutated = true;
                            return Some(inst);
                        }
                    }
                    let is_traced = X64Module::storage_ref_kind(sf.storage).is_traced();
                    let key = if !sf.mutable && !is_traced {
                        GvnKey::ImmStructGet(ty_u, field_u, kind_v, obj_v)
                    } else {
                        let w_ep = if sf.mutable {
                            st.gc_struct_write_epoch(ty_u, field_u)
                        } else {
                            0
                        };
                        let a_ep = if is_traced { st.gc_alloc_epoch } else { 0 };
                        GvnKey::MutStructGet(ty_u, field_u, kind_v, obj_v, w_ep, a_ep)
                    };
                    if let Some(&prev_v) = st.exprs.get(&key) {
                        st.set_subst(res, prev_v);
                        *ir_mutated = true;
                        return None;
                    }
                    if sf.non_null {
                        st.mark_non_zero(res);
                    }
                    st.insert_expr(key, res);
                }
                st.def_op[res.0 as usize] = Some(inst.op);
            }
            out_insts.push(inst);
            return None;
        }
        Op::ArrayLen(arr) => {
            let arr_v = *arr;
            st.mark_non_zero(arr_v);
            if let Some(Op::ArrayNewFixed { elems, .. }) = st.def_op[arr_v.0 as usize] {
                inst.op = Op::ConstI32(elems.len as i32);
                *ir_mutated = true;
            }
        }
        Op::ArrayGet {
            ty,
            kind,
            arr,
            idx,
            checked,
        } => {
            let arr_v = *arr;
            let idx_v = *idx;
            let ty_u = *ty;
            let kind_v = *kind;
            if allow_bce && !*checked {
                let proven_in_bounds =
                    st.exprs
                        .get(&GvnKey::ArrayLen(arr_v))
                        .is_some_and(|&len_v| {
                            st.eval_rel_u(CmpOp::LtU, idx_v, len_v) == Some(true)
                                || st.min_u.get(&len_v).is_some_and(|&min_len| {
                                    st.const32[idx_v.0 as usize]
                                        .is_some_and(|c| (c as u32) < min_len)
                                        || st.non_wrap_bound[idx_v.0 as usize]
                                            .is_some_and(|b| b < u64::from(min_len))
                                })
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
                    *ir_mutated = true;
                }
            }
            st.mark_non_zero(arr_v);
            if let Some(res) = inst.res {
                if let crate::x64::module::GcCompositeInfo::Array {
                    elem,
                    mutable,
                    elem_non_null,
                    ..
                } = st.module.gc_type(ty_u).composite
                {
                    if !mutable {
                        let is_traced = X64Module::storage_ref_kind(elem).is_traced();
                        let a_ep = if is_traced { st.gc_alloc_epoch } else { 0 };
                        let key = if let Some(c) = st.const32[idx_v.0 as usize] {
                            GvnKey::ImmArrayGetConst(ty_u, kind_v, arr_v, c, a_ep)
                        } else {
                            GvnKey::ImmArrayGet(ty_u, kind_v, arr_v, idx_v, a_ep)
                        };
                        if let Some(&prev_v) = st.exprs.get(&key) {
                            st.set_subst(res, prev_v);
                            *ir_mutated = true;
                            return None;
                        }
                        st.insert_expr(key, res);
                    }
                    if elem_non_null {
                        st.mark_non_zero(res);
                    }
                }
                st.def_op[res.0 as usize] = Some(inst.op);
            }
            out_insts.push(inst);
            return None;
        }
        Op::ArraySet {
            arr, idx, checked, ..
        } => {
            let arr_v = *arr;
            let idx_v = *idx;
            if allow_bce && !*checked {
                let proven_in_bounds =
                    st.exprs
                        .get(&GvnKey::ArrayLen(arr_v))
                        .is_some_and(|&len_v| {
                            st.eval_rel_u(CmpOp::LtU, idx_v, len_v) == Some(true)
                                || st.min_u.get(&len_v).is_some_and(|&min_len| {
                                    st.const32[idx_v.0 as usize]
                                        .is_some_and(|c| (c as u32) < min_len)
                                        || st.non_wrap_bound[idx_v.0 as usize]
                                            .is_some_and(|b| b < u64::from(min_len))
                                })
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
                    *ir_mutated = true;
                }
            }
            st.mark_non_zero(arr_v);
            if let Some(res) = inst.res {
                st.def_op[res.0 as usize] = Some(inst.op);
            }
            out_insts.push(inst);
            return None;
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
                    || (null_b && st.exprs.contains_key(&GvnKey::RefCast(val_v, true, heap_t)))
                    || st.eval_gc_ref_test(val_v, null_b, heap_t) == Some(true);
                if redundant {
                    st.set_subst(res, val_v);
                    *ir_mutated = true;
                    return None;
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
            return None;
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
                || (null_b && st.exprs.contains_key(&GvnKey::RefCast(val_v, true, heap_t)))
            {
                Some(true)
            } else {
                st.eval_gc_ref_test(val_v, null_b, heap_t)
            };
            if let Some(b) = known {
                inst.op = Op::ConstI32(i32::from(b));
                *ir_mutated = true;
            }
        }
        Op::FuncRef(_) => {
            if let Some(res) = inst.res {
                st.mark_non_zero(res);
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
            return None;
        }
        Op::MemSize => {
            if let Some(res) = inst.res {
                let ep = if st.fn_may_grow { st.grow_epoch } else { 0 };
                if let Some((sep, sv)) = st.mem_size
                    && sep == ep
                {
                    st.set_subst(res, sv);
                    return None;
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
            return None;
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
                        return None;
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
            return None;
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
                    *ir_mutated = true;
                    return None;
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
            return None;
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
                    return None;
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
            return None;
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
            return None;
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
            if st.effects.writes_all_tables[f] || st.effects.written_tables[f] != 0 {
                st.tbl_epoch = st.tbl_epoch.wrapping_add(1);
            }
            if uses_gc {
                if st.effects.writes_gc[f] {
                    st.gc_write_epoch = st.gc_write_epoch.wrapping_add(1);
                }
                if st.effects.allocs_gc[f] {
                    st.gc_alloc_epoch = st.gc_alloc_epoch.wrapping_add(1);
                }
            }
            if let Some(res) = inst.res {
                st.def_op[res.0 as usize] = Some(inst.op);
            }
            out_insts.push(inst);
            return None;
        }
        Op::CallIndirect { .. }
        | Op::ContNew { .. }
        | Op::ContBind { .. }
        | Op::ContSuspend { .. }
        | Op::ContSwitch { .. }
        | Op::ContResume { .. } => {
            st.clear_mem_facts();
            if st.module.fixed32.is_none() || !st.module.extra_memories.is_empty() {
                st.grow_epoch = st.grow_epoch.wrapping_add(1);
            }
            st.glob_epoch = st.glob_epoch.wrapping_add(1);
            st.tbl_epoch = st.tbl_epoch.wrapping_add(1);
            if uses_gc {
                st.gc_write_epoch = st.gc_write_epoch.wrapping_add(1);
                st.gc_alloc_epoch = st.gc_alloc_epoch.wrapping_add(1);
            }
            if let Some(res) = inst.res {
                st.def_op[res.0 as usize] = Some(inst.op);
            }
            out_insts.push(inst);
            return None;
        }
        Op::ContReadResult { .. } => {
            if let Some(res) = inst.res {
                st.def_op[res.0 as usize] = Some(inst.op);
            }
            out_insts.push(inst);
            return None;
        }
        _ => {}
    }

    Some(inst)
}

pub(super) fn invalidate_catching_call_term(term_snap: Term, uses_gc: bool, st: &mut GvnState<'_>) {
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
            if uses_gc {
                if st.effects.writes_gc[f] {
                    st.gc_write_epoch = st.gc_write_epoch.wrapping_add(1);
                }
                if st.effects.allocs_gc[f] {
                    st.gc_alloc_epoch = st.gc_alloc_epoch.wrapping_add(1);
                }
            }
        }
        Term::CallIndirectCatch { .. } => {
            st.clear_mem_facts();
            if st.module.fixed32.is_none() || !st.module.extra_memories.is_empty() {
                st.grow_epoch = st.grow_epoch.wrapping_add(1);
            }
            st.glob_epoch = st.glob_epoch.wrapping_add(1);
            st.tbl_epoch = st.tbl_epoch.wrapping_add(1);
            if uses_gc {
                st.gc_write_epoch = st.gc_write_epoch.wrapping_add(1);
                st.gc_alloc_epoch = st.gc_alloc_epoch.wrapping_add(1);
            }
        }
        _ => {}
    }
}
