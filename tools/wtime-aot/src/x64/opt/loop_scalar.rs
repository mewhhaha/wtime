//! Loop-invariant code motion, scalar loop rewrites, and scheduling.

use super::cfg::{remap_op_uses_map, rewrite_op_uses, rewrite_term_uses};
use super::{CfgDom, HashMap, HashSet, ModuleEffects, PassResult, Res, fx_map, fx_map_cap, fx_set};
use crate::x64::ir::{
    Block, BlockId, CmpBranchKind, CmpOp, FloatBinOp, FloatUnOp, Inst, IntBinOp, IrFunc, LoadKind,
    Op, StoreKind, Term, Ty, Val, ValRange,
};
use crate::x64::module::{
    CompileBudget, MAX_BLOCKS_PER_FN, MAX_IR_VALS_PER_FN, MAX_VAL_POOL_PER_FN, X64Module,
};

// ============================================================================
// 4. Conservative LICM
// ============================================================================

const LICM_MAX_HOIST_PER_LOOP: usize = 12;
const LICM_MAX_HOIST_PER_LOOP_LOW_PRESSURE: usize = 24;
const LICM_LOW_PRESSURE_HDR_PARAMS: usize = 6;
fn is_pure_licm_op(op: &Op) -> bool {
    match *op {
        // Hoist non-imm32 64-bit integer constants (e.g. loop-expanded magic divisors `0xcccccccd`,
        // `0xaaaaaaab`) so they live in a GP register across the loop instead of reloading every iter
        // (and regalloc retains `score == 0` `Remat` fallback under register pressure).
        Op::ConstI64(c) => c < i32::MIN as i64 || c > i32::MAX as i64,
        // Skip cheap zero floats (`xorps`, 3 bytes) to avoid lengthening live ranges across loops.
        Op::ConstF32(b) => b != 0,
        Op::ConstF64(b) => b != 0,
        Op::ConstV128(_)
        | Op::I32Eqz(_)
        | Op::I64Eqz(_)
        | Op::I32Clz(_)
        | Op::I32Ctz(_)
        | Op::I32Popcnt(_)
        | Op::I64Clz(_)
        | Op::I64Ctz(_)
        | Op::I64Popcnt(_)
        | Op::I32WrapI64(_)
        | Op::I64ExtendI32S(_)
        | Op::I64ExtendI32U(_)
        | Op::I32Extend8S(_)
        | Op::I32Extend16S(_)
        | Op::I64Extend8S(_)
        | Op::I64Extend16S(_)
        | Op::I64Extend32S(_)
        | Op::I32Cmp(_, _, _)
        | Op::I32CmpImm(_, _, _)
        | Op::I64Cmp(_, _, _)
        | Op::I64CmpImm(_, _, _)
        | Op::F32Cmp(_, _, _)
        | Op::F64Cmp(_, _, _)
        | Op::F32Un(_, _)
        | Op::F64Un(_, _)
        | Op::F32Bin(_, _, _)
        | Op::F64Bin(_, _, _)
        | Op::F32DemoteF64(_)
        | Op::F64PromoteF32(_)
        | Op::F32ConvertI32S(_)
        | Op::F32ConvertI32U(_)
        | Op::F32ConvertI64S(_)
        | Op::F32ConvertI64U(_)
        | Op::F64ConvertI32S(_)
        | Op::F64ConvertI32U(_)
        | Op::F64ConvertI64S(_)
        | Op::F64ConvertI64U(_)
        | Op::I32ReinterpretF32(_)
        | Op::I64ReinterpretF64(_)
        | Op::F32ReinterpretI32(_)
        | Op::F64ReinterpretI64(_)
        | Op::Select { .. }
        | Op::CmpSelect { .. }
        | Op::AddScaled { .. }
        | Op::V128Splat { .. }
        | Op::V128ExtractLane { .. }
        | Op::V128ReplaceLane { .. }
        | Op::V128Shuffle { .. }
        | Op::V128Un { .. }
        | Op::V128Bin { .. }
        | Op::V128Ternary { .. }
        | Op::V128ToI32 { .. }
        | Op::V128Shift { .. }
        | Op::RefEq(_, _)
        | Op::RefTest { .. } => true,
        Op::I32Bin(bop, _, _) | Op::I64Bin(bop, _, _) => !matches!(
            bop,
            IntBinOp::DivS | IntBinOp::DivU | IntBinOp::RemS | IntBinOp::RemU
        ),
        Op::I32BinImm(bop, _, imm) | Op::I64BinImm(bop, _, imm) => {
            !matches!(
                bop,
                IntBinOp::DivS | IntBinOp::DivU | IntBinOp::RemS | IntBinOp::RemU
            ) || (imm != 0 && !(bop == IntBinOp::DivS && imm == -1))
        }
        Op::Trunc(t, _) => !t.can_trap(),
        // NEVER hoist Load, Store, BoundsCheck, TableGet, TableSet, Call, CallIndirect, MemGrow, MemCopy*, MemFill*, Trap!
        _ => false,
    }
}

/// Conservative LICM: hoists strictly non-trapping loop-invariant pure ops, uninvalidated
/// `GlobalGet(g)`, uninvalidated `MemSize`, and (via guarded preheaders when a header check
/// proves `divisor != 0`) loop-invariant unsigned `DivU`/`RemU` out of natural loops.
/// Returns `true` if a new guarded preheader block was created (requiring CFG/dom rebuild).
pub fn run_licm(
    ir: &mut IrFunc,
    dom: &CfgDom,
    module: &X64Module,
    effects: &ModuleEffects,
    budget: Option<&CompileBudget>,
) -> Res<bool> {
    run_licm_with_guarded_preheader(ir, dom, module, effects, true, budget)
}

pub(super) fn run_licm_with_guarded_preheader(
    ir: &mut IrFunc,
    dom: &CfgDom,
    module: &X64Module,
    effects: &ModuleEffects,
    allow_guarded_preheader: bool,
    budget: Option<&CompileBudget>,
) -> Res<bool> {
    let n = ir.blocks.len();
    if n <= 1 {
        return Ok(false);
    }

    let loops = dom.natural_loops();
    if loops.is_empty() {
        return Ok(false);
    }

    // Pre-filter loops that have a unique dominating `Jump` preheader BEFORE allocating
    // `def_block` or scanning the entire function.
    let mut valid_loops: Vec<(&super::cfg::NaturalLoop, u32)> = Vec::new();
    for lp in loops.iter().filter(|lp| lp.header != 0) {
        let hdr = lp.header;
        let body_set = &lp.members;
        let mut outside_preds = dom
            .preds(hdr)
            .iter()
            .copied()
            .filter(|p| !body_set.contains(p));
        let Some(pre) = outside_preds.next() else {
            continue;
        };
        if outside_preds.next().is_some() {
            continue;
        }
        if !matches!(ir.blocks[pre as usize].term, Term::Jump { target, .. } if target.0 == hdr) {
            continue;
        }
        if !dom.dominates(pre, hdr) {
            continue;
        }
        valid_loops.push((lp, pre));
    }
    if valid_loops.is_empty() {
        return Ok(false);
    }

    // Map every Val -> defining block once (MSB tags `ConstI32`/`ConstI64` defs for O(1)
    // constant-address load filtering). Populate `const_i32_vals`/`const_i64_vals` lazily
    // ONLY if a loop actually needs GC or read-only-load dominator-chain/const-addr analysis.
    const DEF_CONST_FLAG: u32 = 1u32 << 31;
    let mut def_block = vec![u32::MAX; ir.val_tys.len()];
    for (bi, bb) in ir.blocks.iter().enumerate() {
        for &p in &bb.params {
            def_block[p.0 as usize] = bi as u32;
        }
        for inst in &bb.insts {
            if let Some(r) = inst.res {
                let flag = if matches!(inst.op, Op::ConstI32(_) | Op::ConstI64(_)) {
                    DEF_CONST_FLAG
                } else {
                    0
                };
                def_block[r.0 as usize] = (bi as u32) | flag;
            }
            match inst.op {
                Op::Call { rets, .. } | Op::CallIndirect { rets, .. } => {
                    for &rv in ir.pool_slice(rets) {
                        def_block[rv.0 as usize] = bi as u32;
                    }
                }
                _ => {}
            }
        }
    }
    let mut const_i32_vals: HashMap<Val, u64> = fx_map();
    let mut const_i64_vals: HashMap<Val, u64> = fx_map();
    let mut consts_populated = false;
    let mut hoisted_pre_const_i32: HashMap<i32, Val> = fx_map();
    let mut hoisted_pre_const_i64: HashMap<i64, Val> = fx_map();

    let any_mem_can_grow = module.fixed32.is_none() || !module.extra_memories.is_empty();
    let mem0_min_bytes = module.mem_min_bytes(0);
    let mut guarded_candidates = Vec::new();
    let mut loop_written_globals = vec![0u64; effects.global_words];
    let mut known_nonnull_at_pre = fx_set();
    let mut fixed_arr_lens: HashMap<Val, u32> = fx_map();
    let mut arr_len_to_arr: HashMap<Val, Val> = fx_map();
    let mut arr_min_len_at_pre: HashMap<Val, u64> = fx_map();
    let mut checked_arr_elem_at_pre: HashSet<(Val, Val)> = fx_set();
    let mut checked_end_at_pre: HashMap<(u32, Val), u64> = fx_map();
    let mut dom_chain: Vec<u32> = Vec::new();
    for (li, (lp, pre)) in valid_loops.into_iter().enumerate() {
        let (hdr, body, body_set) = (lp.header, &lp.body, &lp.members);
        if let Some(bg) = budget
            && (li & 15) == 0
        {
            bg.check_deadline()?;
        }

        // Compute loop-body effect summary + hoist-candidate presence in one pass so loops
        // with no invariant load/GC/pure/div candidates skip dominator-chain and fixpoint scans.
        let mut loop_grows_mem = false;
        let mut loop_writes_all_globals = false;
        let mut loop_writes_mem0 = false;
        let mut loop_writes_extra_mask = 0u64;
        let mut loop_writes_all_mems = false;
        loop_written_globals.fill(0);
        let mut has_gc_hoist_candidate = false;
        let mut has_mem0_ext_load = false;
        let mut has_mem0_const_load = false;
        let mut has_extra_ext_load = false;
        let mut has_extra_const_load = false;
        let mut has_global_get_cand = false;
        let mut has_mem_size_cand = false;
        let mut has_pure_outside_cand = false;
        let mut has_divu_remu = false;
        let uses_gc = ir.uses_gc;
        for &b in body {
            for inst in &ir.blocks[b as usize].insts {
                match inst.op {
                    Op::ArrayLen(_)
                    | Op::StructGet { .. }
                    | Op::RefGetDesc { .. }
                    | Op::ArrayGet { .. }
                        if uses_gc =>
                    {
                        has_gc_hoist_candidate = true;
                    }
                    Op::Load { addr, .. } => {
                        let raw_db = def_block[addr.0 as usize];
                        if raw_db != u32::MAX {
                            let db = raw_db & !DEF_CONST_FLAG;
                            if !body_set.contains(&db) {
                                has_mem0_ext_load = true;
                            } else if (raw_db & DEF_CONST_FLAG) != 0 {
                                has_mem0_const_load = true;
                            }
                        }
                    }
                    Op::LoadMem { mem, addr, .. } => {
                        let raw_db = def_block[addr.0 as usize];
                        if raw_db != u32::MAX {
                            let db = raw_db & !DEF_CONST_FLAG;
                            let ext = !body_set.contains(&db);
                            let cst = !ext && (raw_db & DEF_CONST_FLAG) != 0;
                            if mem == 0 {
                                has_mem0_ext_load |= ext;
                                has_mem0_const_load |= cst;
                            } else {
                                has_extra_ext_load |= ext;
                                has_extra_const_load |= cst;
                            }
                        }
                    }
                    Op::GlobalGet(_) => {
                        has_global_get_cand = true;
                    }
                    Op::MemSize => {
                        has_mem_size_cand = true;
                    }
                    Op::I32Bin(IntBinOp::DivU | IntBinOp::RemU, _, _) => {
                        has_divu_remu = true;
                    }
                    Op::Store { .. }
                    | Op::StoreScaled { .. }
                    | Op::MemCopy { .. }
                    | Op::MemFill { .. }
                    | Op::MemCopyConst { .. }
                    | Op::MemFillConst { .. }
                    | Op::MemByteBlur3Div { .. }
                    | Op::F64AxpyLoop { .. }
                    | Op::VecElemLoop { .. }
                    | Op::SimdOuterLoop { .. } => {
                        loop_writes_mem0 = true;
                    }
                    Op::MemGrow(_) => {
                        loop_writes_mem0 = true;
                        if any_mem_can_grow {
                            loop_grows_mem = true;
                        }
                    }
                    Op::MemGrowIdx { mem, .. } => {
                        if mem == 0 {
                            loop_writes_mem0 = true;
                        } else if mem <= 64 {
                            loop_writes_extra_mask |= 1u64 << (mem - 1);
                        } else {
                            loop_writes_all_mems = true;
                        }
                        if any_mem_can_grow {
                            loop_grows_mem = true;
                        }
                    }
                    Op::StoreMem { mem, .. }
                    | Op::MemFillIdx { mem, .. }
                    | Op::MemInit { mem, .. }
                    | Op::MemCopyIdx { dst_mem: mem, .. } => {
                        if mem == 0 {
                            loop_writes_mem0 = true;
                        } else if mem <= 64 {
                            loop_writes_extra_mask |= 1u64 << (mem - 1);
                        } else {
                            loop_writes_all_mems = true;
                        }
                    }
                    Op::AtomicFence
                    | Op::AtomicLoad { .. }
                    | Op::AtomicStore { .. }
                    | Op::AtomicRmw { .. }
                    | Op::AtomicCmpxchg { .. }
                    | Op::AtomicWait { .. }
                    | Op::AtomicNotify { .. } => {
                        loop_writes_all_mems = true;
                    }
                    Op::GlobalSet(g, _) => {
                        let gi = g as usize;
                        if (gi >> 6) < loop_written_globals.len() {
                            loop_written_globals[gi >> 6] |= 1u64 << (gi & 63);
                        }
                    }
                    Op::CallIndirect { .. }
                    | Op::ContNew { .. }
                    | Op::ContBind { .. }
                    | Op::ContSuspend { .. }
                    | Op::ContSwitch { .. }
                    | Op::ContResume { .. } => {
                        if any_mem_can_grow {
                            loop_grows_mem = true;
                        }
                        loop_writes_all_globals = true;
                        loop_writes_all_mems = true;
                    }
                    Op::Call { func, .. } => {
                        let f = func as usize;
                        if effects.writes_mem[f] || effects.grows_mem[f] {
                            loop_writes_all_mems = true;
                        }
                        if effects.grows_mem[f] {
                            loop_grows_mem = true;
                        }
                        if effects.writes_all_globals[f] {
                            loop_writes_all_globals = true;
                        } else {
                            for (dst, &src) in loop_written_globals
                                .iter_mut()
                                .zip(effects.written_globals_slice(f).iter())
                            {
                                *dst |= src;
                            }
                        }
                    }
                    ref op => {
                        if !has_pure_outside_cand && inst.res.is_some() && is_pure_licm_op(op) {
                            let mut all_out = true;
                            op.for_each_use(&ir.val_pool, |u| {
                                let raw_db = def_block[u.0 as usize];
                                if raw_db == u32::MAX
                                    || body_set.contains(&(raw_db & !DEF_CONST_FLAG))
                                {
                                    all_out = false;
                                }
                            });
                            if all_out {
                                has_pure_outside_cand = true;
                            }
                        }
                    }
                }
            }
            match ir.blocks[b as usize].term {
                Term::CallIndirectCatch { .. } => {
                    if any_mem_can_grow {
                        loop_grows_mem = true;
                    }
                    loop_writes_all_globals = true;
                    loop_writes_all_mems = true;
                }
                Term::CallCatch { func, .. } => {
                    let f = func as usize;
                    if effects.writes_mem[f] || effects.grows_mem[f] {
                        loop_writes_all_mems = true;
                    }
                    if effects.grows_mem[f] {
                        loop_grows_mem = true;
                    }
                    if effects.writes_all_globals[f] {
                        loop_writes_all_globals = true;
                    } else {
                        for (dst, &src) in loop_written_globals
                            .iter_mut()
                            .zip(effects.written_globals_slice(f).iter())
                        {
                            *dst |= src;
                        }
                    }
                }
                _ => {}
            }
        }

        let hdr_has_params = !ir.blocks[hdr as usize].params.is_empty();
        let collect_nonnull = uses_gc && has_gc_hoist_candidate;
        let mem0_ro = hdr_has_params && !loop_writes_mem0 && !loop_writes_all_mems;
        let extra_ro = !module.extra_memories.is_empty()
            && (!loop_writes_all_mems || module.extra_memories.iter().any(|em| em.host_ro));
        let has_ext_load_cand = (has_mem0_ext_load && mem0_ro) || (has_extra_ext_load && extra_ro);
        let has_const_load_cand =
            (has_mem0_const_load && mem0_ro) || (has_extra_const_load && extra_ro);
        let has_load_hoist_candidate = has_ext_load_cand || has_const_load_cand;
        let any_hoist_cand = has_pure_outside_cand
            || (has_global_get_cand && !loop_writes_all_globals)
            || (has_mem_size_cand && !loop_grows_mem)
            || has_load_hoist_candidate
            || collect_nonnull;
        if !any_hoist_cand {
            if allow_guarded_preheader && has_divu_remu {
                guarded_candidates.push((hdr, pre, body, body_set));
            }
            continue;
        }
        if collect_nonnull {
            known_nonnull_at_pre.clear();
            fixed_arr_lens.clear();
            arr_len_to_arr.clear();
            arr_min_len_at_pre.clear();
            checked_arr_elem_at_pre.clear();
        }
        checked_end_at_pre.clear();
        if (collect_nonnull || has_load_hoist_candidate) && !consts_populated {
            consts_populated = true;
            for bb in &ir.blocks {
                for inst in &bb.insts {
                    if let Some(r) = inst.res {
                        match inst.op {
                            Op::ConstI32(c) => {
                                const_i32_vals.insert(r, u64::from(c as u32));
                            }
                            Op::ConstI64(c) => {
                                const_i64_vals.insert(r, c as u64);
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        if collect_nonnull || has_ext_load_cand {
            if collect_nonnull && let Some(fty) = module.func_type(ir.func_index) {
                for (&pv, &vt) in ir.params.iter().zip(fty.params.iter()) {
                    if matches!(vt, wtime_types::ValType::Ref(rt) if !rt.nullable) {
                        known_nonnull_at_pre.insert(pv);
                    }
                }
            }
            dom_chain.clear();
            let mut cur = pre;
            loop {
                dom_chain.push(cur);
                let p = dom.idom[cur as usize];
                if p == u32::MAX || p == cur {
                    break;
                }
                cur = p;
            }
            dom_chain.reverse();
            for (ci, &blk) in dom_chain.iter().enumerate() {
                // Propagate dominating non-null branch predicates & single-predecessor edge params
                // along the unique `prev -> blk` dominator edge.
                if collect_nonnull
                    && ci > 0
                    && dom.preds(blk).len() == 1
                    && dom.preds(blk)[0] == dom_chain[ci - 1]
                {
                    let prev = dom_chain[ci - 1];
                    match ir.blocks[prev as usize].term {
                        Term::CmpBranch {
                            kind,
                            a,
                            b,
                            then_bb,
                            then_args,
                            else_bb,
                            else_args,
                        } if then_bb.0 != else_bb.0 && (then_bb.0 == blk || else_bb.0 == blk) => {
                            let taking_then = then_bb.0 == blk;
                            let mut record_len_min = |len_v: Val, lb: u64| {
                                if let Some(&arr_v) = arr_len_to_arr.get(&len_v) {
                                    arr_min_len_at_pre
                                        .entry(arr_v)
                                        .and_modify(|e| *e = (*e).max(lb))
                                        .or_insert(lb);
                                }
                            };
                            match kind {
                                CmpBranchKind::I64Imm(CmpOp::Ne, 0) if taking_then => {
                                    known_nonnull_at_pre.insert(a);
                                }
                                CmpBranchKind::I64Imm(CmpOp::Eq, 0) if !taking_then => {
                                    known_nonnull_at_pre.insert(a);
                                }
                                CmpBranchKind::I32Imm(cop, imm) => {
                                    let eff = if taking_then { cop } else { cop.invert_int() };
                                    let ku = u64::from(imm as u32);
                                    match eff {
                                        CmpOp::GtU => record_len_min(a, ku.saturating_add(1)),
                                        CmpOp::GeU if ku >= 1 => record_len_min(a, ku),
                                        CmpOp::GtS if imm >= 0 => {
                                            record_len_min(a, ku.saturating_add(1));
                                        }
                                        CmpOp::GeS if imm >= 1 => record_len_min(a, ku),
                                        _ => {}
                                    }
                                    if imm == 0 && matches!(cop, CmpOp::Ne | CmpOp::Eq) {
                                        let is_nz = (cop == CmpOp::Ne) == taking_then;
                                        if let Some(def_inst) = ir.blocks[prev as usize]
                                            .insts
                                            .iter()
                                            .rev()
                                            .find(|ins| ins.res == Some(a))
                                        {
                                            match def_inst.op {
                                                Op::I64Eqz(v) if !is_nz => {
                                                    known_nonnull_at_pre.insert(v);
                                                }
                                                Op::RefTest {
                                                    val,
                                                    nullable: false,
                                                    ..
                                                }
                                                | Op::RefTestDescEq {
                                                    val,
                                                    nullable: false,
                                                    ..
                                                } if is_nz => {
                                                    known_nonnull_at_pre.insert(val);
                                                }
                                                _ => {}
                                            }
                                        }
                                    }
                                }
                                CmpBranchKind::I32(cop) => {
                                    let eff = if taking_then { cop } else { cop.invert_int() };
                                    if let Some(&kb) = const_i32_vals.get(&b) {
                                        match eff {
                                            CmpOp::GtU => record_len_min(a, kb.saturating_add(1)),
                                            CmpOp::GeU if kb >= 1 => record_len_min(a, kb),
                                            CmpOp::GtS if (kb as u32 as i32) >= 0 => {
                                                record_len_min(a, kb.saturating_add(1));
                                            }
                                            CmpOp::GeS if (kb as u32 as i32) >= 1 => {
                                                record_len_min(a, kb);
                                            }
                                            _ => {}
                                        }
                                    } else if let Some(&ka) = const_i32_vals.get(&a) {
                                        let swapped = eff.swap();
                                        match swapped {
                                            CmpOp::GtU => record_len_min(b, ka.saturating_add(1)),
                                            CmpOp::GeU if ka >= 1 => record_len_min(b, ka),
                                            CmpOp::GtS if (ka as u32 as i32) >= 0 => {
                                                record_len_min(b, ka.saturating_add(1));
                                            }
                                            CmpOp::GeS if (ka as u32 as i32) >= 1 => {
                                                record_len_min(b, ka);
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                _ => {}
                            }
                            let edge_args = if taking_then { then_args } else { else_args };
                            for (&bp, &ba) in ir.blocks[blk as usize]
                                .params
                                .iter()
                                .zip(ir.pool_slice(edge_args))
                            {
                                if known_nonnull_at_pre.contains(&ba) {
                                    known_nonnull_at_pre.insert(bp);
                                }
                            }
                        }
                        Term::BranchIf {
                            cond,
                            then_bb,
                            then_args,
                            else_bb,
                            else_args,
                        } if then_bb.0 != else_bb.0 && (then_bb.0 == blk || else_bb.0 == blk) => {
                            let taking_then = then_bb.0 == blk;
                            if let Some(def_inst) = ir.blocks[prev as usize]
                                .insts
                                .iter()
                                .rev()
                                .find(|ins| ins.res == Some(cond))
                            {
                                match def_inst.op {
                                    Op::I64Eqz(a) if !taking_then => {
                                        known_nonnull_at_pre.insert(a);
                                    }
                                    Op::I64CmpImm(CmpOp::Eq, a, 0) if !taking_then => {
                                        known_nonnull_at_pre.insert(a);
                                    }
                                    Op::I64CmpImm(CmpOp::Ne, a, 0) if taking_then => {
                                        known_nonnull_at_pre.insert(a);
                                    }
                                    Op::RefTest {
                                        val,
                                        nullable: false,
                                        ..
                                    }
                                    | Op::RefTestDescEq {
                                        val,
                                        nullable: false,
                                        ..
                                    } if taking_then => {
                                        known_nonnull_at_pre.insert(val);
                                    }
                                    _ => {}
                                }
                            }
                            let edge_args = if taking_then { then_args } else { else_args };
                            for (&bp, &ba) in ir.blocks[blk as usize]
                                .params
                                .iter()
                                .zip(ir.pool_slice(edge_args))
                            {
                                if known_nonnull_at_pre.contains(&ba) {
                                    known_nonnull_at_pre.insert(bp);
                                }
                            }
                        }
                        Term::Jump { target, args } if target.0 == blk => {
                            for (&bp, &ba) in ir.blocks[blk as usize]
                                .params
                                .iter()
                                .zip(ir.pool_slice(args))
                            {
                                if known_nonnull_at_pre.contains(&ba) {
                                    known_nonnull_at_pre.insert(bp);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                for ins in &ir.blocks[blk as usize].insts {
                    if collect_nonnull {
                        if let Some(r) = ins.res {
                            match ins.op {
                                Op::StructNew { .. }
                                | Op::StructNewDefault(_)
                                | Op::StructNewDesc { .. }
                                | Op::StructNewDefaultDesc { .. }
                                | Op::RefGetDesc { .. }
                                | Op::ArrayNew { .. }
                                | Op::ArrayNewDefault { .. }
                                | Op::ArrayNewData { .. }
                                | Op::ArrayNewElem { .. }
                                | Op::RefI31(_)
                                | Op::GcConstI31(_)
                                | Op::RefCast {
                                    nullable: false, ..
                                }
                                | Op::RefCastDescEq {
                                    nullable: false, ..
                                } => {
                                    known_nonnull_at_pre.insert(r);
                                }
                                Op::ArrayNewFixed { elems, .. } => {
                                    known_nonnull_at_pre.insert(r);
                                    fixed_arr_lens.insert(r, elems.len);
                                }
                                Op::ArrayLen(arr) => {
                                    arr_len_to_arr.insert(r, arr);
                                }
                                Op::StructGet { ty, field, .. } => {
                                    if let crate::x64::module::GcCompositeInfo::Struct {
                                        ref fields,
                                        ..
                                    } = module.gc_type(ty).composite
                                        && fields.get(field as usize).is_some_and(|sf| sf.non_null)
                                    {
                                        known_nonnull_at_pre.insert(r);
                                    }
                                }
                                Op::ArrayGet { ty, .. } => {
                                    if matches!(
                                        module.gc_type(ty).composite,
                                        crate::x64::module::GcCompositeInfo::Array {
                                            elem_non_null: true,
                                            ..
                                        }
                                    ) {
                                        known_nonnull_at_pre.insert(r);
                                    }
                                }
                                Op::Copy(a) if known_nonnull_at_pre.contains(&a) => {
                                    known_nonnull_at_pre.insert(r);
                                }
                                _ => {}
                            }
                        }
                        match ins.op {
                            Op::ArrayGet { arr, idx, .. } | Op::ArraySet { arr, idx, .. } => {
                                known_nonnull_at_pre.insert(arr);
                                checked_arr_elem_at_pre.insert((arr, idx));
                            }
                            Op::StructGet { obj, .. }
                            | Op::StructSet { obj, .. }
                            | Op::StructNewDesc { desc: obj, .. }
                            | Op::StructNewDefaultDesc { desc: obj, .. }
                            | Op::RefGetDesc { obj, .. }
                            | Op::RefTestDescEq { desc: obj, .. }
                            | Op::ArrayLen(obj)
                            | Op::ArrayFill { arr: obj, .. }
                            | Op::ArrayInitData { arr: obj, .. }
                            | Op::ArrayInitElem { arr: obj, .. }
                            | Op::I31GetS(obj)
                            | Op::I31GetU(obj)
                            | Op::RefCast {
                                val: obj,
                                nullable: false,
                                ..
                            } => {
                                known_nonnull_at_pre.insert(obj);
                            }
                            Op::ArrayCopy { dst, src, .. } => {
                                known_nonnull_at_pre.insert(dst);
                                known_nonnull_at_pre.insert(src);
                            }
                            Op::RefCastDescEq {
                                val,
                                desc,
                                nullable,
                                ..
                            } => {
                                known_nonnull_at_pre.insert(desc);
                                if !nullable {
                                    known_nonnull_at_pre.insert(val);
                                }
                            }
                            _ => {}
                        }
                    }
                    if has_ext_load_cand {
                        let mut record_bound = |mem: u32, addr: Val, end_off: u64| {
                            checked_end_at_pre
                                .entry((mem, addr))
                                .and_modify(|e| *e = (*e).max(end_off))
                                .or_insert(end_off);
                        };
                        match ins.op {
                            Op::BoundsCheck { addr, end_off, .. } => {
                                record_bound(0, addr, end_off);
                            }
                            Op::Load {
                                kind,
                                addr,
                                offset,
                                checked: false,
                            } => {
                                if let Some(end) = offset.checked_add(kind.bytes()) {
                                    record_bound(0, addr, end);
                                }
                            }
                            Op::Store {
                                kind,
                                addr,
                                offset,
                                checked: false,
                                ..
                            } => {
                                if let Some(end) = offset.checked_add(kind.bytes()) {
                                    record_bound(0, addr, end);
                                }
                            }
                            Op::LoadMem {
                                mem,
                                kind,
                                addr,
                                offset,
                                ..
                            } => {
                                if let Some(end) = offset.checked_add(kind.bytes()) {
                                    record_bound(mem, addr, end);
                                }
                            }
                            Op::StoreMem {
                                mem,
                                kind,
                                addr,
                                offset,
                                ..
                            } => {
                                if let Some(end) = offset.checked_add(kind.bytes()) {
                                    record_bound(mem, addr, end);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }

        let load_safe_at_pre = |mem: u32, addr: Val, offset: u64, width: u64| -> bool {
            let Some(req_end) = offset.checked_add(width) else {
                return false;
            };
            if checked_end_at_pre
                .get(&(mem, addr))
                .is_some_and(|&checked_end| checked_end >= req_end)
            {
                return true;
            }
            let (is64, min_bytes) = if mem == 0 {
                (module.memory64, mem0_min_bytes)
            } else if let Some(em) = module.extra_memories.get((mem - 1) as usize) {
                (
                    em.memory64,
                    em.min_pages.saturating_mul(1u64 << em.page_size_log2),
                )
            } else {
                return false;
            };
            let const_base = if is64 {
                const_i64_vals.get(&addr).copied()
            } else {
                const_i32_vals.get(&addr).copied()
            };
            const_base.is_some_and(|base| {
                base.checked_add(req_end)
                    .is_some_and(|total| total <= min_bytes)
            })
        };

        // Iteratively hoist loop-invariant non-trapping instructions to `pre`
        // (pressure-adaptive cap: up to 24 when header register pressure is low, else 12).
        let max_hoist = if ir.blocks[hdr as usize].params.len() <= LICM_LOW_PRESSURE_HDR_PARAMS {
            LICM_MAX_HOIST_PER_LOOP_LOW_PRESSURE
        } else {
            LICM_MAX_HOIST_PER_LOOP
        };
        if !hoisted_pre_const_i32.is_empty() {
            hoisted_pre_const_i32.clear();
        }
        if !hoisted_pre_const_i64.is_empty() {
            hoisted_pre_const_i64.clear();
        }
        let mut hoisted_count = 0usize;
        let mut progress = true;
        while progress && hoisted_count < max_hoist {
            progress = false;
            for &b in body {
                let mut i = 0;
                while i < ir.blocks[b as usize].insts.len() && hoisted_count < max_hoist {
                    let inst = ir.blocks[b as usize].insts[i];
                    let can_hoist = match inst.op {
                        Op::GlobalGet(g) => {
                            let gi = g as usize;
                            let written = (gi >> 6) < loop_written_globals.len()
                                && (loop_written_globals[gi >> 6] & (1u64 << (gi & 63))) != 0;
                            module.pinned_global != Some(g)
                                && module.pinned_global_2 != Some(g)
                                && !loop_writes_all_globals
                                && !written
                        }
                        Op::MemSize => !loop_grows_mem,
                        Op::Load {
                            kind, addr, offset, ..
                        } => {
                            // Never hoist loads out of stateless memory-polling spin loops
                            // (`hdr.params.is_empty()`, e.g. signal-handler stop-word waits).
                            hdr_has_params
                                && !module.memory_shared
                                && !loop_writes_all_mems
                                && !loop_writes_mem0
                                && load_safe_at_pre(0, addr, offset, kind.bytes())
                        }
                        Op::LoadMem {
                            mem,
                            kind,
                            addr,
                            offset,
                            ..
                        } => {
                            let is_host_ro = mem != 0
                                && module
                                    .extra_memories
                                    .get((mem - 1) as usize)
                                    .is_some_and(|em| em.host_ro);
                            let unmodified = is_host_ro
                                || (hdr_has_params
                                    && !loop_writes_all_mems
                                    && if mem == 0 {
                                        !loop_writes_mem0
                                    } else if mem <= 64 {
                                        (loop_writes_extra_mask & (1u64 << (mem - 1))) == 0
                                    } else {
                                        false
                                    });
                            !module.mem_is_shared(mem)
                                && unmodified
                                && load_safe_at_pre(mem, addr, offset, kind.bytes())
                        }
                        Op::ArrayLen(arr) => known_nonnull_at_pre.contains(&arr),
                        Op::RefGetDesc { obj, .. } => known_nonnull_at_pre.contains(&obj),
                        Op::StructGet { ty, field, obj, .. } => {
                            known_nonnull_at_pre.contains(&obj)
                                && matches!(
                                    &module.gc_type(ty).composite,
                                    crate::x64::module::GcCompositeInfo::Struct { fields, .. }
                                    if fields.get(field as usize).is_some_and(|sf| !sf.mutable)
                                )
                        }
                        Op::ArrayGet {
                            ty,
                            arr,
                            idx,
                            checked,
                            ..
                        } => {
                            known_nonnull_at_pre.contains(&arr)
                                && matches!(
                                    module.gc_type(ty).composite,
                                    crate::x64::module::GcCompositeInfo::Array {
                                        mutable: false,
                                        ..
                                    }
                                )
                                && ((b == hdr && checked)
                                    || checked_arr_elem_at_pre.contains(&(arr, idx))
                                    || arr_min_len_at_pre.get(&arr).is_some_and(|&min_len| {
                                        const_i32_vals.get(&idx).is_some_and(|&c| c < min_len)
                                    })
                                    || fixed_arr_lens.get(&arr).is_some_and(|&len| {
                                        const_i32_vals
                                            .get(&idx)
                                            .is_some_and(|&c| c < u64::from(len))
                                    }))
                        }
                        ref op => is_pure_licm_op(op),
                    };
                    if can_hoist && let Some(res) = inst.res {
                        let mut all_outside = true;
                        inst.op.for_each_use(&ir.val_pool, |u| {
                            let raw_db = def_block[u.0 as usize];
                            if raw_db == u32::MAX {
                                all_outside = false;
                            } else {
                                let db = raw_db & !DEF_CONST_FLAG;
                                if body_set.contains(&db) || !dom.dominates(db, pre) {
                                    all_outside = false;
                                }
                            }
                        });
                        if all_outside {
                            let removed = ir.blocks[b as usize].insts.remove(i);
                            if collect_nonnull {
                                match removed.op {
                                    Op::RefGetDesc { .. } => {
                                        known_nonnull_at_pre.insert(res);
                                    }
                                    Op::StructGet { ty, field, .. } => {
                                        if let crate::x64::module::GcCompositeInfo::Struct {
                                            ref fields,
                                            ..
                                        } = module.gc_type(ty).composite
                                            && fields
                                                .get(field as usize)
                                                .is_some_and(|sf| sf.non_null)
                                        {
                                            known_nonnull_at_pre.insert(res);
                                        }
                                    }
                                    Op::ArrayGet { ty, .. } => {
                                        if matches!(
                                            module.gc_type(ty).composite,
                                            crate::x64::module::GcCompositeInfo::Array {
                                                elem_non_null: true,
                                                ..
                                            }
                                        ) {
                                            known_nonnull_at_pre.insert(res);
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            ir.blocks[pre as usize].insts.push(removed);
                            def_block[res.0 as usize] =
                                pre | (def_block[res.0 as usize] & DEF_CONST_FLAG);
                            hoisted_count += 1;
                            progress = true;
                            continue;
                        }
                        // A read-only `Load`/`LoadMem` at a constant address (`ConstI32`/`ConstI64`
                        // materialized inside the loop) can still hoist safely by cloning the
                        // address constant into `pre` (cached per value).
                        if matches!(inst.op, Op::Load { .. } | Op::LoadMem { .. })
                            && ir.val_tys.len() < MAX_IR_VALS_PER_FN
                        {
                            let old_addr = match inst.op {
                                Op::Load { addr, .. } | Op::LoadMem { addr, .. } => addr,
                                _ => unreachable!(),
                            };
                            let new_addr = match ir.val_tys[old_addr.0 as usize] {
                                Ty::I32 => const_i32_vals.get(&old_addr).copied().map(|c| {
                                    let imm = c as u32 as i32;
                                    *hoisted_pre_const_i32.entry(imm).or_insert_with(|| {
                                        let cv = ir.push_val(Ty::I32);
                                        def_block.push(pre | DEF_CONST_FLAG);
                                        ir.blocks[pre as usize].insts.push(Inst {
                                            res: Some(cv),
                                            op: Op::ConstI32(imm),
                                        });
                                        cv
                                    })
                                }),
                                Ty::I64 => const_i64_vals.get(&old_addr).copied().map(|c| {
                                    let imm = c as i64;
                                    *hoisted_pre_const_i64.entry(imm).or_insert_with(|| {
                                        let cv = ir.push_val(Ty::I64);
                                        def_block.push(pre | DEF_CONST_FLAG);
                                        ir.blocks[pre as usize].insts.push(Inst {
                                            res: Some(cv),
                                            op: Op::ConstI64(imm),
                                        });
                                        cv
                                    })
                                }),
                                _ => None,
                            };
                            if let Some(new_addr) = new_addr {
                                let mut removed = ir.blocks[b as usize].insts.remove(i);
                                match &mut removed.op {
                                    Op::Load { addr, .. } | Op::LoadMem { addr, .. } => {
                                        *addr = new_addr;
                                    }
                                    _ => unreachable!(),
                                }
                                ir.blocks[pre as usize].insts.push(removed);
                                def_block[res.0 as usize] = pre;
                                hoisted_count += 1;
                                progress = true;
                                continue;
                            }
                        }
                        // Similarly, a provably safe immutable `ArrayGet` whose array is loop-invariant
                        // and whose index is a loop-local `ConstI32` can hoist by cloning the constant
                        // index into `pre` (cached per value).
                        if let Op::ArrayGet { ty, arr, idx, .. } = inst.op
                            && ir.val_tys.len() < MAX_IR_VALS_PER_FN
                        {
                            let raw_arr_db = def_block[arr.0 as usize];
                            let arr_db = raw_arr_db & !DEF_CONST_FLAG;
                            if raw_arr_db != u32::MAX
                                && !body_set.contains(&arr_db)
                                && dom.dominates(arr_db, pre)
                                && let Some(&c) = const_i32_vals.get(&idx)
                            {
                                let imm = c as u32 as i32;
                                let new_idx =
                                    *hoisted_pre_const_i32.entry(imm).or_insert_with(|| {
                                        let cv = ir.push_val(Ty::I32);
                                        def_block.push(pre | DEF_CONST_FLAG);
                                        ir.blocks[pre as usize].insts.push(Inst {
                                            res: Some(cv),
                                            op: Op::ConstI32(imm),
                                        });
                                        cv
                                    });
                                let mut removed = ir.blocks[b as usize].insts.remove(i);
                                if let Op::ArrayGet {
                                    idx: ref mut ix, ..
                                } = removed.op
                                {
                                    *ix = new_idx;
                                }
                                if collect_nonnull
                                    && matches!(
                                        module.gc_type(ty).composite,
                                        crate::x64::module::GcCompositeInfo::Array {
                                            elem_non_null: true,
                                            ..
                                        }
                                    )
                                {
                                    known_nonnull_at_pre.insert(res);
                                }
                                ir.blocks[pre as usize].insts.push(removed);
                                def_block[res.0 as usize] = pre;
                                hoisted_count += 1;
                                progress = true;
                                continue;
                            }
                        }
                    }
                    i += 1;
                }
            }
        }
        if allow_guarded_preheader && has_divu_remu {
            guarded_candidates.push((hdr, pre, body, body_set));
        }
        for (&imm, &cv) in &hoisted_pre_const_i32 {
            const_i32_vals.insert(cv, u64::from(imm as u32));
        }
        for (&imm, &cv) in &hoisted_pre_const_i64 {
            const_i64_vals.insert(cv, imm as u64);
        }
    }

    // Second pass: guarded preheader hoisting for loop-invariant unsigned `DivU`/`RemU` when
    // an empty loop header proves `divisor != 0` on loop entry (e.g. `i <u n` implies `n >= 1`).
    // Tracks touched blocks so nested/adjacent loops never rewrite an already-rewritten block.
    let mut created_guard = false;
    let mut touched_blocks: HashSet<u32> = fx_set();
    let mut guard_steps: usize = 0;
    for (gi, (hdr, pre, body, body_set)) in guarded_candidates.into_iter().enumerate() {
        if let Some(bg) = budget
            && (gi & 7) == 0
        {
            bg.check_deadline()?;
        }
        if touched_blocks.contains(&hdr) || touched_blocks.contains(&pre) {
            continue;
        }
        if ir.blocks.len() + 1 > MAX_BLOCKS_PER_FN {
            break;
        }
        if !ir.blocks[hdr as usize].insts.is_empty() {
            continue;
        }
        let Term::Jump {
            target: pre_tgt,
            args: entry_args,
        } = ir.blocks[pre as usize].term
        else {
            continue;
        };
        if pre_tgt.0 != hdr {
            continue;
        }
        let Term::CmpBranch {
            kind: CmpBranchKind::I32(cop),
            a,
            b,
            then_bb,
            then_args,
            else_bb,
            else_args,
        } = ir.blocks[hdr as usize].term
        else {
            continue;
        };
        let then_in = body_set.contains(&then_bb.0);
        let else_in = body_set.contains(&else_bb.0);
        if then_in == else_in {
            continue;
        }
        // Determine which operand is proven strictly > 0 (`!= 0`) when entering the loop body.
        let body_on_then = then_in;
        let (exit_bb, exit_args) = if body_on_then {
            (else_bb, else_args)
        } else {
            (then_bb, then_args)
        };
        if touched_blocks.contains(&exit_bb.0) {
            continue;
        }
        let _ = (then_args, else_args);
        let eff_cop = if body_on_then { cop } else { cop.invert_int() };
        let nz_val = match eff_cop {
            CmpOp::LtU => b, // `a <u b` => `b >= 1`
            CmpOp::GtU => a, // `a >u b` => `a >= 1`
            _ => continue,
        };
        let raw_nz_db = def_block[nz_val.0 as usize];
        let nz_db = raw_nz_db & !DEF_CONST_FLAG;
        if raw_nz_db == u32::MAX || body_set.contains(&nz_db) || !dom.dominates(nz_db, pre) {
            continue;
        }
        // Check that `a`, `b`, and every arg in `exit_args` can be mapped cleanly at `pre`
        // (either a header param -> `entry_args[k]`, or already dominating `pre`).
        let hdr_params = &ir.blocks[hdr as usize].params;
        let entry_slice = ir.pool_slice(entry_args);
        if hdr_params.len() != entry_slice.len() {
            continue;
        }
        let map_at_pre = |v: Val| -> Option<Val> {
            if let Some(pos) = hdr_params.iter().position(|&p| p == v) {
                return Some(entry_slice[pos]);
            }
            let raw_db = def_block[v.0 as usize];
            let db = raw_db & !DEF_CONST_FLAG;
            if raw_db != u32::MAX && !body_set.contains(&db) && dom.dominates(db, pre) {
                Some(v)
            } else {
                None
            }
        };
        let (Some(a_pre), Some(b_pre)) = (map_at_pre(a), map_at_pre(b)) else {
            continue;
        };
        let mut exit_args_pre = Vec::with_capacity(exit_args.len as usize);
        let mut exit_ok = true;
        for &ev in ir.pool_slice(exit_args) {
            if let Some(mv) = map_at_pre(ev) {
                exit_args_pre.push(mv);
            } else {
                exit_ok = false;
                break;
            }
        }
        if !exit_ok {
            continue;
        }

        // Scan body for loop-invariant unsigned `DivU`/`RemU` with divisor == `nz_val` (100% trap-free
        // inside `guarded_pre` because `nz_val >= 1` is proven by the entry guard!).
        let mut to_hoist: Vec<(u32, usize)> = Vec::new();
        for &bb_id in body {
            guard_steps += 1;
            if let Some(bg) = budget
                && guard_steps >= 4096
            {
                guard_steps = 0;
                bg.check_deadline()?;
            }
            for (ii, inst) in ir.blocks[bb_id as usize].insts.iter().enumerate() {
                if to_hoist.len() >= 8 {
                    break;
                }
                guard_steps += 1;
                if let Some(bg) = budget
                    && guard_steps >= 4096
                {
                    guard_steps = 0;
                    bg.check_deadline()?;
                }
                if let Op::I32Bin(IntBinOp::DivU | IntBinOp::RemU, num, div) = inst.op
                    && div == nz_val
                    && inst.res.is_some()
                {
                    let raw_ndb = def_block[num.0 as usize];
                    let ndb = raw_ndb & !DEF_CONST_FLAG;
                    if raw_ndb != u32::MAX && !body_set.contains(&ndb) && dom.dominates(ndb, pre) {
                        to_hoist.push((bb_id, ii));
                    } else if raw_ndb != u32::MAX
                        && (raw_ndb & DEF_CONST_FLAG) != 0
                        && body_set.contains(&ndb)
                        && let Some(num_ii) = ir.blocks[ndb as usize].insts.iter().position(|ins| {
                            ins.res == Some(num) && matches!(ins.op, Op::ConstI32(_))
                        })
                    {
                        let key = (ndb, num_ii);
                        if !to_hoist.contains(&key) {
                            to_hoist.push(key);
                        }
                        to_hoist.push((bb_id, ii));
                    }
                }
            }
        }
        if to_hoist.is_empty() {
            continue;
        }

        // Adding the bypass edge `pre -> exit_bb` removes `hdr` as a dominator of `exit_bb`
        // (and blocks dominated by `exit_bb`). Verify whether any block outside `body_set`
        // directly uses a value defined inside `body_set`:
        // - If none do, adding `pre -> exit_bb` preserves SSA dominance unconditionally.
        // - If only `hdr.params` escape, `exit_bb`'s sole predecessor is `hdr`, and every
        //   outside use lies in `exit_bb`'s dominator subtree, promote those escaping `hdr.params`
        //   into fresh `exit_bb` block params and rewrite the outside uses.
        // - Otherwise, skip guarded hoisting for this loop.
        let exit_sole_hdr_pred = exit_bb.0 != 0
            && (exit_bb.0 as usize) < dom.rpo_pos.len()
            && dom.preds(exit_bb.0).len() == 1
            && dom.preds(exit_bb.0)[0] == hdr;
        let mut promoted_hdr_params: Vec<Val> = Vec::new();
        let mut rewrite_blocks: Vec<usize> = Vec::new();
        let mut outside_ok = true;
        for b_idx in 0..ir.blocks.len() {
            guard_steps += 1;
            if let Some(bg) = budget
                && guard_steps >= 4096
            {
                guard_steps = 0;
                bg.check_deadline()?;
            }
            if body_set.contains(&(b_idx as u32)) {
                continue;
            }
            let mut block_uses_body = false;
            let check_one = |v: Val,
                             outside_ok: &mut bool,
                             block_uses_body: &mut bool,
                             promoted: &mut Vec<Val>| {
                if !*outside_ok {
                    return;
                }
                let raw_db = def_block[v.0 as usize];
                let db = raw_db & !DEF_CONST_FLAG;
                if raw_db != u32::MAX && body_set.contains(&db) {
                    if !exit_sole_hdr_pred
                        || !dom.dominates(exit_bb.0, b_idx as u32)
                        || !hdr_params.contains(&v)
                        || map_at_pre(v).is_none()
                    {
                        *outside_ok = false;
                        return;
                    }
                    *block_uses_body = true;
                    if !promoted.contains(&v) {
                        promoted.push(v);
                    }
                }
            };
            for inst in &ir.blocks[b_idx].insts {
                guard_steps += 1;
                if let Some(bg) = budget
                    && guard_steps >= 4096
                {
                    guard_steps = 0;
                    bg.check_deadline()?;
                }
                inst.op.for_each_use(&ir.val_pool, |v| {
                    check_one(
                        v,
                        &mut outside_ok,
                        &mut block_uses_body,
                        &mut promoted_hdr_params,
                    );
                });
                if !outside_ok {
                    break;
                }
            }
            if outside_ok {
                ir.blocks[b_idx]
                    .term
                    .for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                        check_one(
                            v,
                            &mut outside_ok,
                            &mut block_uses_body,
                            &mut promoted_hdr_params,
                        );
                    });
            }
            if !outside_ok {
                break;
            }
            if block_uses_body {
                rewrite_blocks.push(b_idx);
            }
        }
        if !outside_ok {
            continue;
        }

        // Pre-check all IR caps and push new edge argument slices BEFORE mutating any block.
        let hdr_exit_args_new: Option<ValRange> = if promoted_hdr_params.is_empty() {
            None
        } else {
            let new_len = (exit_args.len as usize) + promoted_hdr_params.len();
            if ir.val_tys.len() + promoted_hdr_params.len() > MAX_IR_VALS_PER_FN
                || ir.val_pool.len() + 2 * new_len > MAX_VAL_POOL_PER_FN
            {
                continue;
            }
            let mut hdr_vec = Vec::with_capacity(new_len);
            hdr_vec.extend_from_slice(ir.pool_slice(exit_args));
            for &hp in &promoted_hdr_params {
                hdr_vec.push(hp);
                exit_args_pre.push(map_at_pre(hp).unwrap());
            }
            let Ok(hr) = ir.push_pool(&hdr_vec) else {
                continue;
            };
            Some(hr)
        };
        let Ok(exit_args_r) = ir.push_pool(&exit_args_pre) else {
            continue;
        };

        if let Some(hr) = hdr_exit_args_new {
            let mut subst: Vec<Val> = (0..ir.val_tys.len() as u32).map(Val).collect();
            for &hp in &promoted_hdr_params {
                let ty = ir.val_tys[hp.0 as usize];
                let np = ir.push_val(ty);
                def_block.push(exit_bb.0);
                ir.blocks[exit_bb.0 as usize].params.push(np);
                subst.push(np);
                subst[hp.0 as usize] = np;
            }
            if let Term::CmpBranch {
                then_args,
                else_args,
                ..
            } = &mut ir.blocks[hdr as usize].term
            {
                if body_on_then {
                    *else_args = hr;
                } else {
                    *then_args = hr;
                }
            }
            let mut pool = std::mem::take(&mut ir.val_pool);
            for b_idx in rewrite_blocks {
                guard_steps += 1;
                if let Some(bg) = budget
                    && guard_steps >= 4096
                {
                    guard_steps = 0;
                    if let Err(e) = bg.check_deadline() {
                        ir.val_pool = pool;
                        return Err(e);
                    }
                }
                for inst in &mut ir.blocks[b_idx].insts {
                    guard_steps += 1;
                    if let Some(bg) = budget
                        && guard_steps >= 4096
                    {
                        guard_steps = 0;
                        if let Err(e) = bg.check_deadline() {
                            ir.val_pool = pool;
                            return Err(e);
                        }
                    }
                    rewrite_op_uses(&mut inst.op, &mut pool, &subst);
                }
                rewrite_term_uses(&mut ir.blocks[b_idx].term, &mut pool, &ir.br_tables, &subst);
            }
            ir.val_pool = pool;
        }

        // Remove in reverse index order per block to keep indices valid, preserving original order.
        let mut hoisted_insts: Vec<Inst> = Vec::with_capacity(to_hoist.len());
        let mut by_block: HashMap<u32, Vec<u32>> = fx_map();
        for &(bb_id, ii) in &to_hoist {
            by_block.entry(bb_id).or_default().push(ii as u32);
        }
        let mut extracted: HashMap<(u32, usize), Inst> = fx_map_cap(to_hoist.len());
        for (bb_id, mut idxs) in by_block {
            crate::x64::sort::sort_u32(&mut idxs);
            for ii in idxs.into_iter().rev() {
                let ii = ii as usize;
                let removed = ir.blocks[bb_id as usize].insts.remove(ii);
                extracted.insert((bb_id, ii), removed);
            }
        }
        for key in &to_hoist {
            if let Some(inst) = extracted.remove(key) {
                hoisted_insts.push(inst);
            }
        }

        let guard_bb = BlockId(ir.blocks.len() as u32);
        for inst in &hoisted_insts {
            if let Some(res) = inst.res {
                def_block[res.0 as usize] = guard_bb.0;
            }
        }
        ir.blocks.push(Block {
            params: Vec::new(),
            insts: hoisted_insts,
            term: Term::Jump {
                target: BlockId(hdr),
                args: entry_args,
            },
            is_loop_header: false,
            preds: 1,
        });
        ir.blocks[pre as usize].term = if body_on_then {
            Term::CmpBranch {
                kind: CmpBranchKind::I32(cop),
                a: a_pre,
                b: b_pre,
                then_bb: guard_bb,
                then_args: ValRange::EMPTY,
                else_bb: exit_bb,
                else_args: exit_args_r,
            }
        } else {
            Term::CmpBranch {
                kind: CmpBranchKind::I32(cop),
                a: a_pre,
                b: b_pre,
                then_bb: exit_bb,
                then_args: exit_args_r,
                else_bb: guard_bb,
                else_args: ValRange::EMPTY,
            }
        };
        ir.blocks[exit_bb.0 as usize].preds = ir.blocks[exit_bb.0 as usize].preds.saturating_add(1);
        touched_blocks.insert(hdr);
        touched_blocks.insert(pre);
        touched_blocks.insert(exit_bb.0);
        created_guard = true;
    }

    Ok(created_guard)
}

/// Exact modular 32-bit IV strength reduction for repeated `AddScaled { is64: false, base, idx,
/// shift, disp }` expressions inside call-free natural loops.
///
/// For any loop-carried `iv` with constant per-iteration step `step` (I32 or I64), loop-invariant
/// `base`, and `shift in 1..=3` (`scale = 1 << shift`), the 32-bit wrapping identity
///   `(base + (iv + c) * scale + disp) mod 2^32 == (p + c * scale + disp) mod 2^32`
/// holds unconditionally for `p_0 = (base + iv_0 * scale) mod 2^32` and `p_{k+1} = p_k + step*scale`,
/// replacing multiple 3-component scaled LEAs (slow LEA on Zen 4) with 0-cost copies / fast 1-cycle
/// `lea disp(p)` displacements and reusing `p + step*scale` as the backedge update when it dominates
/// the latch (e.g. `insertion_sort`'s `xs[j - 1]` / `xs[j]` inner loop).
pub(super) fn strength_reduce_loop_add_scaled(ir: &mut IrFunc, dom: &CfgDom) -> Res<bool> {
    let n_blocks = ir.blocks.len();
    if n_blocks <= 1 || !ir.blocks.iter().any(|b| b.is_loop_header) {
        return Ok(false);
    }
    let has_add_scaled = ir.blocks.iter().any(|bb| {
        bb.insts.iter().any(|ins| {
            matches!(
                ins.op,
                Op::AddScaled {
                    is64: false,
                    shift: 1..=3,
                    ..
                }
            )
        })
    });
    if !has_add_scaled {
        return Ok(false);
    }

    let n_vals = ir.val_tys.len();
    let mut def_block: Vec<u32> = vec![u32::MAX; n_vals];
    let mut def_op: Vec<Option<Op>> = vec![None; n_vals];
    for &p in &ir.params {
        def_block[p.0 as usize] = 0;
    }
    for (bi, bb) in ir.blocks.iter().enumerate() {
        for &p in &bb.params {
            def_block[p.0 as usize] = bi as u32;
        }
        for inst in &bb.insts {
            if let Some(r) = inst.res {
                def_block[r.0 as usize] = bi as u32;
                def_op[r.0 as usize] = Some(inst.op);
            }
            match inst.op {
                Op::Call { rets, .. } | Op::CallIndirect { rets, .. } => {
                    for &rv in ir.pool_slice(rets) {
                        def_block[rv.0 as usize] = bi as u32;
                    }
                }
                _ => {}
            }
        }
    }

    let match_iv_offset = |v: Val, iv: Val, def_op: &[Option<Op>]| -> Option<i32> {
        let u = if let Some(Op::I32WrapI64(inner)) = def_op[v.0 as usize] {
            inner
        } else {
            v
        };
        if u == iv {
            return Some(0);
        }
        match def_op[u.0 as usize] {
            Some(Op::I32BinImm(IntBinOp::Add, x, c)) | Some(Op::I64BinImm(IntBinOp::Add, x, c))
                if x == iv =>
            {
                Some(c)
            }
            Some(Op::I32BinImm(IntBinOp::Sub, x, c)) | Some(Op::I64BinImm(IntBinOp::Sub, x, c))
                if x == iv =>
            {
                c.checked_neg()
            }
            _ => None,
        }
    };

    let edge_arg_for = |ir: &IrFunc, pred: u32, hdr: BlockId, pi: usize| -> Option<Val> {
        match ir.blocks[pred as usize].term {
            Term::Jump { target, args } if target == hdr => ir.pool_slice(args).get(pi).copied(),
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
                if then_bb == hdr && else_bb != hdr {
                    ir.pool_slice(then_args).get(pi).copied()
                } else if else_bb == hdr && then_bb != hdr {
                    ir.pool_slice(else_args).get(pi).copied()
                } else if then_bb == hdr && else_bb == hdr {
                    let ta = ir.pool_slice(then_args).get(pi).copied()?;
                    let ea = ir.pool_slice(else_args).get(pi).copied()?;
                    (ta == ea).then_some(ta)
                } else {
                    None
                }
            }
            _ => None,
        }
    };

    let mut changed = false;
    let mut in_loop = vec![false; n_blocks];
    let mut loop_blocks: Vec<u32> = Vec::new();

    for h in 1..n_blocks {
        if !ir.blocks[h].is_loop_header
            || ir.blocks[h].params.is_empty()
            || ir.blocks[h].params.len() > 10
        {
            continue;
        }
        if ir.val_tys.len() + 32 >= MAX_IR_VALS_PER_FN
            || ir.val_pool.len() + 128 >= MAX_VAL_POOL_PER_FN
        {
            break;
        }
        let h_u32 = h as u32;
        let hdr_id = BlockId(h_u32);
        let preds = dom.preds(h_u32);
        let mut entry_preds: Vec<u32> = Vec::new();
        let mut latch_preds: Vec<u32> = Vec::new();
        let mut unsupported_pred = false;
        for &p in preds {
            if !matches!(
                ir.blocks[p as usize].term,
                Term::Jump { .. } | Term::BranchIf { .. } | Term::CmpBranch { .. }
            ) {
                unsupported_pred = true;
                break;
            }
            if dom.dominates(h_u32, p) {
                latch_preds.push(p);
            } else {
                entry_preds.push(p);
            }
        }
        if unsupported_pred || entry_preds.is_empty() || latch_preds.len() != 1 {
            continue;
        }
        let latch = latch_preds[0];

        // Collect natural loop blocks for `(h, latch)`.
        in_loop.fill(false);
        loop_blocks.clear();
        in_loop[h] = true;
        loop_blocks.push(h_u32);
        if latch != h_u32 {
            in_loop[latch as usize] = true;
            loop_blocks.push(latch);
            let mut idx = 1usize;
            while idx < loop_blocks.len() {
                let cur = loop_blocks[idx];
                idx += 1;
                for &p in dom.preds(cur) {
                    if !in_loop[p as usize] && dom.dominates(h_u32, p) {
                        in_loop[p as usize] = true;
                        loop_blocks.push(p);
                    }
                }
            }
        }

        // Only optimize call-free inner loops so extra GP registers never spill across calls.
        let has_call = loop_blocks.iter().any(|&bi| {
            let bb = &ir.blocks[bi as usize];
            matches!(
                bb.term,
                Term::CallCatch { .. }
                    | Term::CallIndirectCatch { .. }
                    | Term::ReturnCall { .. }
                    | Term::ReturnCallIndirect { .. }
            ) || bb.insts.iter().any(|ins| {
                matches!(
                    ins.op,
                    Op::Call { .. }
                        | Op::CallIndirect { .. }
                        | Op::MemGrow(_)
                        | Op::MemGrowIdx { .. }
                )
            })
        });
        if has_call {
            continue;
        }

        // Identify constant-step loop-carried IVs on header `h`.
        let n_params = ir.blocks[h].params.len();
        let mut iv_steps: Vec<(usize, Val, i32)> = Vec::new();
        for pi in 0..n_params {
            let iv = ir.blocks[h].params[pi];
            if !matches!(ir.val_tys[iv.0 as usize], Ty::I32 | Ty::I64) {
                continue;
            }
            let Some(latch_arg) = edge_arg_for(ir, latch, hdr_id, pi) else {
                continue;
            };
            if let Some(step) = match_iv_offset(latch_arg, iv, &def_op)
                && step != 0
            {
                iv_steps.push((pi, iv, step));
            }
        }
        if iv_steps.is_empty() {
            continue;
        }

        // Group `AddScaled { is64: false, base, idx, shift: 1..=3, disp }` sites by `(base, pi, shift)`.
        #[derive(Clone, Copy)]
        struct Site {
            bb: u32,
            inst_idx: usize,
            res: Val,
            total_disp: i32,
        }
        let mut groups: HashMap<(Val, usize, u8), (i32, Vec<Site>)> = HashMap::default();
        for &bi in &loop_blocks {
            for (ii, inst) in ir.blocks[bi as usize].insts.iter().enumerate() {
                let (
                    Some(res),
                    Op::AddScaled {
                        is64: false,
                        base,
                        idx,
                        shift: shift @ 1..=3,
                        disp,
                    },
                ) = (inst.res, inst.op)
                else {
                    continue;
                };
                let base_db = def_block[base.0 as usize];
                if base_db == u32::MAX
                    || in_loop[base_db as usize]
                    || !dom.dominates(base_db, h_u32)
                {
                    continue;
                }
                for &(pi, iv, step) in &iv_steps {
                    if let Some(c) = match_iv_offset(idx, iv, &def_op) {
                        let scale = 1i32 << shift;
                        let total_disp = c.wrapping_mul(scale).wrapping_add(disp);
                        groups
                            .entry((base, pi, shift))
                            .or_insert_with(|| (step, Vec::new()))
                            .1
                            .push(Site {
                                bb: bi,
                                inst_idx: ii,
                                res,
                                total_disp,
                            });
                        break;
                    }
                }
            }
        }

        // Deterministic sort of candidate groups with >= 2 scaled address sites in this loop.
        let mut cand_keys: Vec<(u64, u64, u32)> = groups
            .iter()
            .filter(|&(_, (_, sites))| sites.len() >= 2)
            .map(|(&(base, pi, shift), _)| (pi as u64, u64::from(base.0), u32::from(shift)))
            .collect();
        crate::x64::sort::sort_u64_u64_u32(&mut cand_keys);

        for (pi_u64, base_u64, shift_u32) in cand_keys {
            let key = (Val(base_u64 as u32), pi_u64 as usize, shift_u32 as u8);
            if ir.blocks[h].params.len() >= 12
                || ir.val_tys.len() + 16 >= MAX_IR_VALS_PER_FN
                || ir.val_pool.len() + 64 >= MAX_VAL_POOL_PER_FN
            {
                break;
            }
            let (base, pi, shift) = key;
            let (step, sites) = &groups[&key];
            let scale = 1i32 << shift;
            let byte_step = step.wrapping_mul(scale);
            if byte_step == 0 {
                continue;
            }
            // Verify every entry pred provides a valid initial IV value.
            let mut entry_inits: Vec<(u32, Val)> = Vec::with_capacity(entry_preds.len());
            let mut all_entries_ok = true;
            for &ep in &entry_preds {
                let Some(iv_init) = edge_arg_for(ir, ep, hdr_id, pi) else {
                    all_entries_ok = false;
                    break;
                };
                entry_inits.push((ep, iv_init));
            }
            if !all_entries_ok {
                continue;
            }

            let p_val = ir.push_val(Ty::I32);
            ir.blocks[h].params.push(p_val);

            // Rewrite all matched `AddScaled` sites in the loop to `Copy(p_val)` or `p_val + disp`,
            // tracking if any dominating site already computes `p_val + byte_step`!
            let mut reuse_p_next: Option<Val> = None;
            for s in sites {
                let new_op = if s.total_disp == 0 {
                    Op::Copy(p_val)
                } else {
                    if s.total_disp == byte_step
                        && reuse_p_next.is_none()
                        && dom.dominates(s.bb, latch)
                    {
                        reuse_p_next = Some(s.res);
                    }
                    Op::I32BinImm(IntBinOp::Add, p_val, s.total_disp)
                };
                ir.blocks[s.bb as usize].insts[s.inst_idx].op = new_op;
            }

            let p_next = if let Some(rv) = reuse_p_next {
                rv
            } else {
                let nv = ir.push_val(Ty::I32);
                ir.blocks[latch as usize].insts.push(Inst {
                    res: Some(nv),
                    op: Op::I32BinImm(IntBinOp::Add, p_val, byte_step),
                });
                nv
            };

            let append_edge_arg =
                |ir: &mut IrFunc, pred: u32, target_hdr: BlockId, arg: Val| -> Res<()> {
                    let term = ir.blocks[pred as usize].term;
                    match term {
                        Term::Jump { target, args } if target == target_hdr => {
                            let mut v = ir.pool_slice(args).to_vec();
                            v.push(arg);
                            let nr = ir.push_pool(&v)?;
                            ir.blocks[pred as usize].term = Term::Jump { target, args: nr };
                        }
                        Term::BranchIf {
                            cond,
                            then_bb,
                            mut then_args,
                            else_bb,
                            mut else_args,
                        } => {
                            if then_bb == target_hdr {
                                let mut v = ir.pool_slice(then_args).to_vec();
                                v.push(arg);
                                then_args = ir.push_pool(&v)?;
                            }
                            if else_bb == target_hdr {
                                let mut v = ir.pool_slice(else_args).to_vec();
                                v.push(arg);
                                else_args = ir.push_pool(&v)?;
                            }
                            ir.blocks[pred as usize].term = Term::BranchIf {
                                cond,
                                then_bb,
                                then_args,
                                else_bb,
                                else_args,
                            };
                        }
                        Term::CmpBranch {
                            kind,
                            a,
                            b,
                            then_bb,
                            mut then_args,
                            else_bb,
                            mut else_args,
                        } => {
                            if then_bb == target_hdr {
                                let mut v = ir.pool_slice(then_args).to_vec();
                                v.push(arg);
                                then_args = ir.push_pool(&v)?;
                            }
                            if else_bb == target_hdr {
                                let mut v = ir.pool_slice(else_args).to_vec();
                                v.push(arg);
                                else_args = ir.push_pool(&v)?;
                            }
                            ir.blocks[pred as usize].term = Term::CmpBranch {
                                kind,
                                a,
                                b,
                                then_bb,
                                then_args,
                                else_bb,
                                else_args,
                            };
                        }
                        _ => unreachable!(),
                    }
                    Ok(())
                };

            // Emit (or reuse existing identical) `p_init = AddScaled(base, iv_init, shift, 0)` on each entry pred.
            for (ep, iv_init) in entry_inits {
                let want_op = Op::AddScaled {
                    is64: false,
                    base,
                    idx: iv_init,
                    shift,
                    disp: 0,
                };
                let existing = ir.blocks[ep as usize].insts.iter().find_map(|ins| {
                    matches!(
                        ins.op,
                        Op::AddScaled {
                            is64: false,
                            base: b,
                            idx: x,
                            shift: sh,
                            disp: 0,
                        } if b == base && x == iv_init && sh == shift
                    )
                    .then_some(ins.res)
                    .flatten()
                });
                let p_init = if let Some(ev) = existing {
                    ev
                } else {
                    let nv = ir.push_val(Ty::I32);
                    ir.blocks[ep as usize].insts.push(Inst {
                        res: Some(nv),
                        op: want_op,
                    });
                    nv
                };
                append_edge_arg(ir, ep, hdr_id, p_init)?;
            }
            append_edge_arg(ir, latch, hdr_id, p_next)?;
            changed = true;
        }
    }
    Ok(changed)
}

/// Intra-block pure FP/integer list scheduler for hot loop bodies.
///
/// Inside pure arithmetic loop blocks that contain both FP multiplies and independent external-input
/// FP add/sub chains (e.g. Mandelbrot's `zi = 2*zr*zi + ci; zr = zr2 - zi2 + cr; iter += 1`),
/// scheduling independent integer increments first (prio 0) and external-input FP add/sub chains
/// second (prio 1) ahead of independent FP mul-rooted chains (prio 2) kills live-in FP temps
/// immediately, runs FP ADD and MUL pipes concurrently, and resolves the loop counter early —
/// strictly preserving IEEE-754 semantics and all intra-block data dependencies.
pub(super) fn schedule_loop_fp_chains(ir: &mut IrFunc, dom: &CfgDom) -> bool {
    let n_blocks = ir.blocks.len();
    if n_blocks <= 1 || !ir.blocks.iter().any(|b| b.is_loop_header) {
        return false;
    }

    // Mark blocks belonging to any natural loop.
    let mut in_any_loop = vec![false; n_blocks];
    let mut wl: Vec<u32> = Vec::new();
    for h in 0..n_blocks {
        if !ir.blocks[h].is_loop_header {
            continue;
        }
        let h_u32 = h as u32;
        for &p in dom.preds(h_u32) {
            if dom.dominates(h_u32, p) {
                if !in_any_loop[h] {
                    in_any_loop[h] = true;
                }
                if !in_any_loop[p as usize] {
                    in_any_loop[p as usize] = true;
                    wl.push(p);
                }
            }
        }
        while let Some(cur) = wl.pop() {
            if cur == h_u32 {
                continue;
            }
            for &p in dom.preds(cur) {
                if !in_any_loop[p as usize] && dom.dominates(h_u32, p) {
                    in_any_loop[p as usize] = true;
                    wl.push(p);
                }
            }
        }
    }

    let is_pure_sched_op = |op: Op| -> bool {
        match op {
            Op::ConstI32(_) | Op::ConstI64(_) | Op::ConstF32(_) | Op::ConstF64(_) | Op::Copy(_) => {
                true
            }
            Op::I32Bin(bop, ..)
            | Op::I32BinImm(bop, ..)
            | Op::I64Bin(bop, ..)
            | Op::I64BinImm(bop, ..) => matches!(
                bop,
                IntBinOp::Add
                    | IntBinOp::Sub
                    | IntBinOp::Mul
                    | IntBinOp::And
                    | IntBinOp::Or
                    | IntBinOp::Xor
                    | IntBinOp::Shl
                    | IntBinOp::ShrS
                    | IntBinOp::ShrU
                    | IntBinOp::Rotl
                    | IntBinOp::Rotr
            ),
            Op::F32Bin(fop, ..) | Op::F64Bin(fop, ..) => matches!(
                fop,
                FloatBinOp::Add
                    | FloatBinOp::Sub
                    | FloatBinOp::Mul
                    | FloatBinOp::Min
                    | FloatBinOp::Max
                    | FloatBinOp::Copysign
            ),
            Op::F32Un(uop, ..) | Op::F64Un(uop, ..) => {
                matches!(uop, FloatUnOp::Abs | FloatUnOp::Neg)
            }
            _ => false,
        }
    };

    let mut changed = false;
    let pool = &ir.val_pool;
    for (bi, bb) in ir.blocks.iter_mut().enumerate() {
        if !in_any_loop[bi] {
            continue;
        }
        let n = bb.insts.len();
        if !(4..=64).contains(&n) {
            continue;
        }
        let mut has_fp_mul = false;
        let mut has_fp_add_sub = false;
        let mut all_pure = true;
        for inst in &bb.insts {
            if inst.res.is_none() || !is_pure_sched_op(inst.op) {
                all_pure = false;
                break;
            }
            match inst.op {
                Op::F32Bin(FloatBinOp::Mul, ..) | Op::F64Bin(FloatBinOp::Mul, ..) => {
                    has_fp_mul = true;
                }
                Op::F32Bin(FloatBinOp::Add | FloatBinOp::Sub, ..)
                | Op::F64Bin(FloatBinOp::Add | FloatBinOp::Sub, ..) => {
                    has_fp_add_sub = true;
                }
                _ => {}
            }
        }
        if !all_pure || !has_fp_mul || !has_fp_add_sub {
            continue;
        }

        // Build intra-block def-use DAG (`n <= 64`, fits cleanly in u64 bitmasks).
        let mut res_vals: [Val; 64] = [Val(0); 64];
        for (i, inst) in bb.insts.iter().enumerate() {
            res_vals[i] = inst.res.unwrap();
        }
        let mut preds_mask = [0u64; 64];
        let mut succs_mask = [0u64; 64];
        let mut in_deg = [0u8; 64];
        for (i, inst) in bb.insts.iter().enumerate() {
            inst.op.for_each_use(pool, |u| {
                for j in 0..i {
                    if res_vals[j] == u {
                        let bit = 1u64 << j;
                        if (preds_mask[i] & bit) == 0 {
                            preds_mask[i] |= bit;
                            succs_mask[j] |= 1u64 << i;
                            in_deg[i] += 1;
                        }
                        break;
                    }
                }
            });
        }

        // Assign priorities:
        //   0: pure integer ops (e.g. loop counter increment) with no FP/non-int intra-block preds
        //   1: external-input FP add/sub roots and FP ops whose intra-block preds are all prio 1
        //   2: FP mul-rooted chains and everything else
        let mut prio = [2u8; 64];
        let mut has_ext_fp_add_sub = false;
        for i in 0..n {
            let op = bb.insts[i].op;
            let pm = preds_mask[i];
            match op {
                Op::I32Bin(..) | Op::I32BinImm(..) | Op::I64Bin(..) | Op::I64BinImm(..) => {
                    let mut all_p0 = true;
                    let mut m = pm;
                    while m != 0 {
                        let j = m.trailing_zeros() as usize;
                        m &= m - 1;
                        if prio[j] != 0 {
                            all_p0 = false;
                            break;
                        }
                    }
                    if all_p0 {
                        prio[i] = 0;
                    }
                }
                Op::F32Bin(FloatBinOp::Add | FloatBinOp::Sub, ..)
                | Op::F64Bin(FloatBinOp::Add | FloatBinOp::Sub, ..) => {
                    if pm == 0 {
                        prio[i] = 1;
                        has_ext_fp_add_sub = true;
                    } else {
                        let mut all_p1 = true;
                        let mut m = pm;
                        while m != 0 {
                            let j = m.trailing_zeros() as usize;
                            m &= m - 1;
                            if prio[j] != 1 {
                                all_p1 = false;
                                break;
                            }
                        }
                        if all_p1 {
                            prio[i] = 1;
                        }
                    }
                }
                Op::ConstI32(_) | Op::ConstI64(_) => {
                    prio[i] = 0;
                }
                _ => {}
            }
        }
        if !has_ext_fp_add_sub {
            continue;
        }
        // Pull constants to the minimum priority of their intra-block consumers so constants stay
        // adjacent to their users.
        for i in (0..n).rev() {
            if matches!(
                bb.insts[i].op,
                Op::ConstI32(_) | Op::ConstI64(_) | Op::ConstF32(_) | Op::ConstF64(_)
            ) && succs_mask[i] != 0
            {
                let mut best = 2u8;
                let mut m = succs_mask[i];
                while m != 0 {
                    let s = m.trailing_zeros() as usize;
                    m &= m - 1;
                    best = best.min(prio[s]);
                }
                prio[i] = best;
            }
        }

        // Deterministic topological list schedule by `(prio[i], i)`.
        let mut order: Vec<usize> = Vec::with_capacity(n);
        let mut scheduled = 0u64;
        for _ in 0..n {
            let mut pick: Option<usize> = None;
            for i in 0..n {
                if (scheduled & (1u64 << i)) == 0 && in_deg[i] == 0 {
                    match pick {
                        None => pick = Some(i),
                        Some(cur) if (prio[i], i) < (prio[cur], cur) => pick = Some(i),
                        _ => {}
                    }
                }
            }
            let p = pick.expect("DAG inside basic block is acyclic");
            scheduled |= 1u64 << p;
            order.push(p);
            let mut m = succs_mask[p];
            while m != 0 {
                let s = m.trailing_zeros() as usize;
                m &= m - 1;
                in_deg[s] -= 1;
            }
        }
        if order.iter().enumerate().any(|(pos, &idx)| pos != idx) {
            let old = std::mem::take(&mut bb.insts);
            bb.insts = order.into_iter().map(|idx| old[idx]).collect();
            changed = true;
        }
    }
    changed
}

/// Fast single-block latency-hiding list scheduler for inner loop bodies containing memory loads
/// and arithmetic/FP/SIMD compute instructions.
///
/// Builds an exact intra-block dependency DAG over `5..=128` instructions using `[u128; 128]`
/// bitmasks:
/// - RAW value dependencies (`def -> use`),
/// - Strict total ordering across ALL trapping, memory-writing, `BoundsCheck`, and stateful ops
///   (zero trap reordering or memory hazard is ever possible!),
/// - Memory anti-dependencies (`load -> subsequent store/barrier`) and barrier-to-load edges
///   (`preceding store/BoundsCheck/trap -> load`),
/// - While allowing memory loads (and their pure address computations) to hoist ahead of
///   independent pure non-trapping ALU/FP/SIMD ops to hide L1 load-to-use latency on both
///   x86-64 and AArch64.
///
/// Commits a rescheduled block ONLY when the simulated critical-path cycle makespan strictly
/// improves without inflating peak intra-block live value pressure beyond `+2`.
pub(crate) fn schedule_loop_block_list(ir: &mut IrFunc, dom: &CfgDom) -> bool {
    let n_blocks = ir.blocks.len();
    if n_blocks <= 1 || !ir.blocks.iter().any(|b| b.is_loop_header) {
        return false;
    }

    // Mark blocks belonging to any natural loop without building `NaturalLoop` bodies.
    let mut in_any_loop = vec![false; n_blocks];
    dom.mark_loop_blocks(&mut in_any_loop);

    #[inline]
    fn is_sched_load(op: Op) -> bool {
        matches!(
            op,
            Op::Load { .. } | Op::LoadScaled { .. } | Op::LoadMem { .. } | Op::V128LoadLane { .. }
        )
    }

    #[inline]
    fn is_pure_non_trapping(op: Op) -> bool {
        match op {
            Op::ConstI32(_)
            | Op::ConstI64(_)
            | Op::ConstF32(_)
            | Op::ConstF64(_)
            | Op::ConstV128(_)
            | Op::Copy(_)
            | Op::I32Eqz(_)
            | Op::I64Eqz(_)
            | Op::I32Clz(_)
            | Op::I32Ctz(_)
            | Op::I32Popcnt(_)
            | Op::I64Clz(_)
            | Op::I64Ctz(_)
            | Op::I64Popcnt(_)
            | Op::I32WrapI64(_)
            | Op::I64ExtendI32S(_)
            | Op::I64ExtendI32U(_)
            | Op::I32Extend8S(_)
            | Op::I32Extend16S(_)
            | Op::I64Extend8S(_)
            | Op::I64Extend16S(_)
            | Op::I64Extend32S(_)
            | Op::AddScaled { .. }
            | Op::I32Cmp(..)
            | Op::I32CmpImm(..)
            | Op::I64Cmp(..)
            | Op::I64CmpImm(..)
            | Op::F32Cmp(..)
            | Op::F64Cmp(..)
            | Op::F32Un(..)
            | Op::F64Un(..)
            | Op::F32Bin(..)
            | Op::F64Bin(..)
            | Op::F32DemoteF64(_)
            | Op::F64PromoteF32(_)
            | Op::F32ConvertI32S(_)
            | Op::F32ConvertI32U(_)
            | Op::F32ConvertI64S(_)
            | Op::F32ConvertI64U(_)
            | Op::F64ConvertI32S(_)
            | Op::F64ConvertI32U(_)
            | Op::F64ConvertI64S(_)
            | Op::F64ConvertI64U(_)
            | Op::I32ReinterpretF32(_)
            | Op::I64ReinterpretF64(_)
            | Op::F32ReinterpretI32(_)
            | Op::F64ReinterpretI64(_)
            | Op::Select { .. }
            | Op::CmpSelect { .. }
            | Op::V128Splat { .. }
            | Op::V128ExtractLane { .. }
            | Op::V128ReplaceLane { .. }
            | Op::V128Shuffle { .. }
            | Op::V128Un { .. }
            | Op::V128Bin { .. }
            | Op::V128Ternary { .. }
            | Op::V128ToI32 { .. }
            | Op::V128Shift { .. } => true,
            Op::I32Bin(bop, ..) | Op::I64Bin(bop, ..) => !matches!(
                bop,
                IntBinOp::DivS | IntBinOp::DivU | IntBinOp::RemS | IntBinOp::RemU
            ),
            Op::I32BinImm(bop, _, imm) | Op::I64BinImm(bop, _, imm) => {
                !matches!(
                    bop,
                    IntBinOp::DivS | IntBinOp::DivU | IntBinOp::RemS | IntBinOp::RemU
                ) || (imm != 0 && !(bop == IntBinOp::DivS && imm == -1))
            }
            Op::Trunc(t, _) => !t.can_trap(),
            _ => false,
        }
    }

    #[inline]
    fn op_latency(op: Op) -> u16 {
        match op {
            Op::Load { .. }
            | Op::LoadScaled { .. }
            | Op::LoadMem { .. }
            | Op::V128LoadLane { .. } => 5,
            Op::F32Bin(FloatBinOp::Div, ..)
            | Op::F64Bin(FloatBinOp::Div, ..)
            | Op::F32Un(FloatUnOp::Sqrt, _)
            | Op::F64Un(FloatUnOp::Sqrt, _) => 12,
            Op::I32Bin(IntBinOp::DivS | IntBinOp::DivU | IntBinOp::RemS | IntBinOp::RemU, ..)
            | Op::I64Bin(IntBinOp::DivS | IntBinOp::DivU | IntBinOp::RemS | IntBinOp::RemU, ..) => {
                12
            }
            Op::F32Bin(..)
            | Op::F64Bin(..)
            | Op::V128Bin { .. }
            | Op::V128Ternary { .. }
            | Op::F32DemoteF64(_)
            | Op::F64PromoteF32(_)
            | Op::F32ConvertI32S(_)
            | Op::F32ConvertI32U(_)
            | Op::F32ConvertI64S(_)
            | Op::F32ConvertI64U(_)
            | Op::F64ConvertI32S(_)
            | Op::F64ConvertI32U(_)
            | Op::F64ConvertI64S(_)
            | Op::F64ConvertI64U(_)
            | Op::Trunc(..) => 4,
            Op::I32Bin(IntBinOp::Mul, ..)
            | Op::I32BinImm(IntBinOp::Mul, ..)
            | Op::I64Bin(IntBinOp::Mul, ..)
            | Op::I64BinImm(IntBinOp::Mul, ..) => 3,
            _ => 1,
        }
    }

    let pool = &ir.val_pool;
    let br_tables = &ir.br_tables;
    let mut changed = false;
    let mut def_stamp: Vec<u32> = Vec::new();
    let mut def_slot: Vec<u8> = Vec::new();
    let mut cur_stamp = 0u32;
    let mut pending_loads: Vec<usize> = Vec::new();

    for (bi, bb) in ir.blocks.iter_mut().enumerate() {
        if !in_any_loop[bi] {
            continue;
        }
        let n = bb.insts.len();
        if !(5..=128).contains(&n) {
            continue;
        }
        let mut n_loads = 0usize;
        let mut n_compute = 0usize;
        for inst in &bb.insts {
            if is_sched_load(inst.op) {
                n_loads += 1;
            } else if is_pure_non_trapping(inst.op)
                && !matches!(
                    inst.op,
                    Op::ConstI32(_)
                        | Op::ConstI64(_)
                        | Op::ConstF32(_)
                        | Op::ConstF64(_)
                        | Op::ConstV128(_)
                        | Op::Copy(_)
                )
            {
                n_compute += 1;
            }
        }
        if n_loads == 0 || n_compute < 2 {
            continue;
        }
        if def_stamp.is_empty() {
            let n_vals = ir.val_tys.len();
            def_stamp.resize(n_vals, 0);
            def_slot.resize(n_vals, 0);
        }
        cur_stamp = cur_stamp.wrapping_add(1);
        if cur_stamp == 0 {
            def_stamp.fill(0);
            cur_stamp = 1;
        }

        // Build exact intra-block dependency DAG (`n <= 128`).
        let mut preds_mask = [0u128; 128];
        let mut succs_mask = [0u128; 128];
        let mut raw_preds_mask = [0u128; 128];
        let mut in_deg = [0u8; 128];
        let mut has_def = [false; 128];
        let mut lat = [1u16; 128];
        let mut is_load = [false; 128];

        let mut add_edge = |from: usize, to: usize, is_raw: bool| {
            debug_assert!(from < to);
            let bit = 1u128 << from;
            if is_raw {
                raw_preds_mask[to] |= bit;
            }
            if (preds_mask[to] & bit) == 0 {
                preds_mask[to] |= bit;
                succs_mask[from] |= 1u128 << to;
                in_deg[to] += 1;
            }
        };

        let mut last_barrier: Option<usize> = None;
        pending_loads.clear();

        for (i, inst) in bb.insts.iter().enumerate() {
            lat[i] = op_latency(inst.op);
            let ld = is_sched_load(inst.op);
            is_load[i] = ld;

            // 1. Exact RAW value dependencies (including multi-result `Call`/`CallIndirect` `rets`).
            inst.op.for_each_use(pool, |u| {
                let ui = u.0 as usize;
                if def_stamp[ui] == cur_stamp {
                    add_edge(def_slot[ui] as usize, i, true);
                }
            });
            if let Some(r) = inst.res {
                let ri = r.0 as usize;
                def_stamp[ri] = cur_stamp;
                def_slot[ri] = i as u8;
                has_def[i] = true;
            }
            match inst.op {
                Op::Call { rets, .. } | Op::CallIndirect { rets, .. } => {
                    let s = rets.start as usize;
                    let e = s + rets.len as usize;
                    if s < e {
                        has_def[i] = true;
                        for &rv in &pool[s..e] {
                            let ri = rv.0 as usize;
                            def_stamp[ri] = cur_stamp;
                            def_slot[ri] = i as u8;
                        }
                    }
                }
                _ => {}
            }

            // 2. Memory, BoundsCheck, and Trap ordering edges (strictly zero trap reordering).
            if ld {
                let checked_ld = matches!(
                    inst.op,
                    Op::Load { checked: true, .. }
                        | Op::LoadScaled { .. }
                        | Op::V128LoadLane { checked: true, .. }
                );
                if let Some(b) = last_barrier {
                    add_edge(b, i, false);
                }
                if !checked_ld {
                    // Potentially trapping load: stay strictly ordered with all other barriers
                    // (including prior trapping loads, stores, BoundsChecks, traps), while still
                    // allowed to hoist ahead of independent pure non-trapping ALU/FP ops.
                    last_barrier = Some(i);
                }
                pending_loads.push(i);
            } else if !is_pure_non_trapping(inst.op) {
                // Barrier: memory write, call, BoundsCheck, div/rem/trunc trap, global/mem/GC/atomic.
                if let Some(b) = last_barrier {
                    add_edge(b, i, false);
                }
                for &l_idx in &pending_loads {
                    add_edge(l_idx, i, false);
                }
                pending_loads.clear();
                last_barrier = Some(i);
            }
        }

        // Compute backward critical-path heights (`height[i]`).
        let mut height = [0u16; 128];
        for i in (0..n).rev() {
            let mut max_succ = 0u16;
            let mut m = succs_mask[i];
            while m != 0 {
                let s = m.trailing_zeros() as usize;
                m &= m - 1;
                max_succ = max_succ.max(height[s]);
            }
            height[i] = lat[i].saturating_add(max_succ);
        }

        // Identify which local defs remain live into the block terminator (so we can measure
        // intra-block peak live value pressure accurately).
        let mut term_uses_mask = 0u128;
        bb.term.for_each_use(pool, br_tables, |u| {
            let ui = u.0 as usize;
            if def_stamp[ui] == cur_stamp {
                term_uses_mask |= 1u128 << (def_slot[ui] as usize);
            }
        });
        let mut raw_use_count = [0u8; 128];
        for &mask in raw_preds_mask.iter().take(n) {
            let mut m = mask;
            while m != 0 {
                let p = m.trailing_zeros() as usize;
                m &= m - 1;
                raw_use_count[p] = raw_use_count[p].saturating_add(1);
            }
        }
        for (i, uc) in raw_use_count.iter_mut().enumerate().take(n) {
            if (term_uses_mask & (1u128 << i)) != 0 {
                *uc = uc.saturating_add(1);
            }
        }

        // Simulate 2-wide in-order/short-window latency model & peak intra-block live pressure.
        let simulate = |order: &[usize]| -> (u32, usize) {
            let mut finish_at = [0u32; 128];
            let mut rem_uses = raw_use_count;
            let mut cur_cycle = 0u32;
            let mut issued_in_cycle = 0u8;
            let mut cur_live = 0usize;
            let mut peak_live = 0usize;
            for &idx in order {
                let mut earliest = cur_cycle;
                let mut m = raw_preds_mask[idx];
                while m != 0 {
                    let p = m.trailing_zeros() as usize;
                    m &= m - 1;
                    earliest = earliest.max(finish_at[p]);
                }
                if earliest > cur_cycle {
                    cur_cycle = earliest;
                    issued_in_cycle = 0;
                } else if issued_in_cycle >= 2 {
                    cur_cycle += 1;
                    issued_in_cycle = 0;
                }
                finish_at[idx] = cur_cycle + u32::from(lat[idx]);
                issued_in_cycle += 1;

                if has_def[idx] && rem_uses[idx] > 0 {
                    cur_live += 1;
                }
                peak_live = peak_live.max(cur_live);
                let mut um = raw_preds_mask[idx];
                while um != 0 {
                    let p = um.trailing_zeros() as usize;
                    um &= um - 1;
                    if rem_uses[p] > 0 {
                        rem_uses[p] -= 1;
                        if rem_uses[p] == 0 {
                            cur_live = cur_live.saturating_sub(1);
                        }
                    }
                }
            }
            let makespan = finish_at[..n].iter().copied().max().unwrap_or(0);
            (makespan, peak_live)
        };

        let orig_order: Vec<usize> = (0..n).collect();
        let (orig_cycles, orig_peak_live) = simulate(&orig_order);

        // Greedy latency-aware list scheduler with live-pressure awareness.
        let mut order: Vec<usize> = Vec::with_capacity(n);
        let mut scheduled = 0u128;
        let mut ready_at = [0u32; 128];
        let mut cur_cycle = 0u32;
        let mut issued_in_cycle = 0u8;
        let mut rem_uses = raw_use_count;
        let mut cur_live = 0usize;
        let max_live_budget = orig_peak_live.saturating_add(2);

        for _ in 0..n {
            // Find minimum `ready_at` among all ready nodes.
            let mut min_ready = u32::MAX;
            for i in 0..n {
                if (scheduled & (1u128 << i)) == 0 && in_deg[i] == 0 {
                    min_ready = min_ready.min(ready_at[i]);
                }
            }
            if min_ready > cur_cycle {
                cur_cycle = min_ready;
                issued_in_cycle = 0;
            } else if issued_in_cycle >= 2 {
                cur_cycle += 1;
                issued_in_cycle = 0;
            }

            let high_pressure = cur_live >= max_live_budget;
            let mut pick: Option<usize> = None;
            let mut pick_key: (u8, i8, u16, u8, usize) = (0, 0, 0, 0, usize::MAX);
            for i in 0..n {
                if (scheduled & (1u128 << i)) != 0 || in_deg[i] != 0 {
                    continue;
                }
                let is_ready_now = u8::from(ready_at[i] <= cur_cycle);
                // Under high live pressure, prefer instructions that kill more live values.
                let mut kills = 0i8;
                if high_pressure {
                    let mut um = raw_preds_mask[i];
                    while um != 0 {
                        let p = um.trailing_zeros() as usize;
                        um &= um - 1;
                        if rem_uses[p] == 1 {
                            kills += 1;
                        }
                    }
                    if has_def[i] && rem_uses[i] > 0 {
                        kills -= 1;
                    }
                }
                // Higher `(is_ready_now, kills_under_pressure, height, is_load)` wins, tie-breaking
                // by smaller original index (`usize::MAX - i` higher).
                let key = (
                    is_ready_now,
                    kills,
                    height[i],
                    u8::from(is_load[i]),
                    usize::MAX - i,
                );
                if pick.is_none() || key > pick_key {
                    pick = Some(i);
                    pick_key = key;
                }
            }
            let p = pick.expect("DAG inside basic block is acyclic");
            if ready_at[p] > cur_cycle {
                cur_cycle = ready_at[p];
                issued_in_cycle = 0;
            }
            let p_finish = cur_cycle + u32::from(lat[p]);
            issued_in_cycle += 1;
            scheduled |= 1u128 << p;
            order.push(p);

            if has_def[p] && rem_uses[p] > 0 {
                cur_live += 1;
            }
            let mut um = raw_preds_mask[p];
            while um != 0 {
                let u = um.trailing_zeros() as usize;
                um &= um - 1;
                if rem_uses[u] > 0 {
                    rem_uses[u] -= 1;
                    if rem_uses[u] == 0 {
                        cur_live = cur_live.saturating_sub(1);
                    }
                }
            }

            let mut m = succs_mask[p];
            while m != 0 {
                let s = m.trailing_zeros() as usize;
                m &= m - 1;
                in_deg[s] -= 1;
                let dep_ready = if (raw_preds_mask[s] & (1u128 << p)) != 0 {
                    p_finish
                } else {
                    cur_cycle
                };
                ready_at[s] = ready_at[s].max(dep_ready);
            }
        }

        if order.iter().enumerate().any(|(pos, &idx)| pos != idx) {
            let (new_cycles, new_peak_live) = simulate(&order);
            if new_cycles < orig_cycles && new_peak_live <= max_live_budget {
                let old = std::mem::take(&mut bb.insts);
                bb.insts = order.into_iter().map(|idx| old[idx]).collect();
                changed = true;
            }
        }
    }
    changed
}

/// Late pre-regalloc SSA live-range splitting around call-free, GC-bump-allocating,
/// GP-helper-only, and cold-call-bearing natural loops.
///
/// 1. **Call-free / inline-GC-bump-alloc loops**: inline bump allocations (`StructNew`,
///    `StructNewDefault`, `ArrayNewFixed`, `AnyConvertExtern`) preserve all caller-saved
///    GP and FP/XMM registers on their fast path (spilling live roots only in the cold
///    out-of-line GC stub) and do not create call safepoints. Splitting outside-clobbered
///    loop-entering values via `v_loop = Op::Copy(v)` in the preheader lets them live in
///    fast caller-saved registers throughout the loop.
/// 2. **GP-helper-only loops** (`ArrayNew*`, bulk memory/table/array helpers, no full calls):
///    helpers preserve all FP/XMM registers and do not create call safepoints, so FP/SIMD
///    values and traced GC references crossing an outside full call can still be split at
///    the preheader.
/// 3. **Call-bearing loops with a call-free hot cycle** (cold/infrequent error or slow-path
///    calls on conditional branches inside the loop): splits hot loop-entering values into
///    loop-header/join block parameters initialized once in the preheader and reloaded from
///    the original home ONLY on cold-to-hot re-entry edges, keeping the hot cycle completely
///    free of caller-clobber spills and call-safepoint spills.
pub(super) fn split_live_ranges_for_regalloc(
    ir: &mut IrFunc,
    dom: &CfgDom,
    budget: Option<&CompileBudget>,
) -> Res<bool> {
    let n_blocks = ir.blocks.len();
    if n_blocks <= 2 || !ir.blocks.iter().any(|b| b.is_loop_header) {
        return Ok(false);
    }
    if let Some(bg) = budget {
        bg.check_deadline()?;
    }

    // Full calls clobber BOTH caller-saved GP and caller-saved FP/XMM registers and establish
    // `gc_call_safepoint_pos` (which forces traced GC refs to stack/callee-saved slots).
    let op_is_full_call = |op: &Op| -> bool {
        matches!(op, Op::Call { .. } | Op::CallIndirect { .. }) || op.is_cont_call()
    };
    // Runtime helpers (bulk memory/table/array ops, dynamic array GC allocs, atomics) clobber
    // caller-saved GP registers ONLY (zero FP/XMM clobbers, zero `gc_call_safepoint_pos`).
    // Inline GC bump allocations (`StructNew`, `StructNewDefault`, `ArrayNewFixed`,
    // `AnyConvertExtern`) emit ZERO clobbers and ZERO call safepoints.
    let op_is_gp_helper = |op: &Op| -> bool {
        matches!(
            op,
            Op::MemGrow(_)
                | Op::MemGrowIdx { .. }
                | Op::MemCopy { .. }
                | Op::MemCopyIdx { .. }
                | Op::MemFill { .. }
                | Op::MemFillIdx { .. }
                | Op::MemInit { .. }
                | Op::TableInit { .. }
                | Op::TableCopy { .. }
                | Op::TableGrow { .. }
                | Op::TableFill { .. }
                | Op::ArrayNew { .. }
                | Op::ArrayNewDefault { .. }
                | Op::ArrayNewData { .. }
                | Op::ArrayNewElem { .. }
                | Op::ArrayFill { .. }
                | Op::ArrayCopy { .. }
                | Op::ArrayInitData { .. }
                | Op::ArrayInitElem { .. }
                | Op::AtomicWait { .. }
                | Op::AtomicNotify { .. }
        )
    };
    let op_clobbers_gp = |op: &Op| -> bool { op_is_full_call(op) || op_is_gp_helper(op) };
    let term_clobbers_caller = |term: &Term| -> bool {
        matches!(
            term,
            Term::CallCatch { .. }
                | Term::CallIndirectCatch { .. }
                | Term::ReturnCall { .. }
                | Term::ReturnCallIndirect { .. }
        )
    };

    // 1. Identify blocks with full-call vs GP-helper clobbers (fast exit if function has none).
    let mut blk_has_full_call = vec![false; n_blocks];
    let mut last_full_call_slot = vec![0usize; n_blocks];
    let mut full_call_blocks: Vec<u32> = Vec::new();
    let mut blk_has_gp_clob = vec![false; n_blocks];
    let mut last_gp_clob_slot = vec![0usize; n_blocks];
    let mut gp_clob_blocks: Vec<u32> = Vec::new();
    for &b in &dom.rpo {
        let bi = b as usize;
        let bb = &ir.blocks[bi];
        let mut last_full = 0usize;
        let mut last_gp = 0usize;
        for (ii, inst) in bb.insts.iter().enumerate() {
            if op_is_full_call(&inst.op) {
                last_full = ii + 1;
                last_gp = ii + 1;
            } else if op_is_gp_helper(&inst.op) {
                last_gp = ii + 1;
            }
        }
        if term_clobbers_caller(&bb.term) {
            last_full = usize::MAX;
            last_gp = usize::MAX;
        }
        if last_full != 0 {
            blk_has_full_call[bi] = true;
            last_full_call_slot[bi] = last_full;
            full_call_blocks.push(b);
        }
        if last_gp != 0 {
            blk_has_gp_clob[bi] = true;
            last_gp_clob_slot[bi] = last_gp;
            gp_clob_blocks.push(b);
        }
    }
    if gp_clob_blocks.is_empty() {
        return Ok(false);
    }

    // Build an O(N) Euler tour `(tin, tout)` over the dominator tree and sort call blocks by
    // `tin` so querying calls strictly dominated by `db` takes O(log C) instead of O(C) and
    // skips backward reachability BFS whenever `db` dominates no call or already hits an obvious
    // dominating/outside call!
    let mut dom_tin = vec![u32::MAX; n_blocks];
    let mut dom_tout = vec![0u32; n_blocks];
    {
        let mut dfs: Vec<(u32, usize)> = Vec::with_capacity(n_blocks.min(256));
        dom_tin[0] = 0;
        let mut timer = 1u32;
        dfs.push((0, 0));
        while let Some((u, idx)) = dfs.last_mut() {
            let children = dom.dom_children(*u);
            if *idx < children.len() {
                let ch = children[*idx];
                *idx += 1;
                dom_tin[ch as usize] = timer;
                timer += 1;
                dfs.push((ch, 0));
            } else {
                dom_tout[*u as usize] = timer;
                dfs.pop();
            }
        }
    }
    let mut full_calls_by_tin: Vec<(u32, u32)> = full_call_blocks
        .iter()
        .map(|&c| (dom_tin[c as usize], c))
        .collect();
    crate::x64::sort::sort_u32_pairs(&mut full_calls_by_tin);
    let mut gp_clobs_by_tin: Vec<(u32, u32)> = gp_clob_blocks
        .iter()
        .map(|&c| (dom_tin[c as usize], c))
        .collect();
    crate::x64::sort::sort_u32_pairs(&mut gp_clobs_by_tin);

    // 2. Record defining block, slot, and const-ness for each SSA value.
    let n_init_vals = ir.val_tys.len();
    let mut def_blk = vec![u32::MAX; n_init_vals];
    let mut def_slot = vec![0usize; n_init_vals];
    let mut is_const = vec![false; n_init_vals];
    let mut total_uses = vec![0u32; n_init_vals];
    for &b in &dom.rpo {
        let bb = &ir.blocks[b as usize];
        for &p in &bb.params {
            let vi = p.0 as usize;
            def_blk[vi] = b;
            def_slot[vi] = 0;
        }
        for (ii, inst) in bb.insts.iter().enumerate() {
            inst.op.for_each_use(&ir.val_pool, |v| {
                let vi = v.0 as usize;
                total_uses[vi] = total_uses[vi].saturating_add(1);
            });
            if let Some(r) = inst.res {
                let vi = r.0 as usize;
                def_blk[vi] = b;
                def_slot[vi] = ii + 1;
                is_const[vi] = matches!(
                    inst.op,
                    Op::ConstI32(_)
                        | Op::ConstI64(_)
                        | Op::ConstF32(_)
                        | Op::ConstF64(_)
                        | Op::ConstV128(_)
                        | Op::GcNull
                        | Op::ExternNull
                        | Op::GcConstI31(_)
                        | Op::ExternConstI31(_)
                );
            }
            match inst.op {
                Op::Call { rets, .. } | Op::CallIndirect { rets, .. } => {
                    for &rv in ir.pool_slice(rets) {
                        let vi = rv.0 as usize;
                        def_blk[vi] = b;
                        def_slot[vi] = ii + 1;
                    }
                }
                _ => {}
            }
        }
        bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
            let vi = v.0 as usize;
            total_uses[vi] = total_uses[vi].saturating_add(1);
        });
    }

    let track_ref_kinds = ir.uses_gc && ir.val_ref_kinds.len() == ir.val_tys.len();
    let alloc_split_val = |ir: &mut IrFunc,
                           orig: Val,
                           blk: u32,
                           slot: usize,
                           def_blk: &mut Vec<u32>,
                           def_slot: &mut Vec<usize>,
                           is_const: &mut Vec<bool>,
                           total_uses: &mut Vec<u32>,
                           body_use_cnt: &mut Vec<u32>|
     -> Val {
        let ty = ir.val_tys[orig.0 as usize];
        let nv = Val(ir.val_tys.len() as u32);
        ir.val_tys.push(ty);
        if track_ref_kinds {
            let rk = ir.val_ref_kinds[orig.0 as usize];
            ir.val_ref_kinds.push(rk);
        }
        def_blk.push(blk);
        def_slot.push(slot);
        is_const.push(false);
        total_uses.push(0);
        body_use_cnt.push(0);
        nv
    };

    let remap_val = |v: &mut Val, map: &HashMap<Val, Val>| {
        if let Some(&nv) = map.get(v) {
            *v = nv;
        }
    };
    let clone_remapped_range =
        |pool: &mut Vec<Val>, r: ValRange, map: &HashMap<Val, Val>| -> ValRange {
            let s = r.start as usize;
            let e = s + r.len as usize;
            if !pool[s..e].iter().any(|v| map.contains_key(v)) {
                return r;
            }
            if pool.len().saturating_add(r.len as usize) > MAX_VAL_POOL_PER_FN {
                return r;
            }
            let new_start = pool.len() as u32;
            pool.reserve(r.len as usize);
            for idx in s..e {
                let v = pool[idx];
                pool.push(map.get(&v).copied().unwrap_or(v));
            }
            ValRange {
                start: new_start,
                len: r.len,
            }
        };
    let append_to_range = |pool: &mut Vec<Val>, r: ValRange, extra: &[Val]| -> ValRange {
        let s = r.start as usize;
        let e = s + r.len as usize;
        let new_start = pool.len() as u32;
        let new_len = r.len as usize + extra.len();
        pool.reserve(new_len);
        for idx in s..e {
            let v = pool[idx];
            pool.push(v);
        }
        pool.extend_from_slice(extra);
        ValRange {
            start: new_start,
            len: new_len as u32,
        }
    };
    let remap_block_slice =
        |ir: &mut IrFunc, b: u32, stop: Option<usize>, split_map: &HashMap<Val, Val>| {
            let bb = &mut ir.blocks[b as usize];
            let end = stop.unwrap_or(bb.insts.len());
            for inst in &mut bb.insts[..end] {
                remap_op_uses_map(&mut inst.op, split_map);
                match &mut inst.op {
                    Op::Call { args, .. }
                    | Op::CallIndirect { args, .. }
                    | Op::ExnAlloc { args, .. }
                    | Op::SlpWideChain { args, .. }
                    | Op::SimdOuterLoop { args, .. }
                    | Op::StructNew { fields: args, .. }
                    | Op::StructNewDesc { fields: args, .. }
                    | Op::ArrayNewFixed { elems: args, .. }
                    | Op::ContBind { args, .. }
                    | Op::ContSuspend { args, .. }
                    | Op::ContSwitch { args, .. }
                    | Op::ContResume { args, .. } => {
                        *args = clone_remapped_range(&mut ir.val_pool, *args, split_map);
                    }
                    _ => {}
                }
            }
            if let Some(at) = stop {
                // Arguments are read before a normal call clobbers the registers.
                // Results and the rest of the block use the original homes.
                match &mut bb.insts[at].op {
                    Op::Call { args, .. } | Op::ContSuspend { args, .. } => {
                        *args = clone_remapped_range(&mut ir.val_pool, *args, split_map);
                    }
                    Op::CallIndirect { idx, args, .. } => {
                        remap_val(idx, split_map);
                        *args = clone_remapped_range(&mut ir.val_pool, *args, split_map);
                    }
                    Op::ContNew { func_ref, .. } => {
                        remap_val(func_ref, split_map);
                    }
                    Op::ContBind { cont, args, .. }
                    | Op::ContSwitch { cont, args, .. }
                    | Op::ContResume { cont, args, .. } => {
                        remap_val(cont, split_map);
                        *args = clone_remapped_range(&mut ir.val_pool, *args, split_map);
                    }
                    _ => {}
                }
                return;
            }
            match &mut bb.term {
                Term::Jump { args, .. } => {
                    *args = clone_remapped_range(&mut ir.val_pool, *args, split_map);
                }
                Term::BranchIf {
                    cond,
                    then_args,
                    else_args,
                    ..
                } => {
                    remap_val(cond, split_map);
                    *then_args = clone_remapped_range(&mut ir.val_pool, *then_args, split_map);
                    *else_args = clone_remapped_range(&mut ir.val_pool, *else_args, split_map);
                }
                Term::CmpBranch {
                    kind,
                    a,
                    b,
                    then_args,
                    else_args,
                    ..
                } => {
                    remap_val(a, split_map);
                    if !matches!(kind, CmpBranchKind::I32Imm(..) | CmpBranchKind::I64Imm(..)) {
                        remap_val(b, split_map);
                    } else {
                        *b = *a;
                    }
                    *then_args = clone_remapped_range(&mut ir.val_pool, *then_args, split_map);
                    *else_args = clone_remapped_range(&mut ir.val_pool, *else_args, split_map);
                }
                Term::BrTable { idx, table_idx } => {
                    remap_val(idx, split_map);
                    let bt = &mut ir.br_tables[*table_idx as usize];
                    let mut range_map: Vec<(ValRange, ValRange)> = Vec::new();
                    for &mut (_, ref mut uargs) in &mut bt.unique_edges {
                        let old = *uargs;
                        let new = clone_remapped_range(&mut ir.val_pool, old, split_map);
                        if new != old {
                            *uargs = new;
                            range_map.push((old, new));
                        }
                    }
                    if !range_map.is_empty() {
                        for &mut (_, ref mut targs) in &mut bt.targets {
                            if let Some(&(_, nr)) = range_map.iter().find(|&&(o, _)| o == *targs) {
                                *targs = nr;
                            }
                        }
                        if let Some(&(_, nr)) = range_map.iter().find(|&&(o, _)| o == bt.default.1)
                        {
                            bt.default.1 = nr;
                        }
                    }
                }
                Term::Return { vals } => {
                    *vals = clone_remapped_range(&mut ir.val_pool, *vals, split_map);
                }
                // Catch-edge arguments are used after the call clobber.
                Term::ReturnCall { .. }
                | Term::ReturnCallIndirect { .. }
                | Term::CallCatch { .. }
                | Term::CallIndirectCatch { .. }
                | Term::ThrowActive
                | Term::Unreachable => {}
            }
        };

    // 3. Visit loop headers in RPO (outermost loops first).
    let mut in_body = vec![false; n_blocks];
    let mut in_hot = vec![false; n_blocks];
    let mut is_phi = vec![false; n_blocks];
    let mut body_blocks: Vec<u32> = Vec::new();
    let mut hot_blocks: Vec<u32> = Vec::new();
    let mut exit_blocks: Vec<(u32, Option<usize>)> = Vec::new();
    let mut reaches_ph = vec![false; n_blocks];
    let mut reach_list = Vec::new();
    let mut body_use_cnt = vec![0u32; n_init_vals];
    let mut body_used_vals: Vec<Val> = Vec::new();
    let mut changed = false;
    let mut total_splits = 0usize;
    const MAX_SPLITS_PER_LOOP: usize = 16;
    const MAX_COLD_SPLITS_PER_LOOP: usize = 8;
    const MAX_COLD_PHI_BLOCKS: usize = 4;
    const MAX_SPLITS_PER_FN: usize = 128;
    const MAX_EXIT_BLOCKS_PER_LOOP: usize = 16;
    const MAX_EXIT_EDGES_PER_LOOP: usize = 256;

    let headers: Vec<u32> = dom
        .rpo
        .iter()
        .copied()
        .filter(|&b| ir.blocks[b as usize].is_loop_header)
        .collect();

    for h in headers {
        if total_splits >= MAX_SPLITS_PER_FN
            || ir.val_tys.len().saturating_add(MAX_SPLITS_PER_LOOP) > MAX_IR_VALS_PER_FN
        {
            break;
        }
        if let Some(bg) = budget {
            bg.check_deadline()?;
        }

        // Collect backedges and natural loop body.
        let mut latches: Vec<u32> = Vec::new();
        for &p in dom.preds(h) {
            if dom.dominates(h, p) {
                latches.push(p);
            }
        }
        if latches.is_empty() {
            continue;
        }
        body_blocks.clear();
        in_body[h as usize] = true;
        body_blocks.push(h);
        let mut wl = Vec::new();
        for &l in &latches {
            if !in_body[l as usize] {
                in_body[l as usize] = true;
                body_blocks.push(l);
                wl.push(l);
            }
        }
        while let Some(u) = wl.pop() {
            for &p in dom.preds(u) {
                if !in_body[p as usize] {
                    in_body[p as usize] = true;
                    body_blocks.push(p);
                    wl.push(p);
                }
            }
        }

        // Require a unique non-loop preheader `ph` dominating `h` and safe for appending copies.
        let mut ph_opt: Option<u32> = None;
        let mut unique_ph = true;
        for &p in dom.preds(h) {
            if !in_body[p as usize] {
                if ph_opt.is_none() {
                    ph_opt = Some(p);
                } else {
                    unique_ph = false;
                    break;
                }
            }
        }
        let Some(ph) = ph_opt else {
            for &b in &body_blocks {
                in_body[b as usize] = false;
            }
            continue;
        };
        if !unique_ph
            || ph == h
            || in_body[ph as usize]
            || !dom.dominates(ph, h)
            || matches!(
                ir.blocks[ph as usize].term,
                Term::CallCatch { .. } | Term::CallIndirectCatch { .. }
            )
        {
            for &b in &body_blocks {
                in_body[b as usize] = false;
            }
            continue;
        }

        let mut loop_has_full_call = false;
        let mut loop_has_gp_clob = false;
        for &b in &body_blocks {
            if blk_has_full_call[b as usize] {
                loop_has_full_call = true;
                loop_has_gp_clob = true;
                break;
            }
            if blk_has_gp_clob[b as usize] {
                loop_has_gp_clob = true;
            }
        }

        // Only walk predecessors when a split decision actually depends
        // on a clobber outside the loop. Use the dominator Euler tour to restrict
        // the check to calls strictly dominated by `db` and avoid running the BFS
        // whenever `db` dominates no calls or an outside/dominating call already decides it.
        let ph_tin = dom_tin[ph as usize];
        let mut crosses_clobber = |db: u32, slot: usize, full_only: bool, used_outside: bool| {
            let (last, calls_by_tin) = if full_only {
                (last_full_call_slot[db as usize], &full_calls_by_tin)
            } else {
                (last_gp_clob_slot[db as usize], &gp_clobs_by_tin)
            };
            if last > slot {
                return true;
            }
            if calls_by_tin.is_empty() {
                return false;
            }
            let db_tin = dom_tin[db as usize];
            let db_tout = dom_tout[db as usize];
            let lo = calls_by_tin.partition_point(|&(t, _)| t <= db_tin);
            if lo == calls_by_tin.len() || calls_by_tin[lo].0 >= db_tout {
                return false;
            }
            let hi = lo + calls_by_tin[lo..].partition_point(|&(t, _)| t < db_tout);
            let slice = &calls_by_tin[lo..hi];
            if reach_list.is_empty() {
                // Fast O(slice) check before paying for a backward reachability BFS from `ph`:
                // any call `c` dominated by `db` that either dominates `ph` or lies outside
                // `in_body` (when `used_outside`) immediately answers `true`.
                for &(ct, c) in slice {
                    if (ct <= ph_tin && ph_tin < dom_tout[c as usize])
                        || (used_outside && !in_body[c as usize])
                    {
                        return true;
                    }
                }
                reaches_ph[ph as usize] = true;
                reach_list.push(ph);
                let mut next = 0;
                while next < reach_list.len() {
                    let u = reach_list[next];
                    next += 1;
                    for &p in dom.preds(u) {
                        if !reaches_ph[p as usize] {
                            reaches_ph[p as usize] = true;
                            reach_list.push(p);
                        }
                    }
                }
            }
            slice
                .iter()
                .any(|&(_, c)| reaches_ph[c as usize] || (used_outside && !in_body[c as usize]))
        };

        // ---- Case 3: Call-bearing / helper-bearing loop with a call-free hot cycle ----
        // If `h` itself has no call/helper clobbers and a call-free cycle `h -> ... -> latch -> h`
        // exists inside `body_blocks`, split hot loop-entering values into SSA block parameters
        // across the hot subgraph, reloading from the original home ONLY on cold-to-hot edges.
        let mut did_cold_call_split = false;
        if loop_has_gp_clob
            && !blk_has_gp_clob[h as usize]
            && dom.rpo.len() == n_blocks
            && matches!(
                ir.blocks[ph as usize].term,
                Term::Jump { .. } | Term::BranchIf { .. } | Term::CmpBranch { .. }
            )
        {
            hot_blocks.clear();
            in_hot[h as usize] = true;
            hot_blocks.push(h);
            let mut hwl = vec![h];
            while let Some(u) = hwl.pop() {
                for &s in dom.succs(u) {
                    if in_body[s as usize] && !blk_has_gp_clob[s as usize] && !in_hot[s as usize] {
                        in_hot[s as usize] = true;
                        hot_blocks.push(s);
                        hwl.push(s);
                    }
                }
            }
            let has_hot_cycle =
                latches.iter().any(|&l| in_hot[l as usize]) && hot_blocks.len() < body_blocks.len();
            if has_hot_cycle {
                // Sort `hot_blocks` in RPO order so the SSA reaching-def fixpoint converges fast.
                hot_blocks.sort_unstable_by_key(|&b| dom.rpo_pos[b as usize]);

                // Minimal SSA phi placement over `hot_blocks`:
                // `h` is always a phi (entry from `ph` + backedges), and any hot block with a
                // predecessor in `cold_set = body_blocks \ hot_blocks` is a phi.
                let mut phi_blocks: Vec<u32> = Vec::new();
                is_phi[h as usize] = true;
                phi_blocks.push(h);
                for &b in &hot_blocks {
                    if b != h
                        && dom
                            .preds(b)
                            .iter()
                            .any(|&p| in_body[p as usize] && !in_hot[p as usize])
                    {
                        is_phi[b as usize] = true;
                        phi_blocks.push(b);
                    }
                }
                let mut reach = vec![u32::MAX; n_blocks];
                for &jb in &phi_blocks {
                    reach[jb as usize] = jb;
                }
                let mut fix_changed = true;
                let mut fix_ok = true;
                while fix_changed && phi_blocks.len() <= MAX_COLD_PHI_BLOCKS {
                    fix_changed = false;
                    for &b in &hot_blocks {
                        if is_phi[b as usize] {
                            continue;
                        }
                        let mut uniq = u32::MAX;
                        let mut conflict = false;
                        for &p in dom.preds(b) {
                            if !in_hot[p as usize] {
                                fix_ok = false;
                                break;
                            }
                            let rp = reach[p as usize];
                            if rp == u32::MAX {
                                continue;
                            }
                            if uniq == u32::MAX {
                                uniq = rp;
                            } else if uniq != rp {
                                conflict = true;
                                break;
                            }
                        }
                        if !fix_ok {
                            break;
                        }
                        if conflict {
                            is_phi[b as usize] = true;
                            phi_blocks.push(b);
                            reach[b as usize] = b;
                            fix_changed = true;
                            if phi_blocks.len() > MAX_COLD_PHI_BLOCKS {
                                break;
                            }
                        } else if uniq != u32::MAX && reach[b as usize] != uniq {
                            reach[b as usize] = uniq;
                            fix_changed = true;
                        }
                    }
                }
                let all_hot_resolved = fix_ok
                    && phi_blocks.len() <= MAX_COLD_PHI_BLOCKS
                    && hot_blocks.iter().all(|&b| reach[b as usize] != u32::MAX);

                // Collect unique predecessors of all `phi_blocks` and verify simple terminators.
                let mut cold_exit_blks: Vec<u32> = Vec::new();
                let mut phi_pred_blks: Vec<u32> = Vec::new();
                let mut edges_ok = all_hot_resolved;
                if edges_ok {
                    for &jb in &phi_blocks {
                        for &p in dom.preds(jb) {
                            if jb != h && !in_body[p as usize] {
                                edges_ok = false;
                                break;
                            }
                            if !matches!(
                                ir.blocks[p as usize].term,
                                Term::Jump { .. } | Term::BranchIf { .. } | Term::CmpBranch { .. }
                            ) {
                                edges_ok = false;
                                break;
                            }
                            if !phi_pred_blks.contains(&p) {
                                phi_pred_blks.push(p);
                            }
                            if in_body[p as usize]
                                && !in_hot[p as usize]
                                && !cold_exit_blks.contains(&p)
                            {
                                cold_exit_blks.push(p);
                            }
                        }
                        if !edges_ok {
                            break;
                        }
                    }
                }

                if edges_ok && !cold_exit_blks.is_empty() {
                    // Count uses inside `hot_blocks` and GP pressure across the loop.
                    body_used_vals.clear();
                    for &b in &hot_blocks {
                        let bb = &ir.blocks[b as usize];
                        for inst in &bb.insts {
                            inst.op.for_each_use(&ir.val_pool, |v| {
                                let vi = v.0 as usize;
                                if vi < body_use_cnt.len() {
                                    if body_use_cnt[vi] == 0 {
                                        body_used_vals.push(v);
                                    }
                                    body_use_cnt[vi] = body_use_cnt[vi].saturating_add(1);
                                }
                            });
                        }
                        bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                            let vi = v.0 as usize;
                            if vi < body_use_cnt.len() {
                                if body_use_cnt[vi] == 0 {
                                    body_used_vals.push(v);
                                }
                                body_use_cnt[vi] = body_use_cnt[vi].saturating_add(1);
                            }
                        });
                    }
                    let hdr_gp_params = ir.blocks[h as usize]
                        .params
                        .iter()
                        .filter(|&&p| ir.val_tys[p.0 as usize].is_gp())
                        .count();
                    let outside_gp_used = body_used_vals
                        .iter()
                        .filter(|&&v| {
                            let vi = v.0 as usize;
                            !is_const[vi]
                                && ir.val_tys[vi].is_gp()
                                && def_blk[vi] != u32::MAX
                                && !in_body[def_blk[vi] as usize]
                                && dom.dominates(def_blk[vi], ph)
                        })
                        .count();
                    let gp_pressure_across_cold = hdr_gp_params + outside_gp_used;

                    let mut candidates: Vec<(u32, u32)> = Vec::new();
                    for &v in &body_used_vals {
                        let vi = v.0 as usize;
                        if is_const[vi] {
                            continue;
                        }
                        let db = def_blk[vi];
                        if db == u32::MAX || in_body[db as usize] || !dom.dominates(db, ph) {
                            continue;
                        }
                        let ty = ir.val_tys[vi];
                        let is_fp = ty.is_fp();
                        let is_traced = ir.uses_gc && ir.val_ref_kind(v).is_traced();
                        if is_fp && !loop_has_full_call {
                            // GP helpers in `cold_set` do not clobber FP/XMM; handle via
                            // lightweight preheader split below if `v` crosses an outside call.
                            continue;
                        }
                        // A single scalar use rarely pays for an extra loop
                        // parameter plus copies on each cold re-entry edge.
                        // FP and traced values still need their own priority.
                        let priority_tier = if is_fp || (is_traced && loop_has_full_call) {
                            0u32
                        } else if body_use_cnt[vi] >= 2
                            && (gp_pressure_across_cold >= 4
                                || crosses_clobber(
                                    db,
                                    def_slot[vi],
                                    false,
                                    total_uses[vi] > body_use_cnt[vi],
                                ))
                        {
                            1u32
                        } else {
                            continue;
                        };
                        let key = (priority_tier << 24)
                            | (0x00ff_ffffu32.saturating_sub(body_use_cnt[vi].min(0x00ff_ffff)));
                        candidates.push((key, v.0));
                    }
                    for &v in &body_used_vals {
                        body_use_cnt[v.0 as usize] = 0;
                    }

                    if !candidates.is_empty() {
                        crate::x64::sort::sort_u32_pairs(&mut candidates);
                        let rem = MAX_SPLITS_PER_FN.saturating_sub(total_splits);
                        let cap = MAX_COLD_SPLITS_PER_LOOP.min(rem);
                        candidates.truncate(cap);

                        let n_cand = candidates.len();
                        let new_vals_needed =
                            n_cand * (1 + phi_blocks.len() + cold_exit_blks.len());
                        let mut pool_needed = 0usize;
                        for &p in &phi_pred_blks {
                            match ir.blocks[p as usize].term {
                                Term::Jump { target, args } if is_phi[target.0 as usize] => {
                                    pool_needed += args.len as usize + n_cand;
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
                                    if is_phi[then_bb.0 as usize] {
                                        pool_needed += then_args.len as usize + n_cand;
                                    }
                                    if is_phi[else_bb.0 as usize] {
                                        pool_needed += else_args.len as usize + n_cand;
                                    }
                                }
                                _ => {}
                            }
                        }
                        if ir.val_tys.len().saturating_add(new_vals_needed) <= MAX_IR_VALS_PER_FN
                            && ir.val_pool.len().saturating_add(pool_needed) <= MAX_VAL_POOL_PER_FN
                        {
                            let cand_vals: Vec<Val> =
                                candidates.iter().map(|&(_, vr)| Val(vr)).collect();

                            // 1. Preheader copies `v_init = Copy(v)`.
                            let mut init_vals = Vec::with_capacity(n_cand);
                            for &v in &cand_vals {
                                let slot = ir.blocks[ph as usize].insts.len() + 1;
                                let nv = alloc_split_val(
                                    ir,
                                    v,
                                    ph,
                                    slot,
                                    &mut def_blk,
                                    &mut def_slot,
                                    &mut is_const,
                                    &mut total_uses,
                                    &mut body_use_cnt,
                                );
                                ir.blocks[ph as usize].insts.push(Inst {
                                    res: Some(nv),
                                    op: Op::Copy(v),
                                });
                                init_vals.push(nv);
                            }

                            // 2. Block parameters on each `j in phi_blocks`.
                            let mut phi_idx_by_blk = vec![usize::MAX; n_blocks];
                            let mut phi_params: Vec<Vec<Val>> =
                                Vec::with_capacity(phi_blocks.len());
                            let mut phi_maps: Vec<HashMap<Val, Val>> =
                                Vec::with_capacity(phi_blocks.len());
                            for (pi, &jb) in phi_blocks.iter().enumerate() {
                                phi_idx_by_blk[jb as usize] = pi;
                                let mut pvs = Vec::with_capacity(n_cand);
                                let mut map: HashMap<Val, Val> = HashMap::default();
                                for &v in &cand_vals {
                                    let pv = alloc_split_val(
                                        ir,
                                        v,
                                        jb,
                                        0,
                                        &mut def_blk,
                                        &mut def_slot,
                                        &mut is_const,
                                        &mut total_uses,
                                        &mut body_use_cnt,
                                    );
                                    ir.blocks[jb as usize].params.push(pv);
                                    pvs.push(pv);
                                    map.insert(v, pv);
                                }
                                phi_params.push(pvs);
                                phi_maps.push(map);
                            }

                            // 3. Cold-path reloads `v_reload = Copy(v)` at end of each `c in cold_exit_blks`.
                            let mut cold_idx_by_blk = vec![usize::MAX; n_blocks];
                            let mut cold_reloads: Vec<Vec<Val>> =
                                Vec::with_capacity(cold_exit_blks.len());
                            for (ci, &cb) in cold_exit_blks.iter().enumerate() {
                                cold_idx_by_blk[cb as usize] = ci;
                                let mut rvs = Vec::with_capacity(n_cand);
                                for &v in &cand_vals {
                                    let slot = ir.blocks[cb as usize].insts.len() + 1;
                                    let rv = alloc_split_val(
                                        ir,
                                        v,
                                        cb,
                                        slot,
                                        &mut def_blk,
                                        &mut def_slot,
                                        &mut is_const,
                                        &mut total_uses,
                                        &mut body_use_cnt,
                                    );
                                    ir.blocks[cb as usize].insts.push(Inst {
                                        res: Some(rv),
                                        op: Op::Copy(v),
                                    });
                                    rvs.push(rv);
                                }
                                cold_reloads.push(rvs);
                            }

                            // 4. Rewrite all uses of `cand_vals` inside `hot_blocks`.
                            for &b in &hot_blocks {
                                let pi = phi_idx_by_blk[reach[b as usize] as usize];
                                remap_block_slice(ir, b, None, &phi_maps[pi]);
                            }

                            // 5. Append edge arguments on every predecessor edge into `phi_blocks`.
                            for &p in &phi_pred_blks {
                                let extra: &[Val] = if p == ph {
                                    &init_vals
                                } else if in_hot[p as usize] {
                                    let pi = phi_idx_by_blk[reach[p as usize] as usize];
                                    &phi_params[pi]
                                } else {
                                    let ci = cold_idx_by_blk[p as usize];
                                    &cold_reloads[ci]
                                };
                                match &mut ir.blocks[p as usize].term {
                                    Term::Jump { target, args } => {
                                        if is_phi[target.0 as usize] {
                                            *args = append_to_range(&mut ir.val_pool, *args, extra);
                                        }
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
                                        if is_phi[then_bb.0 as usize] {
                                            *then_args = append_to_range(
                                                &mut ir.val_pool,
                                                *then_args,
                                                extra,
                                            );
                                        }
                                        if is_phi[else_bb.0 as usize] {
                                            *else_args = append_to_range(
                                                &mut ir.val_pool,
                                                *else_args,
                                                extra,
                                            );
                                        }
                                    }
                                    _ => {}
                                }
                            }

                            total_splits += n_cand;
                            changed = true;
                            did_cold_call_split = true;
                        }
                    }
                }

                for &jb in &phi_blocks {
                    is_phi[jb as usize] = false;
                }
            }
            for &b in &hot_blocks {
                in_hot[b as usize] = false;
            }
        }

        // ---- Case 1 & 2: Preheader split for call-free / inline-GC-bump-alloc loops,
        // and FP/traced-GC-ref preheader split for GP-helper-only loops (no full calls). ----
        if !did_cold_call_split && !loop_has_full_call {
            let gp_helper_only = loop_has_gp_clob;
            // Count uses inside `body_blocks`.
            body_used_vals.clear();
            for &b in &body_blocks {
                let bb = &ir.blocks[b as usize];
                for inst in &bb.insts {
                    inst.op.for_each_use(&ir.val_pool, |v| {
                        let vi = v.0 as usize;
                        if vi < body_use_cnt.len() {
                            if body_use_cnt[vi] == 0 {
                                body_used_vals.push(v);
                            }
                            body_use_cnt[vi] = body_use_cnt[vi].saturating_add(1);
                        }
                    });
                }
                bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                    let vi = v.0 as usize;
                    if vi < body_use_cnt.len() {
                        if body_use_cnt[vi] == 0 {
                            body_used_vals.push(v);
                        }
                        body_use_cnt[vi] = body_use_cnt[vi].saturating_add(1);
                    }
                });
            }

            // Filter candidates defined outside `body` that cross an outside clobber.
            let mut candidates: Vec<(u32, u32)> = Vec::new();
            for &v in &body_used_vals {
                let vi = v.0 as usize;
                if is_const[vi] {
                    continue;
                }
                let db = def_blk[vi];
                if db == u32::MAX || in_body[db as usize] || !dom.dominates(db, ph) {
                    continue;
                }
                let ty = ir.val_tys[vi];
                let is_fp = ty.is_fp();
                let is_traced = ir.uses_gc && ir.val_ref_kind(v).is_traced();
                if gp_helper_only && !is_fp && !is_traced {
                    // GP helpers inside the loop still clobber caller-saved GP regs for scalars.
                    continue;
                }
                let use_full_only = is_fp || gp_helper_only;
                if crosses_clobber(
                    db,
                    def_slot[vi],
                    use_full_only,
                    total_uses[vi] > body_use_cnt[vi],
                ) {
                    candidates.push((u32::MAX - body_use_cnt[vi], v.0));
                }
            }
            for &v in &body_used_vals {
                body_use_cnt[v.0 as usize] = 0;
            }

            if !candidates.is_empty() {
                crate::x64::sort::sort_u32_pairs(&mut candidates);
                let cap = MAX_SPLITS_PER_LOOP.min(MAX_SPLITS_PER_FN - total_splits);
                candidates.truncate(cap);

                let mut split_map: HashMap<Val, Val> = HashMap::default();
                for &(_, v_raw) in &candidates {
                    let v = Val(v_raw);
                    if ir.val_tys.len() >= MAX_IR_VALS_PER_FN {
                        break;
                    }
                    let slot = ir.blocks[ph as usize].insts.len() + 1;
                    let nv = alloc_split_val(
                        ir,
                        v,
                        ph,
                        slot,
                        &mut def_blk,
                        &mut def_slot,
                        &mut is_const,
                        &mut total_uses,
                        &mut body_use_cnt,
                    );
                    ir.blocks[ph as usize].insts.push(Inst {
                        res: Some(nv),
                        op: Op::Copy(v),
                    });
                    split_map.insert(v, nv);
                    total_splits += 1;
                    changed = true;
                }

                if !split_map.is_empty() {
                    exit_blocks.clear();
                    if !gp_helper_only {
                        // Extend the copies along exits whose predecessors all still have
                        // the copies live. A join reachable through a call or an outside
                        // edge must keep using the original values.
                        let mut frontier = body_blocks.clone();
                        let mut next = 0;
                        let mut edges_left = MAX_EXIT_EDGES_PER_LOOP;
                        'walk: while next < frontier.len()
                            && exit_blocks.len() < MAX_EXIT_BLOCKS_PER_LOOP
                        {
                            let predecessor = frontier[next];
                            next += 1;
                            for &exit in dom.succs(predecessor) {
                                if edges_left == 0 {
                                    break 'walk;
                                }
                                edges_left -= 1;
                                let b = exit as usize;
                                if in_body[b]
                                    || ir.blocks[b].is_loop_header
                                    || !dom.dominates(h, exit)
                                    || dom.preds(exit).iter().any(|&p| !in_body[p as usize])
                                    || exit_blocks.iter().any(|&(seen, _)| seen == exit)
                                {
                                    continue;
                                }
                                let stop = ir.blocks[b]
                                    .insts
                                    .iter()
                                    .position(|inst| op_clobbers_gp(&inst.op));
                                exit_blocks.push((exit, stop));
                                if stop.is_none() && !term_clobbers_caller(&ir.blocks[b].term) {
                                    in_body[b] = true;
                                    frontier.push(exit);
                                }
                                if exit_blocks.len() == MAX_EXIT_BLOCKS_PER_LOOP {
                                    break;
                                }
                            }
                        }
                        // Extending a hot loop's ranges can increase register pressure.
                        // Do it only if a split value reaches a call as an argument.
                        let feeds_call = exit_blocks.iter().any(|&(b, stop)| {
                            stop.is_some_and(|at| match ir.blocks[b as usize].insts[at].op {
                                Op::Call { args, .. } | Op::CallIndirect { args, .. } => ir
                                    .pool_slice(args)
                                    .iter()
                                    .any(|arg| split_map.contains_key(arg)),
                                _ => false,
                            })
                        });
                        if !feeds_call {
                            for (b, _) in exit_blocks.drain(..) {
                                in_body[b as usize] = false;
                            }
                        }
                    }

                    for (b, stop) in body_blocks
                        .iter()
                        .map(|&b| (b, None))
                        .chain(exit_blocks.iter().copied())
                    {
                        remap_block_slice(ir, b, stop, &split_map);
                    }
                    for (b, _) in exit_blocks.drain(..) {
                        in_body[b as usize] = false;
                    }
                }
            }
        }

        for b in reach_list.drain(..) {
            reaches_ph[b as usize] = false;
        }
        for &b in &body_blocks {
            in_body[b as usize] = false;
        }
    }

    Ok(changed)
}

/// Late addressing-mode folding: rewrites already-checked Wasm32 `Load`/`Store` ops whose address
/// is a provably non-wrapping `base << {1,2,3}` (or `base * {2,4,8}`) into `Op::LoadScaled` /
/// `Op::StoreScaled`, eliminating explicit index shifts (`[r14 + idx*scale + disp]` on x64 and
/// shifted/scaled base-index addressing on AArch64).
#[derive(Clone, Copy)]
enum ScaledAddrDef {
    None,
    Scale(Val, u8),
    LoadSmallU,
    Mask(u32),
}

pub(super) fn fold_scaled_mem_addrs(ir: &mut IrFunc, non_wrap_scaled: &HashSet<Val>) -> bool {
    let mut has_checked = false;
    let mut has_scale = !non_wrap_scaled.is_empty();
    for bb in &ir.blocks {
        for ins in &bb.insts {
            match ins.op {
                Op::Load { checked: true, .. } | Op::Store { checked: true, .. } => {
                    has_checked = true;
                }
                Op::I32BinImm(IntBinOp::Shl, _, imm) if (1..=3).contains(&((imm as u32) & 31)) => {
                    has_scale = true;
                }
                Op::I32BinImm(IntBinOp::Mul, _, 2 | 4 | 8) => {
                    has_scale = true;
                }
                _ => {}
            }
        }
        if has_checked && has_scale {
            break;
        }
    }
    if !has_checked || !has_scale {
        return false;
    }
    let n_vals = ir.val_tys.len();
    let mut def_info: Vec<ScaledAddrDef> = vec![ScaledAddrDef::None; n_vals];
    for bb in &ir.blocks {
        for inst in &bb.insts {
            if let Some(r) = inst.res {
                let d = match inst.op {
                    Op::I32BinImm(IntBinOp::Shl, b, imm) => {
                        let s = (imm as u32) & 31;
                        if (1..=3).contains(&s) {
                            ScaledAddrDef::Scale(b, s as u8)
                        } else {
                            continue;
                        }
                    }
                    Op::I32BinImm(IntBinOp::Mul, b, imm @ (2 | 4 | 8)) => {
                        ScaledAddrDef::Scale(b, (imm as u32).trailing_zeros() as u8)
                    }
                    Op::Load {
                        kind: LoadKind::I32Load8U | LoadKind::I32Load16U,
                        ..
                    } => ScaledAddrDef::LoadSmallU,
                    Op::I32BinImm(IntBinOp::And, _, mask) => ScaledAddrDef::Mask(mask as u32),
                    _ => continue,
                };
                def_info[r.0 as usize] = d;
            }
        }
    }
    let mut changed = false;
    for bb in &mut ir.blocks {
        for inst in &mut bb.insts {
            match inst.op {
                Op::Load {
                    kind,
                    addr,
                    offset,
                    checked: true,
                } if offset <= i32::MAX as u64 => {
                    if let Some((base, scale)) =
                        match_non_wrap_scaled_addr(addr, &def_info, non_wrap_scaled)
                    {
                        inst.op = Op::LoadScaled {
                            kind,
                            addr: base,
                            scale,
                            offset,
                        };
                        changed = true;
                    }
                }
                Op::Store {
                    kind,
                    addr,
                    val,
                    offset,
                    checked: true,
                } if offset <= i32::MAX as u64 => {
                    if let Some((base, scale)) =
                        match_non_wrap_scaled_addr(addr, &def_info, non_wrap_scaled)
                    {
                        inst.op = Op::StoreScaled {
                            kind,
                            addr: base,
                            val,
                            scale,
                            offset,
                        };
                        changed = true;
                    }
                }
                _ => {}
            }
        }
    }
    changed
}

fn match_non_wrap_scaled_addr(
    addr: Val,
    def_info: &[ScaledAddrDef],
    non_wrap_scaled: &HashSet<Val>,
) -> Option<(Val, u8)> {
    let ScaledAddrDef::Scale(base, sh) = def_info[addr.0 as usize] else {
        return None;
    };
    let safe = non_wrap_scaled.contains(&addr)
        || match def_info[base.0 as usize] {
            ScaledAddrDef::LoadSmallU => true,
            ScaledAddrDef::Mask(mask) => u64::from(mask) < (1u64 << (32 - u32::from(sh))),
            _ => false,
        };
    safe.then_some((base, 1u8 << sh))
}

/// Shares a dominating constant-divisor quotient (`q = a / c`) with a subsequent constant-divisor
/// remainder (`a % c` -> `a - q * c`) for non-power-of-two `c != 0, -1`, avoiding a duplicate
/// 64-bit magic-constant multiply (e.g. `cell / 9` followed by `cell % 9` in grid solvers).
pub(super) fn share_const_div_rem(ir: &mut IrFunc, dom: &CfgDom) -> bool {
    let mut has_div = false;
    let mut has_rem = false;
    for bb in &ir.blocks {
        for inst in &bb.insts {
            match inst.op {
                Op::I32BinImm(IntBinOp::DivS, _, c) | Op::I64BinImm(IntBinOp::DivS, _, c)
                    if c != 0 && c != -1 =>
                {
                    has_div = true;
                }
                Op::I32BinImm(IntBinOp::RemS, _, c) | Op::I64BinImm(IntBinOp::RemS, _, c)
                    if c != 0 && c != -1 && !(c > 0 && (c as u32).is_power_of_two()) =>
                {
                    has_rem = true;
                }
                _ => {}
            }
        }
    }
    if !has_div || !has_rem || dom.rpo.is_empty() {
        return false;
    }
    let mut divs: HashMap<(bool, Val, i32), Val> = fx_map();
    let mut undo: Vec<((bool, Val, i32), Option<Val>)> = Vec::new();
    enum Act {
        Enter(u32),
        Exit(usize),
    }
    let mut stack = vec![Act::Enter(0)];
    let mut changed = false;
    while let Some(act) = stack.pop() {
        match act {
            Act::Exit(mark) => {
                while undo.len() > mark {
                    let (k, prev) = undo.pop().unwrap();
                    if let Some(v) = prev {
                        divs.insert(k, v);
                    } else {
                        divs.remove(&k);
                    }
                }
            }
            Act::Enter(bid) => {
                let mark = undo.len();
                stack.push(Act::Exit(mark));
                let old_insts = std::mem::take(&mut ir.blocks[bid as usize].insts);
                let mut new_insts = Vec::with_capacity(old_insts.len());
                for mut inst in old_insts {
                    match inst.op {
                        Op::I32BinImm(IntBinOp::DivS, a, c) if c != 0 && c != -1 => {
                            if let Some(r) = inst.res {
                                let prev = divs.insert((false, a, c), r);
                                undo.push(((false, a, c), prev));
                            }
                            new_insts.push(inst);
                        }
                        Op::I64BinImm(IntBinOp::DivS, a, c) if c != 0 && c != -1 => {
                            if let Some(r) = inst.res {
                                let prev = divs.insert((true, a, c), r);
                                undo.push(((true, a, c), prev));
                            }
                            new_insts.push(inst);
                        }
                        Op::I32BinImm(IntBinOp::RemS, a, c)
                            if c != 0 && c != -1 && !(c > 0 && (c as u32).is_power_of_two()) =>
                        {
                            if let Some(&q) = divs.get(&(false, a, c)) {
                                let prod = Val(ir.val_tys.len() as u32);
                                ir.val_tys.push(Ty::I32);
                                new_insts.push(Inst {
                                    res: Some(prod),
                                    op: Op::I32BinImm(IntBinOp::Mul, q, c),
                                });
                                inst.op = Op::I32Bin(IntBinOp::Sub, a, prod);
                                changed = true;
                            }
                            new_insts.push(inst);
                        }
                        Op::I64BinImm(IntBinOp::RemS, a, c)
                            if c != 0 && c != -1 && !(c > 0 && (c as u32).is_power_of_two()) =>
                        {
                            if let Some(&q) = divs.get(&(true, a, c)) {
                                let prod = Val(ir.val_tys.len() as u32);
                                ir.val_tys.push(Ty::I64);
                                new_insts.push(Inst {
                                    res: Some(prod),
                                    op: Op::I64BinImm(IntBinOp::Mul, q, c),
                                });
                                inst.op = Op::I64Bin(IntBinOp::Sub, a, prod);
                                changed = true;
                            }
                            new_insts.push(inst);
                        }
                        _ => new_insts.push(inst),
                    }
                }
                ir.blocks[bid as usize].insts = new_insts;
                for &child in dom.dom_children(bid).iter().rev() {
                    stack.push(Act::Enter(child));
                }
            }
        }
    }
    changed
}

/// Loop-carried store-to-load forwarding for proven-checked `Op::LoadScaled` in natural loops.
/// When a loop header (or its unique immediate body block before any write/call) loads
/// `v = LoadScaled(kind, p, scale, offset)` indexed by header param `p`, every backedge latch's
/// last memory-writing op stores `v` right back to `StoreScaled(sk, next_p, v, scale, offset)`
/// where `next_p` is the backedge value of `p`, and `init_p` is provably in-bounds in the
/// dominating outside preheader, hoist the load into the preheader so `v` becomes a loop-invariant
/// register — eliminating per-iteration store-to-load forwarding (STLF) stalls (e.g. binary heapsort).
pub(super) fn forward_loop_carried_scaled_loads(
    ir: &mut IrFunc,
    dom: &CfgDom,
    module: &X64Module,
) -> PassResult {
    if module.memory64 || ir.blocks.len() <= 1 {
        return PassResult::default();
    }
    let mem_min_bytes = module.mem_min_bytes(0);
    if mem_min_bytes == 0 {
        return PassResult::default();
    }

    let is_mem_write_or_call = |op: &Op| -> bool {
        matches!(
            op,
            Op::Store { .. }
                | Op::StoreScaled { .. }
                | Op::StoreMem { .. }
                | Op::V128StoreLane { .. }
                | Op::V128StoreLaneMem { .. }
                | Op::MemCopy { .. }
                | Op::MemCopyIdx { .. }
                | Op::MemCopyConst { .. }
                | Op::MemFill { .. }
                | Op::MemFillIdx { .. }
                | Op::MemFillConst { .. }
                | Op::MemInit { .. }
                | Op::MemGrow(_)
                | Op::MemGrowIdx { .. }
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
                | Op::VecElemLoop { .. }
                | Op::Call { .. }
                | Op::CallIndirect { .. }
                | Op::ContNew { .. }
                | Op::ContBind { .. }
                | Op::ContSuspend { .. }
                | Op::ContSwitch { .. }
                | Op::ContResume { .. }
        )
    };
    let matching_store_kind = |lk: LoadKind, sk: StoreKind| -> bool {
        matches!(
            (lk, sk),
            (LoadKind::I32, StoreKind::I32)
                | (LoadKind::I64, StoreKind::I64)
                | (LoadKind::F32, StoreKind::F32)
                | (LoadKind::F64, StoreKind::F64)
        )
    };

    let n_vals = ir.val_tys.len();
    let mut const32: Vec<Option<i32>> = vec![None; n_vals];
    for bb in &ir.blocks {
        for inst in &bb.insts {
            if let (Some(r), Op::ConstI32(c)) = (inst.res, inst.op) {
                const32[r.0 as usize] = Some(c);
            }
        }
    }

    let edge_args_to = |ir: &IrFunc, from: u32, to: u32| -> Option<ValRange> {
        match ir.blocks[from as usize].term {
            Term::Jump { target, args } if target.0 == to => Some(args),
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
                if then_bb.0 == to && else_bb.0 != to {
                    Some(then_args)
                } else if else_bb.0 == to && then_bb.0 != to {
                    Some(else_args)
                } else {
                    None
                }
            }
            _ => None,
        }
    };

    // Returns `(safe, needs_edge_split)`.
    let is_safe_in_preheader = |ir: &IrFunc,
                                pre: u32,
                                hdr: u32,
                                init_p: Val,
                                scale: u8,
                                offset: u64,
                                width: u64|
     -> (bool, bool) {
        if let Some(c) = const32[init_p.0 as usize] {
            let end = u64::from(c as u32)
                .saturating_mul(u64::from(scale))
                .saturating_add(offset)
                .saturating_add(width);
            if end <= mem_min_bytes {
                return (true, false);
            }
        }
        // Check dominating `init_p < bound` (either directly on `pre -> hdr` or `idom(pre) -> pre`)
        // followed by `bound <= max_elems`.
        let edge_lt_bound = |parent: u32, child: u32| -> Option<(u32, Val)> {
            if let Term::CmpBranch {
                kind: CmpBranchKind::I32(cop),
                a,
                b,
                then_bb,
                else_bb,
                ..
            } = ir.blocks[parent as usize].term
            {
                let on_then = then_bb.0 == child && else_bb.0 != child;
                let on_else = else_bb.0 == child && then_bb.0 != child;
                if !on_then && !on_else {
                    return None;
                }
                let eff = if on_then { cop } else { cop.invert_int() };
                match eff {
                    CmpOp::LtU if a == init_p => return Some((parent, b)),
                    CmpOp::GtU if b == init_p => return Some((parent, a)),
                    _ => {}
                }
            }
            None
        };
        let check_bound_dom = |start_bb: u32, bound: Val| -> bool {
            let mut cur = start_bb;
            for _ in 0..3 {
                let p = dom.idom[cur as usize];
                if p == u32::MAX || p == cur {
                    break;
                }
                if let Term::CmpBranch {
                    kind: CmpBranchKind::I32Imm(cop, imm),
                    a,
                    then_bb,
                    else_bb,
                    ..
                } = ir.blocks[p as usize].term
                    && a == bound
                {
                    let on_then = then_bb.0 == cur && else_bb.0 != cur;
                    let on_else = else_bb.0 == cur && then_bb.0 != cur;
                    if on_then || on_else {
                        let eff = if on_then { cop } else { cop.invert_int() };
                        let max_bound = match eff {
                            CmpOp::LeU => Some(u64::from(imm as u32)),
                            CmpOp::LtU => Some(u64::from(imm as u32).saturating_sub(1)),
                            _ => None,
                        };
                        if let Some(mb) = max_bound
                            && mb > 0
                            && mb.saturating_mul(u64::from(scale)).saturating_add(offset)
                                <= mem_min_bytes
                            && width <= u64::from(scale)
                        {
                            return true;
                        }
                    }
                }
                cur = p;
            }
            false
        };
        // Case 2a: `pre -> hdr` itself is the `init_p < bound` branch (needs edge split!).
        if let Some((g_bb, bound)) = edge_lt_bound(pre, hdr)
            && check_bound_dom(g_bb, bound)
        {
            return (true, true);
        }
        // Case 2b: `idom(pre) -> pre` proved `init_p < bound`.
        let p_pre = dom.idom[pre as usize];
        if p_pre != u32::MAX
            && p_pre != pre
            && let Some((g_bb, bound)) = edge_lt_bound(p_pre, pre)
            && check_bound_dom(g_bb, bound)
        {
            return (true, false);
        }
        (false, false)
    };

    let mut replacements: Vec<(Val, Val)> = Vec::new();
    let mut changed_cfg = false;
    let mut changed = false;

    let orig_n_blocks = ir.blocks.len() as u32;
    for hdr in 0..orig_n_blocks {
        if !ir.blocks[hdr as usize].is_loop_header || ir.blocks[hdr as usize].params.is_empty() {
            continue;
        }
        let preds = dom.preds(hdr);
        let mut pre_opt: Option<u32> = None;
        let mut multi_outside = false;
        let mut latches: Vec<u32> = Vec::new();
        for &p in preds {
            if dom.dominates(hdr, p) {
                latches.push(p);
            } else if pre_opt.is_none() {
                pre_opt = Some(p);
            } else {
                multi_outside = true;
            }
        }
        let Some(pre) = pre_opt else {
            continue;
        };
        if multi_outside || latches.is_empty() || !dom.dominates(pre, hdr) {
            continue;
        }
        let Some(pre_args) = edge_args_to(ir, pre, hdr) else {
            continue;
        };
        let pre_is_jump = matches!(ir.blocks[pre as usize].term, Term::Jump { .. });

        // Collect natural loop body blocks.
        let mut body_set: HashSet<u32> = fx_set();
        body_set.insert(hdr);
        let mut wl = latches.clone();
        while let Some(u) = wl.pop() {
            if body_set.insert(u) {
                for &p in dom.preds(u) {
                    if !body_set.contains(&p) {
                        wl.push(p);
                    }
                }
            }
        }

        // Candidate load block: `hdr`, or `hdr`'s unique single-pred in-loop body block when `hdr`
        // itself performs no memory writes/calls.
        let mut cand_bbs: Vec<u32> = vec![hdr];
        let hdr_pure = !matches!(
            ir.blocks[hdr as usize].term,
            Term::CallCatch { .. } | Term::CallIndirectCatch { .. }
        ) && !ir.blocks[hdr as usize]
            .insts
            .iter()
            .any(|ins| is_mem_write_or_call(&ins.op));
        if hdr_pure {
            let mut in_loop_succs = Vec::new();
            ir.blocks[hdr as usize]
                .term
                .for_each_succ(&ir.br_tables, |s| {
                    if s.0 != hdr && body_set.contains(&s.0) && !in_loop_succs.contains(&s.0) {
                        in_loop_succs.push(s.0);
                    }
                });
            if in_loop_succs.len() == 1 {
                let b = in_loop_succs[0];
                if dom.preds(b) == [hdr] && ir.blocks[b as usize].params.is_empty() {
                    cand_bbs.push(b);
                }
            }
        }

        struct HoistedLoad {
            lb: u32,
            ii: usize,
            load_res: Val,
            kind: LoadKind,
            init_p: Val,
            scale: u8,
            offset: u64,
            do_split: bool,
        }
        let mut hoisted: Option<HoistedLoad> = None;
        'find_load: for &lb in &cand_bbs {
            if !latches.iter().all(|&l| dom.dominates(lb, l)) {
                continue;
            }
            for (ii, inst) in ir.blocks[lb as usize].insts.iter().enumerate() {
                if is_mem_write_or_call(&inst.op) {
                    break;
                }
                let (
                    Some(load_res),
                    Op::LoadScaled {
                        kind,
                        addr: p,
                        scale,
                        offset,
                    },
                ) = (inst.res, inst.op)
                else {
                    continue;
                };
                if !matches!(
                    kind,
                    LoadKind::I32 | LoadKind::I64 | LoadKind::F32 | LoadKind::F64
                ) {
                    continue;
                }
                let Some(pi) = ir.blocks[hdr as usize].params.iter().position(|&x| x == p) else {
                    continue;
                };
                // Verify every backedge latch ends its memory effects with `StoreScaled(next_p, load_res)`.
                let all_latches_match = latches.iter().all(|&latch| {
                    let Some(l_args) = edge_args_to(ir, latch, hdr) else {
                        return false;
                    };
                    let next_p = ir.pool_slice(l_args)[pi];
                    for ins in ir.blocks[latch as usize].insts.iter().rev() {
                        if is_mem_write_or_call(&ins.op) {
                            return matches!(
                                ins.op,
                                Op::StoreScaled {
                                    kind: sk,
                                    addr,
                                    val,
                                    scale: ss,
                                    offset: soff,
                                } if matching_store_kind(kind, sk)
                                    && addr == next_p
                                    && val == load_res
                                    && ss == scale
                                    && soff == offset
                            );
                        }
                    }
                    false
                });
                if !all_latches_match {
                    continue;
                }
                let init_p = ir.pool_slice(pre_args)[pi];
                let (safe, needs_split) =
                    is_safe_in_preheader(ir, pre, hdr, init_p, scale, offset, kind.bytes());
                if !safe {
                    continue;
                }
                hoisted = Some(HoistedLoad {
                    lb,
                    ii,
                    load_res,
                    kind,
                    init_p,
                    scale,
                    offset,
                    do_split: needs_split || !pre_is_jump,
                });
                break 'find_load;
            }
        }

        if let Some(HoistedLoad {
            lb,
            ii,
            load_res,
            kind,
            init_p,
            scale,
            offset,
            do_split,
        }) = hoisted
        {
            let init_v = Val(ir.val_tys.len() as u32);
            ir.val_tys.push(ir.val_tys[load_res.0 as usize]);
            let load_inst = Inst {
                res: Some(init_v),
                op: Op::LoadScaled {
                    kind,
                    addr: init_p,
                    scale,
                    offset,
                },
            };
            if do_split {
                let split_id = BlockId(ir.blocks.len() as u32);
                let mut retargeted = false;
                match &mut ir.blocks[pre as usize].term {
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
                        if then_bb.0 == hdr && else_bb.0 != hdr {
                            *then_bb = split_id;
                            *then_args = ValRange::EMPTY;
                            retargeted = true;
                        } else if else_bb.0 == hdr && then_bb.0 != hdr {
                            *else_bb = split_id;
                            *else_args = ValRange::EMPTY;
                            retargeted = true;
                        }
                    }
                    _ => {}
                }
                if !retargeted {
                    ir.val_tys.pop();
                    continue;
                }
                changed_cfg = true;
                ir.blocks.push(Block {
                    params: Vec::new(),
                    insts: vec![load_inst],
                    term: Term::Jump {
                        target: BlockId(hdr),
                        args: pre_args,
                    },
                    preds: 1,
                    is_loop_header: false,
                });
            } else {
                ir.blocks[pre as usize].insts.push(load_inst);
            }
            ir.blocks[lb as usize].insts.remove(ii);
            replacements.push((load_res, init_v));
            changed = true;
        }
    }

    if !replacements.is_empty() {
        let mut subst: Vec<Val> = (0..ir.val_tys.len() as u32).map(Val).collect();
        for (old_v, new_v) in replacements {
            subst[old_v.0 as usize] = new_v;
        }
        let mut pool = std::mem::take(&mut ir.val_pool);
        for bb in &mut ir.blocks {
            for inst in &mut bb.insts {
                rewrite_op_uses(&mut inst.op, &mut pool, &subst);
            }
            rewrite_term_uses(&mut bb.term, &mut pool, &ir.br_tables, &subst);
        }
        ir.val_pool = pool;
    }
    PassResult {
        changed_ir: changed,
        changed_cfg,
    }
}

/// Binary-heap `sift_down` algebraic reassociation + Floyd hole-sift dead-store sinking.
///
/// Matches already-versioned, bounds-checked-free (`LoadScaled`/`StoreScaled`) binary-heap sift
/// loops whose loop-invariant `root_val` has been hoisted into the preheader:
///   hdr(cur):   left = 2*cur + 1; if left >=u end -> exit
///   body:       lv = a[left]; (swap1, best1) = (root_val op lv) ? (left, lv) : (cur, root_val);
///               right = left + 1; if right <u end -> right_bb else join(swap1, best1)
///   right_bb:   rv = a[right]; (swap2, best2) = (best1 op rv) ? (right, rv) : (swap1, best1);
///               goto join(swap2, best2)
///   join(s, b): if s == cur -> exit else latch
///   latch:      a[cur] = b; a[s] = root_val; goto hdr(s)
///
/// When `end <=u 0x3fff_ffff` and `(init_cur <u end || init_cur <=u 0x3fff_fffe)` are proven by
/// dominating guards, `cur < left < right < end` strictly with zero `u32` wraparound and zero
/// aliasing across iterations. Rewrites the loop into:
///   1. Preheader guard `if 2*init_cur + 1 >=u end -> exit`, hoisting `end_m1 = end - 1 >= 1`.
///   2. Hot 2-child loop (`left <u end_m1`): loads `a[left]` (`offset`) and `a[left+1]`
///      (`offset + scale`) in parallel, selects `(child, cv) = (lv op rv) ? (left+1, rv) : (left, lv)`
///      (exact left-biased tie-break for every strict total order `<s, >s, <u, >u`), checks
///      `root_val op cv`, stores ONLY `a[cur] = cv`, and steps `cur = child`.
///   3. Cold single-child leaf exit (`left == end_m1`) and sunk exit store `a[final_cur] = root_val`
///      executed once upon loop termination.
pub(super) fn optimize_sift_down_loops(
    ir: &mut IrFunc,
    dom: &CfgDom,
    module: &X64Module,
) -> Res<bool> {
    if module.memory64 || ir.blocks.len() < 5 {
        return Ok(false);
    }

    let n_vals = ir.val_tys.len();
    let mut const32: Vec<Option<i32>> = vec![None; n_vals];
    let mut def_block: Vec<u32> = vec![u32::MAX; n_vals];
    for &p in &ir.params {
        def_block[p.0 as usize] = 0;
    }
    for (bi, bb) in ir.blocks.iter().enumerate() {
        for &p in &bb.params {
            def_block[p.0 as usize] = bi as u32;
        }
        for inst in &bb.insts {
            if let Some(r) = inst.res {
                def_block[r.0 as usize] = bi as u32;
                if let Op::ConstI32(c) = inst.op {
                    const32[r.0 as usize] = Some(c);
                }
            }
            match inst.op {
                Op::Call { rets, .. } | Op::CallIndirect { rets, .. } => {
                    for &rv in ir.pool_slice(rets) {
                        def_block[rv.0 as usize] = bi as u32;
                    }
                }
                _ => {}
            }
        }
    }

    let matching_store_kind = |lk: LoadKind, sk: StoreKind| -> bool {
        matches!(
            (lk, sk),
            (LoadKind::I32, StoreKind::I32) | (LoadKind::I64, StoreKind::I64)
        )
    };
    let is_strict_ord =
        |cop: CmpOp| -> bool { matches!(cop, CmpOp::LtS | CmpOp::GtS | CmpOp::LtU | CmpOp::GtU) };
    // Normalize `CmpSelect` for `(x, y)` into `(strict_op, tv_when_x_op_y, fv_otherwise)` where
    // the condition is strictly `x <strict_op> y`.
    let norm_cmp_select = |op: Op, is64: bool, x: Val, y: Val| -> Option<(CmpOp, Val, Val)> {
        let Op::CmpSelect { kind, a, b, tv, fv } = op else {
            return None;
        };
        let cop = match (is64, kind) {
            (false, CmpBranchKind::I32(c)) | (true, CmpBranchKind::I64(c)) => c,
            _ => return None,
        };
        let (ord_cop, on_true, on_false) = if is_strict_ord(cop) {
            (cop, tv, fv)
        } else if matches!(cop, CmpOp::GeS | CmpOp::LeS | CmpOp::GeU | CmpOp::LeU) {
            (cop.invert_int(), fv, tv)
        } else {
            return None;
        };
        if a == x && b == y {
            Some((ord_cop, on_true, on_false))
        } else if a == y && b == x {
            Some((ord_cop.swap(), on_true, on_false))
        } else {
            None
        }
    };

    // Match `CmpBranch` edge proving `lhs <u rhs` -> `(lt_bb, lt_args, ge_bb, ge_args)`.
    let match_lt_u_branch =
        |term: Term, lhs: Val| -> Option<(Val, BlockId, ValRange, BlockId, ValRange)> {
            let Term::CmpBranch {
                kind: CmpBranchKind::I32(cop),
                a,
                b,
                then_bb,
                then_args,
                else_bb,
                else_args,
            } = term
            else {
                return None;
            };
            if then_bb == else_bb {
                return None;
            }
            match cop {
                CmpOp::LtU if a == lhs => Some((b, then_bb, then_args, else_bb, else_args)),
                CmpOp::GtU if b == lhs => Some((a, then_bb, then_args, else_bb, else_args)),
                CmpOp::GeU if a == lhs => Some((b, else_bb, else_args, then_bb, then_args)),
                CmpOp::LeU if b == lhs => Some((a, else_bb, else_args, then_bb, then_args)),
                _ => None,
            }
        };

    // Check dominating `end <=u 0x3fff_ffff` and `(init_cur <=u 0x3fff_fffe || init_cur <u end)`.
    let dominates_sift_bounds =
        |ir: &IrFunc, const32: &[Option<i32>], pre: u32, init_cur: Val, end: Val| -> bool {
            let mut end_ok = const32[end.0 as usize].is_some_and(|c| (c as u32) <= 0x3fff_ffff);
            let mut cur_ok =
                const32[init_cur.0 as usize].is_some_and(|c| (c as u32) <= 0x3fff_fffe);
            let mut cur = pre;
            for _ in 0..4 {
                if end_ok && cur_ok {
                    return true;
                }
                let p = dom.idom[cur as usize];
                if p == u32::MAX || p == cur {
                    break;
                }
                // Only extract edge-dominating branch facts when `p` is the SOLE predecessor of `cur`;
                // otherwise a diamond merge `p -> {cur, other}; other -> cur` could reach `cur` along
                // the opposite branch where the condition is false.
                if dom.preds(cur) == [p]
                    && let Term::CmpBranch {
                        kind,
                        a,
                        b,
                        then_bb,
                        else_bb,
                        ..
                    } = ir.blocks[p as usize].term
                {
                    let on_then = then_bb.0 == cur && else_bb.0 != cur;
                    let on_else = else_bb.0 == cur && then_bb.0 != cur;
                    if on_then || on_else {
                        match kind {
                            CmpBranchKind::I32Imm(cop, imm) if a == end => {
                                let eff = if on_then { cop } else { cop.invert_int() };
                                let ub = match eff {
                                    CmpOp::LeU => Some(imm as u32),
                                    CmpOp::LtU => (imm as u32).checked_sub(1),
                                    _ => None,
                                };
                                if ub.is_some_and(|u| u <= 0x3fff_ffff) {
                                    end_ok = true;
                                }
                            }
                            CmpBranchKind::I32(cop) => {
                                let eff = if on_then { cop } else { cop.invert_int() };
                                match eff {
                                    CmpOp::LtU if a == init_cur && b == end => cur_ok = true,
                                    CmpOp::GtU if a == end && b == init_cur => cur_ok = true,
                                    _ => {}
                                }
                            }
                            _ => {}
                        }
                    }
                }
                cur = p;
            }
            end_ok && cur_ok
        };

    let mut changed = false;
    let mut touched: HashSet<u32> = fx_set();
    let orig_n_blocks = ir.blocks.len() as u32;

    for hdr in 0..orig_n_blocks {
        if touched.contains(&hdr)
            || !ir.blocks[hdr as usize].is_loop_header
            || ir.blocks[hdr as usize].params.len() != 1
        {
            continue;
        }
        let cur_v = ir.blocks[hdr as usize].params[0];
        if ir.val_tys[cur_v.0 as usize] != Ty::I32 {
            continue;
        }
        let preds = dom.preds(hdr);
        let mut pre_opt = None;
        let mut latch_opt = None;
        let mut ok_preds = true;
        for &p in preds {
            if dom.dominates(hdr, p) {
                if latch_opt.is_some() {
                    ok_preds = false;
                    break;
                }
                latch_opt = Some(p);
            } else {
                if pre_opt.is_some() {
                    ok_preds = false;
                    break;
                }
                pre_opt = Some(p);
            }
        }
        let (Some(pre), Some(latch_bb)) = (pre_opt, latch_opt) else {
            continue;
        };
        if !ok_preds || touched.contains(&pre) || !dom.dominates(pre, hdr) {
            continue;
        }
        let Term::Jump {
            target: pre_tgt,
            args: pre_args,
        } = ir.blocks[pre as usize].term
        else {
            continue;
        };
        if pre_tgt.0 != hdr || ir.pool_slice(pre_args).len() != 1 {
            continue;
        }
        let init_cur = ir.pool_slice(pre_args)[0];
        if ir.val_tys[init_cur.0 as usize] != Ty::I32 {
            continue;
        }

        // 1. Match `hdr`: `left = (cur << 1) + 1`, `if left <u end -> body else exit`.
        let mut shl_v: Option<Val> = None;
        let mut left_v: Option<Val> = None;
        let mut hdr_ok = true;
        for inst in &ir.blocks[hdr as usize].insts {
            if inst.op.has_side_effect() {
                hdr_ok = false;
                break;
            }
            match (inst.res, inst.op) {
                (
                    Some(r),
                    Op::AddScaled {
                        is64: false,
                        base,
                        idx,
                        shift: 0,
                        disp: 1,
                    },
                ) if base == cur_v && idx == cur_v => {
                    left_v = Some(r);
                }
                (Some(r), Op::I32BinImm(IntBinOp::Shl, a, 1)) if a == cur_v => shl_v = Some(r),
                (Some(r), Op::I32Bin(IntBinOp::Add, a, b)) if a == cur_v && b == cur_v => {
                    shl_v = Some(r);
                }
                (Some(r), Op::I32BinImm(IntBinOp::Add | IntBinOp::Or, a, 1))
                    if Some(a) == shl_v =>
                {
                    left_v = Some(r);
                }
                (Some(r), Op::I32Bin(IntBinOp::Add | IntBinOp::Or, a, b))
                    if (Some(a) == shl_v && const32[b.0 as usize] == Some(1))
                        || (Some(b) == shl_v && const32[a.0 as usize] == Some(1)) =>
                {
                    left_v = Some(r);
                }
                (Some(_), Op::ConstI32(_)) => {}
                _ => {
                    hdr_ok = false;
                    break;
                }
            }
        }
        let (true, Some(left)) = (hdr_ok, left_v) else {
            continue;
        };
        let Some((end_v, body_bb_id, body_args, exit_bb, exit_args)) =
            match_lt_u_branch(ir.blocks[hdr as usize].term, left)
        else {
            continue;
        };
        let body_bb = body_bb_id.0;
        if body_args.len != 0
            || body_bb == hdr
            || exit_bb.0 == 0
            || exit_bb.0 == hdr
            || exit_bb.0 == body_bb
            || touched.contains(&body_bb)
            || dom.preds(body_bb) != [hdr]
            || !ir.blocks[body_bb as usize].params.is_empty()
        {
            continue;
        }
        let end_db = def_block[end_v.0 as usize];
        if end_db == u32::MAX || !dom.dominates(end_db, pre) {
            continue;
        }
        if !dominates_sift_bounds(ir, &const32, pre, init_cur, end_v) {
            continue;
        }

        // 2. Match `body_bb`: `lv = a[left]`, `(swap1, best1)`, `right = left + 1`, `if right <u end -> right_bb else join_bb`.
        let mut lv_info: Option<(Val, LoadKind, u8, u64)> = None;
        let mut swap1_info: Option<(Val, Val, CmpOp)> = None; // (swap1, root_val, heap_op)
        let mut best1_v: Option<Val> = None;
        let mut right_v: Option<Val> = None;
        let mut body_ok = true;
        for inst in &ir.blocks[body_bb as usize].insts {
            match (inst.res, inst.op) {
                (
                    Some(r),
                    Op::LoadScaled {
                        kind,
                        addr,
                        scale,
                        offset,
                    },
                ) if lv_info.is_none()
                    && addr == left
                    && matches!(kind, LoadKind::I32 | LoadKind::I64)
                    && u64::from(scale) == kind.bytes()
                    && offset
                        .checked_add(u64::from(scale))
                        .is_some_and(|o| o <= i32::MAX as u64) =>
                {
                    lv_info = Some((r, kind, scale, offset));
                }
                (Some(r), Op::I32BinImm(IntBinOp::Add, a, 1)) if a == left => {
                    right_v = Some(r);
                }
                (Some(r), Op::I32Bin(IntBinOp::Add, a, b))
                    if (a == left && const32[b.0 as usize] == Some(1))
                        || (b == left && const32[a.0 as usize] == Some(1)) =>
                {
                    right_v = Some(r);
                }
                (Some(r), Op::CmpSelect { a, b, .. }) if lv_info.is_some() => {
                    let (lv, kind, _, _) = lv_info.unwrap();
                    let is64 = kind == LoadKind::I64;
                    let other = if a == lv {
                        b
                    } else if b == lv {
                        a
                    } else {
                        body_ok = false;
                        break;
                    };
                    let other_db = def_block[other.0 as usize];
                    if other_db == u32::MAX || !dom.dominates(other_db, pre) {
                        body_ok = false;
                        break;
                    }
                    let Some((cop, on_true, on_false)) = norm_cmp_select(inst.op, is64, other, lv)
                    else {
                        body_ok = false;
                        break;
                    };
                    if on_true == left && on_false == cur_v && swap1_info.is_none() {
                        swap1_info = Some((r, other, cop));
                    } else if on_true == lv && on_false == other && best1_v.is_none() {
                        if let Some((_, rv0, op0)) = swap1_info
                            && (rv0 != other || op0 != cop)
                        {
                            body_ok = false;
                            break;
                        }
                        if swap1_info.is_none() {
                            // Remember `(other, cop)` via `swap1_info` check after loop.
                            best1_v = Some(r);
                        } else {
                            best1_v = Some(r);
                        }
                    } else {
                        body_ok = false;
                        break;
                    }
                }
                (Some(_), Op::ConstI32(_)) => {}
                _ => {
                    body_ok = false;
                    break;
                }
            }
        }
        let (
            true,
            Some((lv, load_kind, scale, offset)),
            Some((swap1, root_val, heap_op)),
            Some(best1),
            Some(right),
        ) = (body_ok, lv_info, swap1_info, best1_v, right_v)
        else {
            continue;
        };
        let is64 = load_kind == LoadKind::I64;
        // Re-verify `best1` matches `(root_val, heap_op)` in case `best1` preceded `swap1`.
        let best1_verified = ir.blocks[body_bb as usize].insts.iter().any(|ins| {
            ins.res == Some(best1)
                && norm_cmp_select(ins.op, is64, root_val, lv) == Some((heap_op, lv, root_val))
        });
        if !best1_verified {
            continue;
        }
        let Some((end_v2, right_bb_id, right_args, join_bb_id, join_args_1)) =
            match_lt_u_branch(ir.blocks[body_bb as usize].term, right)
        else {
            continue;
        };
        let right_bb = right_bb_id.0;
        let join_bb = join_bb_id.0;
        if end_v2 != end_v
            || right_args.len != 0
            || join_args_1.len != 2
            || right_bb == hdr
            || right_bb == body_bb
            || join_bb == hdr
            || join_bb == body_bb
            || join_bb == right_bb
            || touched.contains(&right_bb)
            || touched.contains(&join_bb)
            || dom.preds(right_bb) != [body_bb]
            || !ir.blocks[right_bb as usize].params.is_empty()
        {
            continue;
        }

        // 3. Match `right_bb`: `rv = a[right]`, `(swap2, best2)`, `Jump(join_bb, join_args_2)`.
        let mut rv_v: Option<Val> = None;
        let mut swap2_v: Option<Val> = None;
        let mut best2_v: Option<Val> = None;
        let mut right_ok = true;
        for inst in &ir.blocks[right_bb as usize].insts {
            match (inst.res, inst.op) {
                (
                    Some(r),
                    Op::LoadScaled {
                        kind: rk,
                        addr,
                        scale: rs,
                        offset: roff,
                    },
                ) if rv_v.is_none()
                    && rk == load_kind
                    && addr == right
                    && rs == scale
                    && roff == offset =>
                {
                    rv_v = Some(r);
                }
                (Some(r), Op::CmpSelect { .. }) if rv_v.is_some() => {
                    let rv = rv_v.unwrap();
                    let Some((cop, on_true, on_false)) = norm_cmp_select(inst.op, is64, best1, rv)
                    else {
                        right_ok = false;
                        break;
                    };
                    if cop != heap_op {
                        right_ok = false;
                        break;
                    }
                    if on_true == right && on_false == swap1 && swap2_v.is_none() {
                        swap2_v = Some(r);
                    } else if on_true == rv && on_false == best1 && best2_v.is_none() {
                        best2_v = Some(r);
                    } else {
                        right_ok = false;
                        break;
                    }
                }
                _ => {
                    right_ok = false;
                    break;
                }
            }
        }
        let (true, Some(_rv), Some(swap2), Some(best2)) = (right_ok, rv_v, swap2_v, best2_v) else {
            continue;
        };
        let Term::Jump {
            target: r_tgt,
            args: join_args_2,
        } = ir.blocks[right_bb as usize].term
        else {
            continue;
        };
        if r_tgt.0 != join_bb || join_args_2.len != 2 {
            continue;
        }

        // 4. Match `join_bb(swap_p, best_p)`: `if swap_p == cur -> exit else latch`.
        let join_preds = dom.preds(join_bb);
        if join_preds.len() != 2
            || !join_preds.contains(&body_bb)
            || !join_preds.contains(&right_bb)
            || ir.blocks[join_bb as usize].params.len() != 2
            || !ir.blocks[join_bb as usize].insts.is_empty()
        {
            continue;
        }
        let ja1 = ir.pool_slice(join_args_1);
        let ja2 = ir.pool_slice(join_args_2);
        let (swap_p, best_p) =
            if ja1[0] == swap1 && ja2[0] == swap2 && ja1[1] == best1 && ja2[1] == best2 {
                (
                    ir.blocks[join_bb as usize].params[0],
                    ir.blocks[join_bb as usize].params[1],
                )
            } else if ja1[1] == swap1 && ja2[1] == swap2 && ja1[0] == best1 && ja2[0] == best2 {
                (
                    ir.blocks[join_bb as usize].params[1],
                    ir.blocks[join_bb as usize].params[0],
                )
            } else {
                continue;
            };
        let Term::CmpBranch {
            kind: CmpBranchKind::I32(jcop),
            a: ja,
            b: jb,
            then_bb: jtb,
            then_args: jta,
            else_bb: jeb,
            else_args: jea,
        } = ir.blocks[join_bb as usize].term
        else {
            continue;
        };
        let cmp_swap_cur = (ja == swap_p && jb == cur_v) || (ja == cur_v && jb == swap_p);
        if !cmp_swap_cur {
            continue;
        }
        let (j_exit, j_exit_args, j_latch, j_latch_args) = match jcop {
            CmpOp::Eq => (jtb, jta, jeb, jea),
            CmpOp::Ne => (jeb, jea, jtb, jta),
            _ => continue,
        };
        if j_exit != exit_bb
            || ir.pool_slice(j_exit_args) != ir.pool_slice(exit_args)
            || j_latch.0 != latch_bb
            || j_latch_args.len != 0
            || touched.contains(&latch_bb)
            || dom.preds(latch_bb) != [join_bb]
            || !ir.blocks[latch_bb as usize].params.is_empty()
        {
            continue;
        }

        // 5. Match `latch_bb`: `a[cur] = best_p; a[swap_p] = root_val; Jump(hdr, [swap_p])`.
        let Term::Jump {
            target: l_tgt,
            args: l_args,
        } = ir.blocks[latch_bb as usize].term
        else {
            continue;
        };
        if l_tgt.0 != hdr || ir.pool_slice(l_args) != [swap_p] {
            continue;
        }
        if ir.blocks[latch_bb as usize].insts.len() != 2 {
            continue;
        }
        let mut saw_cur_store = false;
        let mut saw_swap_store = false;
        let mut store_kind_opt = None;
        for inst in &ir.blocks[latch_bb as usize].insts {
            if let (
                None,
                Op::StoreScaled {
                    kind: sk,
                    addr,
                    val,
                    scale: ss,
                    offset: soff,
                },
            ) = (inst.res, inst.op)
                && matching_store_kind(load_kind, sk)
                && ss == scale
                && soff == offset
            {
                if addr == cur_v && val == best_p {
                    saw_cur_store = true;
                    store_kind_opt = Some(sk);
                } else if addr == swap_p && val == root_val {
                    saw_swap_store = true;
                    store_kind_opt = Some(sk);
                }
            }
        }
        let (true, true, Some(store_kind)) = (saw_cur_store, saw_swap_store, store_kind_opt) else {
            continue;
        };

        // 6. Verify 5 loop blocks are distinct and NO value defined inside escapes outside.
        let loop_bbs = [hdr, body_bb, right_bb, join_bb, latch_bb];
        if (0..5).any(|i| ((i + 1)..5).any(|j| loop_bbs[i] == loop_bbs[j])) {
            continue;
        }
        let in_loop_bb = |b: u32| loop_bbs.contains(&b);
        let exit_args_vec: Vec<Val> = ir.pool_slice(exit_args).to_vec();
        if exit_args_vec.iter().any(|v| {
            let db = def_block[v.0 as usize];
            db == u32::MAX || in_loop_bb(db)
        }) {
            continue;
        }
        let mut escapes = false;
        for (bi, bb) in ir.blocks.iter().enumerate() {
            if in_loop_bb(bi as u32) {
                continue;
            }
            for inst in &bb.insts {
                inst.op.for_each_use(&ir.val_pool, |v| {
                    let vi = v.0 as usize;
                    if vi < def_block.len() && in_loop_bb(def_block[vi]) {
                        escapes = true;
                    }
                });
            }
            bb.term.for_each_use(&ir.val_pool, &ir.br_tables, |v| {
                let vi = v.0 as usize;
                if vi < def_block.len() && in_loop_bb(def_block[vi]) {
                    escapes = true;
                }
            });
            if escapes {
                break;
            }
        }
        if escapes {
            continue;
        }
        if ir.blocks.len() + 4 > MAX_BLOCKS_PER_FN
            || ir.val_tys.len() + 24 > MAX_IR_VALS_PER_FN
            || ir.val_pool.len() + exit_args_vec.len() * 2 + 16 > MAX_VAL_POOL_PER_FN
        {
            continue;
        }

        // 7. Rewrite into rotated 6-cycle 2-child loop + cold 1-child leaf + sunk exit store!
        //    In the hot loop (`hdr` -> fall-through `latch_bb` -> `jb hdr`), `left = 2*cur + 1 < end_m1`
        //    is carried as a header param and `2*left + 1`, `2*left + 3` are speculatively computed in
        //    parallel with the two L1 loads `a[left]` & `a[left+1]`, cutting the loop-carried critical
        //    path to `load (4) + cmp (1) + cmov (1) = 6 cycles` with only 1 taken branch per level.
        let cmp_kind = if is64 {
            CmpBranchKind::I64(heap_op)
        } else {
            CmpBranchKind::I32(heap_op)
        };
        let val_ty = if is64 { Ty::I64 } else { Ty::I32 };
        let init_cur_const = const32[init_cur.0 as usize];
        let mut new_val = |ir: &mut IrFunc, ty: Ty, bb: u32| -> Val {
            let v = ir.push_val(ty);
            def_block.push(bb);
            const32.push(None);
            v
        };

        let pre_enter_bb = BlockId(ir.blocks.len() as u32);
        let leaf_step_bb = BlockId(pre_enter_bb.0 + 1);
        let done_store_bb = BlockId(pre_enter_bb.0 + 2);
        let store_exit_bb = BlockId(pre_enter_bb.0 + 3);

        // Preheader `pre`: check `left0 = 2*init_cur + 1 <u end`, else exit with zero stores.
        let left0 = new_val(ir, Ty::I32, pre);
        let left0_op = if let Some(c) = init_cur_const {
            Op::ConstI32(((c as u32).wrapping_mul(2).wrapping_add(1)) as i32)
        } else {
            Op::AddScaled {
                is64: false,
                base: init_cur,
                idx: init_cur,
                shift: 0,
                disp: 1,
            }
        };
        ir.blocks[pre as usize].insts.push(Inst {
            res: Some(left0),
            op: left0_op,
        });
        ir.blocks[pre as usize].term = Term::CmpBranch {
            kind: CmpBranchKind::I32(CmpOp::LtU),
            a: left0,
            b: end_v,
            then_bb: pre_enter_bb,
            then_args: ValRange::EMPTY,
            else_bb: exit_bb,
            else_args: exit_args,
        };

        // `pre_enter_bb`: `end_m1 = end - 1 >= 1`; if `left0 <u end_m1` enter 2-child loop `hdr`,
        // else `left0 == end_m1` directly enters 1-child leaf `right_bb(init_cur, left0)`.
        let end_m1 = new_val(ir, Ty::I32, pre_enter_bb.0);
        let hdr_init_args = ir.push_pool(&[init_cur, left0])?;
        let leaf_init_args = ir.push_pool(&[init_cur, left0])?;
        ir.blocks.push(Block {
            params: Vec::new(),
            insts: vec![Inst {
                res: Some(end_m1),
                op: Op::I32BinImm(IntBinOp::Sub, end_v, 1),
            }],
            term: Term::CmpBranch {
                kind: CmpBranchKind::I32(CmpOp::LtU),
                a: left0,
                b: end_m1,
                then_bb: BlockId(hdr),
                then_args: hdr_init_args,
                else_bb: BlockId(right_bb),
                else_args: leaf_init_args,
            },
            is_loop_header: false,
            preds: 1,
        });

        // `hdr(cur, left)` (rotated hot 2-child loop header):
        // Parallel loads `a[left]` & `a[left+1]` + parallel `right`, `2*left+1`, `2*left+3`,
        // single compare + 3× cmov -> `(child, cv, next_left)`, check `root_val <op> cv`.
        let hdr_left = new_val(ir, Ty::I32, hdr);
        ir.blocks[hdr as usize].params.push(hdr_left);
        let n_lv = new_val(ir, val_ty, hdr);
        let n_rv = new_val(ir, val_ty, hdr);
        let n_right = new_val(ir, Ty::I32, hdr);
        let n_nl_l = new_val(ir, Ty::I32, hdr);
        let n_nl_r = new_val(ir, Ty::I32, hdr);
        let n_child = new_val(ir, Ty::I32, hdr);
        let n_cv = new_val(ir, val_ty, hdr);
        let n_next_left = new_val(ir, Ty::I32, hdr);
        let hdr_done_args = ir.push_pool(&[cur_v])?;
        ir.blocks[hdr as usize].insts = vec![
            Inst {
                res: Some(n_lv),
                op: Op::LoadScaled {
                    kind: load_kind,
                    addr: hdr_left,
                    scale,
                    offset,
                },
            },
            Inst {
                res: Some(n_rv),
                op: Op::LoadScaled {
                    kind: load_kind,
                    addr: hdr_left,
                    scale,
                    offset: offset + u64::from(scale),
                },
            },
            Inst {
                res: Some(n_right),
                op: Op::I32BinImm(IntBinOp::Add, hdr_left, 1),
            },
            Inst {
                res: Some(n_nl_l),
                op: Op::AddScaled {
                    is64: false,
                    base: hdr_left,
                    idx: hdr_left,
                    shift: 0,
                    disp: 1,
                },
            },
            Inst {
                res: Some(n_nl_r),
                op: Op::AddScaled {
                    is64: false,
                    base: hdr_left,
                    idx: hdr_left,
                    shift: 0,
                    disp: 3,
                },
            },
            Inst {
                res: Some(n_child),
                op: Op::CmpSelect {
                    kind: cmp_kind,
                    a: n_lv,
                    b: n_rv,
                    tv: n_right,
                    fv: hdr_left,
                },
            },
            Inst {
                res: Some(n_cv),
                op: Op::CmpSelect {
                    kind: cmp_kind,
                    a: n_lv,
                    b: n_rv,
                    tv: n_rv,
                    fv: n_lv,
                },
            },
            Inst {
                res: Some(n_next_left),
                op: Op::CmpSelect {
                    kind: cmp_kind,
                    a: n_lv,
                    b: n_rv,
                    tv: n_nl_r,
                    fv: n_nl_l,
                },
            },
        ];
        ir.blocks[hdr as usize].term = Term::CmpBranch {
            kind: cmp_kind,
            a: root_val,
            b: n_cv,
            then_bb: BlockId(latch_bb),
            then_args: ValRange::EMPTY,
            else_bb: done_store_bb,
            else_args: hdr_done_args,
        };

        // `latch_bb` (fall-through from `hdr`): single store `a[cur] = cv`, single conditional backedge
        // `if next_left <u end_m1 -> hdr(child, next_left) else join_bb`.
        let latch_next_args = ir.push_pool(&[n_child, n_next_left])?;
        ir.blocks[latch_bb as usize].insts = vec![Inst {
            res: None,
            op: Op::StoreScaled {
                kind: store_kind,
                addr: cur_v,
                val: n_cv,
                scale,
                offset,
            },
        }];
        ir.blocks[latch_bb as usize].term = Term::CmpBranch {
            kind: CmpBranchKind::I32(CmpOp::LtU),
            a: n_next_left,
            b: end_m1,
            then_bb: BlockId(hdr),
            then_args: latch_next_args,
            else_bb: BlockId(join_bb),
            else_args: ValRange::EMPTY,
        };

        // `body_bb` is now unused (pruned by `rebuild_cfg_and_prune_into`).
        ir.blocks[body_bb as usize].params.clear();
        ir.blocks[body_bb as usize].insts.clear();
        ir.blocks[body_bb as usize].term = Term::Unreachable;

        // `join_bb` (`one_child_or_done`): `if next_left == end_m1 -> right_bb(child, next_left) else done_store(child)`.
        let join_leaf_args = ir.push_pool(&[n_child, n_next_left])?;
        let join_done_args = ir.push_pool(&[n_child])?;
        ir.blocks[join_bb as usize].params.clear();
        ir.blocks[join_bb as usize].insts.clear();
        ir.blocks[join_bb as usize].term = Term::CmpBranch {
            kind: CmpBranchKind::I32(CmpOp::Eq),
            a: n_next_left,
            b: end_m1,
            then_bb: BlockId(right_bb),
            then_args: join_leaf_args,
            else_bb: done_store_bb,
            else_args: join_done_args,
        };

        // `right_bb(leaf_cur, leaf_left)` (`one_child_leaf`): single left child at bottom of heap.
        let leaf_cur = new_val(ir, Ty::I32, right_bb);
        let leaf_left = new_val(ir, Ty::I32, right_bb);
        let leaf_lv = new_val(ir, val_ty, right_bb);
        let right_done_args = ir.push_pool(&[leaf_cur])?;
        ir.blocks[right_bb as usize].params = vec![leaf_cur, leaf_left];
        ir.blocks[right_bb as usize].insts = vec![Inst {
            res: Some(leaf_lv),
            op: Op::LoadScaled {
                kind: load_kind,
                addr: leaf_left,
                scale,
                offset,
            },
        }];
        ir.blocks[right_bb as usize].term = Term::CmpBranch {
            kind: cmp_kind,
            a: root_val,
            b: leaf_lv,
            then_bb: leaf_step_bb,
            then_args: ValRange::EMPTY,
            else_bb: done_store_bb,
            else_args: right_done_args,
        };

        // `leaf_step_bb`: `a[leaf_cur] = leaf_lv; goto done_store(leaf_left)`.
        let leaf_done_args = ir.push_pool(&[leaf_left])?;
        ir.blocks.push(Block {
            params: Vec::new(),
            insts: vec![Inst {
                res: None,
                op: Op::StoreScaled {
                    kind: store_kind,
                    addr: leaf_cur,
                    val: leaf_lv,
                    scale,
                    offset,
                },
            }],
            term: Term::Jump {
                target: done_store_bb,
                args: leaf_done_args,
            },
            is_loop_header: false,
            preds: 1,
        });

        // `done_store_bb(final_cur)`: guard against 0-swap early exit (`final_cur == init_cur`) so
        // an arbitrary dominating `root_val` never overwrites `a[init_cur]` when zero swaps occurred.
        // Because `cur` strictly increases on every swap (`cur < 2*cur + 1`), `final_cur == init_cur`
        // iff zero swaps executed.
        let final_cur = new_val(ir, Ty::I32, done_store_bb.0);
        let done_skip_exit_args = ir.push_pool(&exit_args_vec)?;
        let done_store_exit_args = ir.push_pool(&exit_args_vec)?;
        ir.blocks.push(Block {
            params: vec![final_cur],
            insts: Vec::new(),
            term: Term::CmpBranch {
                kind: CmpBranchKind::I32(CmpOp::Eq),
                a: final_cur,
                b: init_cur,
                then_bb: exit_bb,
                then_args: done_skip_exit_args,
                else_bb: store_exit_bb,
                else_args: ValRange::EMPTY,
            },
            is_loop_header: false,
            preds: 4,
        });
        // `store_exit_bb`: sunk single store `a[final_cur] = root_val; goto exit_bb` (>= 1 swap).
        ir.blocks.push(Block {
            params: Vec::new(),
            insts: vec![Inst {
                res: None,
                op: Op::StoreScaled {
                    kind: store_kind,
                    addr: final_cur,
                    val: root_val,
                    scale,
                    offset,
                },
            }],
            term: Term::Jump {
                target: exit_bb,
                args: done_store_exit_args,
            },
            is_loop_header: false,
            preds: 1,
        });

        touched.insert(pre);
        for b in loop_bbs {
            touched.insert(b);
        }
        changed = true;
    }

    Ok(changed)
}

/// Lowers loop-body unsigned constant `i32` division/remainder (`DivU`/`RemU` by non-power-of-two `d >= 3`)
/// into explicit 64-bit Granlund–Montgomery magic multiplication in SSA IR so LICM + GVN can hoist and
/// deduplicate the 64-bit magic constants (e.g. `0xcccccccd`, `0xaaaaaaab`) into loop preheaders instead
/// of re-materializing them on every iteration.
pub(super) fn lower_loop_magic_div_i32(ir: &mut IrFunc, dom: &CfgDom) -> bool {
    let n_blocks = ir.blocks.len();
    if n_blocks <= 1 || !ir.blocks.iter().any(|b| b.is_loop_header) {
        return false;
    }
    // Quick pre-scan before building loop-membership bitmap.
    let has_candidate = ir.blocks.iter().any(|bb| {
        bb.insts.iter().any(|inst| {
            matches!(
                inst.op,
                Op::I32BinImm(IntBinOp::DivU | IntBinOp::RemU, _, imm)
                    if (imm as u32) >= 3 && !(imm as u32).is_power_of_two()
            )
        })
    });
    if !has_candidate {
        return false;
    }

    let mut in_loop = vec![false; n_blocks];
    let mut work: Vec<u32> = Vec::new();
    for (hi, hbb) in ir.blocks.iter().enumerate() {
        if !hbb.is_loop_header {
            continue;
        }
        let h = hi as u32;
        for &p in dom.preds(h) {
            if dom.dominates(h, p) {
                in_loop[hi] = true;
                if !in_loop[p as usize] {
                    in_loop[p as usize] = true;
                    work.push(p);
                }
            }
        }
        while let Some(cur) = work.pop() {
            if cur == h {
                continue;
            }
            for &pred in dom.preds(cur) {
                if !in_loop[pred as usize] && dom.dominates(h, pred) {
                    in_loop[pred as usize] = true;
                    work.push(pred);
                }
            }
        }
    }

    let mut changed = false;
    for (bi, &is_loop) in in_loop.iter().enumerate() {
        if !is_loop {
            continue;
        }
        let block_has = ir.blocks[bi].insts.iter().any(|inst| {
            matches!(
                inst.op,
                Op::I32BinImm(IntBinOp::DivU | IntBinOp::RemU, _, imm)
                    if (imm as u32) >= 3 && !(imm as u32).is_power_of_two()
            )
        });
        if !block_has {
            continue;
        }
        // Hoist 64-bit magic constants strictly outside all enclosing loops so GVN deduplicates
        // them across loop copies and regalloc can keep them in a free callee-saved GP register.
        let mut hoist_bb = bi;
        while in_loop[hoist_bb] {
            let id = dom.idom[hoist_bb];
            if id == u32::MAX || id as usize == hoist_bb {
                hoist_bb = 0;
                break;
            }
            hoist_bb = id as usize;
        }
        let mut hoisted_consts: Vec<Inst> = Vec::new();
        let mut hoisted_magic_map: Vec<(i64, Val)> = Vec::new();
        let old = std::mem::take(&mut ir.blocks[bi].insts);
        let mut rebuilt = Vec::with_capacity(old.len() + 8);
        for inst in old {
            if let Op::I32BinImm(bop @ (IntBinOp::DivU | IntBinOp::RemU), a, imm) = inst.op {
                let du = imm as u32;
                if du >= 3
                    && !du.is_power_of_two()
                    && ir.val_tys.len() + 12 <= MAX_IR_VALS_PER_FN
                    && let Some(res) = inst.res
                {
                    let (magic, shift, add) = crate::x64::lower::magic_u(32, u64::from(du));
                    if (!add && shift < 32) || (add && (1..32).contains(&shift)) {
                        let a64 = ir.push_val(Ty::I64);
                        let prod = ir.push_val(Ty::I64);
                        rebuilt.push(Inst {
                            res: Some(a64),
                            op: Op::I64ExtendI32U(a),
                        });
                        if magic <= i32::MAX as u64 {
                            rebuilt.push(Inst {
                                res: Some(prod),
                                op: Op::I64BinImm(IntBinOp::Mul, a64, magic as i32),
                            });
                        } else {
                            let m_i64 = magic as i64;
                            let mc = if hoist_bb != bi {
                                if let Some(&(_, prev)) =
                                    hoisted_magic_map.iter().find(|&&(k, _)| k == m_i64)
                                {
                                    prev
                                } else {
                                    let v = ir.push_val(Ty::I64);
                                    hoisted_consts.push(Inst {
                                        res: Some(v),
                                        op: Op::ConstI64(m_i64),
                                    });
                                    hoisted_magic_map.push((m_i64, v));
                                    v
                                }
                            } else {
                                let v = ir.push_val(Ty::I64);
                                rebuilt.push(Inst {
                                    res: Some(v),
                                    op: Op::ConstI64(m_i64),
                                });
                                v
                            };
                            rebuilt.push(Inst {
                                res: Some(prod),
                                op: Op::I64Bin(IntBinOp::Mul, a64, mc),
                            });
                        }
                        let q_val = if bop == IntBinOp::DivU {
                            res
                        } else {
                            ir.push_val(Ty::I32)
                        };
                        if !add {
                            let q64 = ir.push_val(Ty::I64);
                            rebuilt.push(Inst {
                                res: Some(q64),
                                op: Op::I64BinImm(IntBinOp::ShrU, prod, (32 + shift) as i32),
                            });
                            rebuilt.push(Inst {
                                res: Some(q_val),
                                op: Op::I32WrapI64(q64),
                            });
                        } else {
                            let hi64 = ir.push_val(Ty::I64);
                            let t32 = ir.push_val(Ty::I32);
                            let diff = ir.push_val(Ty::I32);
                            let half = ir.push_val(Ty::I32);
                            rebuilt.push(Inst {
                                res: Some(hi64),
                                op: Op::I64BinImm(IntBinOp::ShrU, prod, 32),
                            });
                            rebuilt.push(Inst {
                                res: Some(t32),
                                op: Op::I32WrapI64(hi64),
                            });
                            rebuilt.push(Inst {
                                res: Some(diff),
                                op: Op::I32Bin(IntBinOp::Sub, a, t32),
                            });
                            rebuilt.push(Inst {
                                res: Some(half),
                                op: Op::I32BinImm(IntBinOp::ShrU, diff, 1),
                            });
                            if shift > 1 {
                                let sum = ir.push_val(Ty::I32);
                                rebuilt.push(Inst {
                                    res: Some(sum),
                                    op: Op::I32Bin(IntBinOp::Add, half, t32),
                                });
                                rebuilt.push(Inst {
                                    res: Some(q_val),
                                    op: Op::I32BinImm(IntBinOp::ShrU, sum, (shift - 1) as i32),
                                });
                            } else {
                                rebuilt.push(Inst {
                                    res: Some(q_val),
                                    op: Op::I32Bin(IntBinOp::Add, half, t32),
                                });
                            }
                        }
                        if bop == IntBinOp::RemU {
                            let qd = ir.push_val(Ty::I32);
                            rebuilt.push(Inst {
                                res: Some(qd),
                                op: Op::I32BinImm(IntBinOp::Mul, q_val, imm),
                            });
                            rebuilt.push(Inst {
                                res: Some(res),
                                op: Op::I32Bin(IntBinOp::Sub, a, qd),
                            });
                        }
                        changed = true;
                        continue;
                    }
                }
            }
            rebuilt.push(inst);
        }
        ir.blocks[bi].insts = rebuilt;
        if !hoisted_consts.is_empty() {
            ir.blocks[hoist_bb].insts.extend(hoisted_consts);
        }
    }

    changed
}
